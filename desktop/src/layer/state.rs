use std::{sync::Arc, time::Duration};

use smithay_client_toolkit::reexports::{
    calloop::{
        EventLoop, LoopHandle,
        channel::{Event as ChannelEvent, Sender, channel},
        ping::{Ping, make_ping},
    },
    calloop_wayland_source::WaylandSource,
    client::{
        Connection, Dispatch, Proxy, QueueHandle,
        globals::registry_queue_init,
        protocol::{wl_keyboard::WlKeyboard, wl_output, wl_seat, wl_surface, wl_touch::WlTouch},
    },
    protocols::wp::{
        fractional_scale::v1::client::{
            wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
            wp_fractional_scale_v1::{Event as FractionalScaleEvent, WpFractionalScaleV1},
        },
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm, delegate_touch,
    globals::GlobalData,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::KeyEvent,
        pointer::{PointerData, ThemedPointer},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{
            Anchor as SctkAnchor, KeyboardInteractivity as SctkKeyboard, Layer as SctkLayer, LayerShell,
            LayerShellHandler, LayerSurface, LayerSurfaceConfigure,
        },
    },
    shm::{Shm, ShmHandler},
};
use winit::dpi::PhysicalSize;

use super::{
    Anchor, KeyboardInteractivity, Layer, LayerApp, LayerConfig, OutputSelector, control, host::LayerHost,
    validate_size,
};
use crate::{
    EventLoopProxy, GraphicsBackend, RunError, SurfaceHost,
    core::{Core, Flow, Stages, Wake},
    event_loop::{Event, Waker},
};

/// owns the calloop event loop and the wayland state it dispatches into
pub(crate) struct State<A: LayerApp> {
    event_loop: EventLoop<'static, Inner<A>>,
    inner: Inner<A>,
}

/// state reached from wayland callbacks and calloop sources
pub(crate) struct Inner<A: LayerApp> {
    pub conn: Connection,
    // keeps the channel open until the core exists and owns its own waker
    #[allow(dead_code)]
    pub sender: Sender<Event<A::Input>>,
    pub ping: Ping,
    pub host: Option<Arc<LayerHost>>,
    pub exit: bool,
    pub error: Option<RunError>,
    pub pending_events: Vec<Event<A::Input>>,
    pub scale: i32,

    pub(super) loop_handle: LoopHandle<'static, Inner<A>>,
    pub(super) qh: QueueHandle<Inner<A>>,
    pub(super) shm: Shm,
    pub(super) cursor_surface: wl_surface::WlSurface,
    pub(super) layer: LayerSurface,
    pub(super) pointer: Option<ThemedPointer<PointerData>>,
    pub(super) keyboard: Option<WlKeyboard>,
    pub(super) touch: Option<WlTouch>,
    pub(super) keyboard_focus: bool,
    pub(super) pointer_position: Option<(f64, f64)>,
    pub(super) touch_position: Option<(f64, f64)>,
    pub(super) axis_active: bool,
    pub(super) viewport: Option<WpViewport>,
    // keep the scale object alive so the compositor keeps sending preferred-scale events
    #[allow(dead_code)]
    pub(super) fractional_scale_object: Option<WpFractionalScaleV1>,
    pub(super) fractional_scale: Option<f32>,
    pub(super) logical_size: (u32, u32),
    pub(super) anchor: Anchor,

    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,

    pub(super) core: Option<Core<A>>,
    stages: Stages,
    context: Option<A::Context>,
    input: EventLoopProxy<A::Input>,
    requested_size: (u32, u32),
    first_configure: bool,
}

impl<A: LayerApp> State<A> {
    pub fn new(mut config: LayerConfig<A::Context>) -> Result<Self, RunError> {
        let conn = Connection::connect_to_env().map_err(|error| RunError::Wayland(error.to_string()))?;
        let (globals, event_queue) =
            registry_queue_init(&conn).map_err(|error| RunError::Wayland(error.to_string()))?;
        let qh = event_queue.handle();
        let compositor = CompositorState::bind(&globals, &qh).map_err(|error| RunError::Wayland(error.to_string()))?;
        let layer_shell = LayerShell::bind(&globals, &qh).map_err(|_| RunError::LayerShellUnavailable)?;
        let shm = Shm::bind(&globals, &qh).map_err(|error| RunError::Wayland(error.to_string()))?;
        let output_state = OutputState::new(&globals, &qh);
        let seat_state = SeatState::new(&globals, &qh);
        let selected = match &config.output {
            OutputSelector::Default => None,
            OutputSelector::Name(name) => output_state.outputs().find(|output| {
                output_state
                    .info(output)
                    .and_then(|info| info.name)
                    .is_some_and(|found| &found == name)
            }),
        };

        let stages = {
            let desktop = config.context.as_mut();
            let stages = Stages {
                build: desktop.profiler.register("build"),
                layout: desktop.profiler.register("layout"),
                paint: desktop.profiler.register("paint"),
            };
            desktop.graphics.register_profiler(&mut desktop.profiler);
            stages
        };

        validate_size(config.size, config.anchor);
        let size = config.size;
        let surface = compositor.create_surface(&qh);
        let layer = layer_shell.create_layer_surface(
            &qh,
            surface,
            match config.layer {
                Layer::Background => SctkLayer::Background,
                Layer::Bottom => SctkLayer::Bottom,
                Layer::Top => SctkLayer::Top,
                Layer::Overlay => SctkLayer::Overlay,
            },
            Some(config.namespace),
            selected.as_ref(),
        );
        layer.set_anchor(SctkAnchor::from_bits_truncate(config.anchor.bits()));
        layer.set_size(size.0, size.1);
        layer.set_exclusive_zone(config.exclusive_zone);
        layer.set_margin(
            config.margin.top,
            config.margin.right,
            config.margin.bottom,
            config.margin.left,
        );
        layer.set_keyboard_interactivity(match config.keyboard {
            KeyboardInteractivity::None => SctkKeyboard::None,
            KeyboardInteractivity::OnDemand => SctkKeyboard::OnDemand,
            KeyboardInteractivity::Exclusive => SctkKeyboard::Exclusive,
        });
        // an initial commit with no buffer maps the surface and triggers the first configure
        layer.commit();
        let cursor_surface = compositor.create_surface(&qh);
        let fractional_scale_object = globals
            .bind::<WpFractionalScaleManagerV1, Inner<A>, GlobalData>(&qh, 1..=1, GlobalData)
            .ok()
            .map(|manager| manager.get_fractional_scale(layer.wl_surface(), &qh, GlobalData));
        let viewport = globals
            .bind::<WpViewporter, Inner<A>, GlobalData>(&qh, 1..=1, GlobalData)
            .ok()
            .map(|viewporter| viewporter.get_viewport(layer.wl_surface(), &qh, GlobalData));

        let event_loop = EventLoop::try_new().map_err(|error| RunError::Wayland(error.to_string()))?;
        let handle = event_loop.handle();
        WaylandSource::new(conn.clone(), event_queue)
            .insert(handle.clone())
            .map_err(|error| RunError::Wayland(error.to_string()))?;
        let (sender, channel) = channel();
        handle
            .insert_source(channel, |event, _, inner: &mut Inner<A>| {
                if let ChannelEvent::Msg(event) = event {
                    inner.handle_event(event);
                }
            })
            .map_err(|error| RunError::Wayland(error.to_string()))?;
        let (ping, ping_source) = make_ping().map_err(|error| RunError::Wayland(error.to_string()))?;
        handle
            .insert_source(ping_source, |_, _, _: &mut Inner<A>| {})
            .map_err(|error| RunError::Wayland(error.to_string()))?;

        Ok(Self {
            event_loop,
            inner: Inner {
                conn,
                sender: sender.clone(),
                ping,
                host: None,
                exit: false,
                error: None,
                pending_events: Vec::new(),
                scale: 1,
                loop_handle: handle.clone(),
                qh,
                shm,
                cursor_surface,
                layer,
                pointer: None,
                keyboard: None,
                touch: None,
                keyboard_focus: false,
                pointer_position: None,
                touch_position: None,
                axis_active: false,
                viewport,
                fractional_scale_object,
                fractional_scale: None,
                logical_size: size,
                anchor: config.anchor,
                registry_state: RegistryState::new(&globals),
                seat_state,
                output_state,
                core: None,
                stages,
                context: Some(config.context),
                input: EventLoopProxy {
                    inner: Waker::Layer(sender),
                },
                requested_size: size,
                first_configure: true,
            },
        })
    }

    pub fn pump(&mut self, timeout: Option<Duration>) -> Result<bool, RunError> {
        if self.inner.exit {
            return Ok(false);
        }
        // while a wl_surface.frame callback is in flight there is nothing to do: the callback
        // wakes the loop, and presenting again before it fires would bypass vsync
        let can_present = self.inner.host.as_ref().is_some_and(|host| host.can_present());
        let wake = if can_present {
            self.inner.core.as_ref().and_then(Core::wake_timeout)
        } else {
            None
        };
        if let Err(error) = self.event_loop.dispatch(wake.or(timeout), &mut self.inner) {
            return Err(RunError::Wayland(error.to_string()));
        }
        self.inner.tick()
    }
}

impl<A: LayerApp> Inner<A> {
    fn handle_event(&mut self, event: Event<A::Input>) {
        if let Some(core) = &mut self.core {
            core.handle_event(event);
        } else {
            self.pending_events.push(event);
        }
    }

    fn handle_configure(&mut self, configure: LayerSurfaceConfigure) -> Result<(), RunError> {
        let width = if configure.new_size.0 == 0 {
            self.requested_size.0
        } else {
            configure.new_size.0
        };
        let height = if configure.new_size.1 == 0 {
            self.requested_size.1
        } else {
            configure.new_size.1
        };
        if width == 0 || height == 0 {
            return Ok(());
        }
        if std::env::var_os("BLIT_LAYER_LOG_SIZE").is_some() {
            eprintln!("configured {width}x{height}");
        }
        self.logical_size = (width, height);
        let scale = self.fractional_scale.unwrap_or(self.scale.max(1) as f32);
        let size = PhysicalSize::new(
            (width as f32 * scale).round() as u32,
            (height as f32 * scale).round() as u32,
        );
        if let Some(viewport) = &self.viewport {
            viewport.set_destination(width as i32, height as i32);
        }
        let surface = self.layer.wl_surface();
        if surface.version() >= 6 {
            surface.set_buffer_scale(if self.fractional_scale.is_some() { 1 } else { self.scale });
        }
        if let Some(host) = &self.host {
            host.set_size(size);
        }
        if self.first_configure {
            self.first_configure = false;
            let frame_surface = surface.clone();
            let frame_qh = self.qh.clone();
            let request_frame: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                frame_surface.frame(&frame_qh, frame_surface.clone());
            });
            let host = Arc::new(LayerHost::new(
                self.conn.clone(),
                surface.clone(),
                self.ping.clone(),
                request_frame,
            ));
            host.set_size(size);
            host.set_scale(scale);
            self.host = Some(host.clone());
            let context = self.context.take().expect("layer context");
            let core = Core::new(host, context, self.stages, self.input.clone(), true)?;
            self.core = Some(core);
            for event in self.pending_events.drain(..) {
                self.core.as_mut().expect("core").handle_event(event);
            }
        } else if let Some(core) = &mut self.core {
            core.resize(size)?;
        }
        Ok(())
    }

    fn update_scale(&mut self) -> Result<(), RunError> {
        let scale = self.fractional_scale.unwrap_or(self.scale.max(1) as f32);
        let (width, height) = self.logical_size;
        let size = PhysicalSize::new(
            (width as f32 * scale).round() as u32,
            (height as f32 * scale).round() as u32,
        );
        if let Some(viewport) = &self.viewport {
            viewport.set_destination(width as i32, height as i32);
        }
        let surface = self.layer.wl_surface();
        if surface.version() >= 6 {
            surface.set_buffer_scale(if self.fractional_scale.is_some() { 1 } else { self.scale });
        }
        if let Some(host) = &self.host {
            host.set_scale(scale);
            host.set_size(size);
        }
        if let Some(core) = &mut self.core {
            core.set_scale(scale)?;
        }
        Ok(())
    }

    fn tick(&mut self) -> Result<bool, RunError> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        let control = self.core.as_mut().and_then(Core::layer_control_mut);
        control::drain(control, &self.layer, &mut self.anchor);
        let can_present = self.host.as_ref().is_some_and(|host| host.can_present());
        // keep the redraw flag set while a frame callback is pending so input received during
        // that interval is not lost
        let redraw = can_present && self.host.as_ref().is_some_and(|host| host.take_redraw());
        if can_present
            && (redraw
                || self
                    .core
                    .as_ref()
                    .is_some_and(|core| matches!(core.next_wake(), Wake::Redraw)))
        {
            if let Some(core) = &mut self.core {
                match core.redraw() {
                    Ok(Flow::Quit) => self.exit = true,
                    Err(error) => return Err(error),
                    Ok(Flow::Continue) => {}
                }
            }
        }
        if self.exit {
            // drop the wgpu surface before the wl_surface and connection
            if let Some(core) = &mut self.core {
                core.suspend();
            }
        }
        Ok(!self.exit)
    }
}

impl<A: LayerApp> CompositorHandler for Inner<A> {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        self.scale = factor;
        if let Err(error) = self.update_scale() {
            self.error = Some(error);
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        if self.host.as_ref().is_some_and(|host| host.surface() == surface) {
            if let Some(host) = &self.host {
                host.frame_done();
                // a redraw may have been requested while the callback was in flight
                host.request_redraw();
            }
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl<A: LayerApp> OutputHandler for Inner<A> {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl<A: LayerApp> LayerShellHandler for Inner<A> {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        if let Err(error) = self.handle_configure(configure) {
            self.error = Some(error);
        }
    }
}

impl<A: LayerApp> SeatHandler for Inner<A> {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        use smithay_client_toolkit::seat::pointer::ThemeSpec;

        match capability {
            Capability::Keyboard if self.keyboard.is_none() => {
                let handle = self.loop_handle.clone();
                let callback = Box::new(|inner: &mut Self, _: &WlKeyboard, event: KeyEvent| {
                    inner.key_input(&event, true, true);
                });
                if let Ok(keyboard) = self
                    .seat_state
                    .get_keyboard_with_repeat(qh, &seat, None, handle, callback)
                {
                    self.keyboard = Some(keyboard);
                }
            }
            Capability::Pointer if self.pointer.is_none() => {
                let pointer = self.seat_state.get_pointer_with_theme(
                    qh,
                    &seat,
                    self.shm.wl_shm(),
                    self.cursor_surface.clone(),
                    ThemeSpec::System,
                );
                if let Ok(pointer) = pointer {
                    self.pointer = Some(pointer);
                }
            }
            Capability::Touch if self.touch.is_none() => {
                if let Ok(touch) = self.seat_state.get_touch(qh, &seat) {
                    self.touch = Some(touch);
                }
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard => {
                self.keyboard = None;
                self.keyboard_focus = false;
            }
            Capability::Pointer => {
                self.pointer = None;
                self.pointer_position = None;
            }
            Capability::Touch => self.touch = None,
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl<A: LayerApp> ProvidesRegistryState for Inner<A> {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    smithay_client_toolkit::registry_handlers![OutputState, SeatState];
}

impl<A: LayerApp> Dispatch<WpFractionalScaleV1, GlobalData, Inner<A>> for Inner<A> {
    fn event(
        state: &mut Inner<A>,
        _: &WpFractionalScaleV1,
        event: FractionalScaleEvent,
        _: &GlobalData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let FractionalScaleEvent::PreferredScale { scale } = event {
            state.fractional_scale = Some(scale as f32 / 120.0);
            if let Err(error) = state.update_scale() {
                state.error = Some(error);
            }
        }
    }
}

impl<A: LayerApp> Dispatch<WpFractionalScaleManagerV1, GlobalData, Inner<A>> for Inner<A> {
    fn event(
        _: &mut Inner<A>,
        _: &WpFractionalScaleManagerV1,
        _: smithay_client_toolkit::reexports::protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::Event,
        _: &GlobalData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl<A: LayerApp> Dispatch<WpViewporter, GlobalData, Inner<A>> for Inner<A> {
    fn event(
        _: &mut Inner<A>,
        _: &WpViewporter,
        _: smithay_client_toolkit::reexports::protocols::wp::viewporter::client::wp_viewporter::Event,
        _: &GlobalData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl<A: LayerApp> Dispatch<WpViewport, GlobalData, Inner<A>> for Inner<A> {
    fn event(
        _: &mut Inner<A>,
        _: &WpViewport,
        _: smithay_client_toolkit::reexports::protocols::wp::viewporter::client::wp_viewport::Event,
        _: &GlobalData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl<A: LayerApp> ShmHandler for Inner<A> {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

delegate_compositor!(@<A: LayerApp> Inner<A>);
delegate_output!(@<A: LayerApp> Inner<A>);
delegate_layer!(@<A: LayerApp> Inner<A>);
delegate_seat!(@<A: LayerApp> Inner<A>);
delegate_registry!(@<A: LayerApp> Inner<A>);
delegate_shm!(@<A: LayerApp> Inner<A>);
delegate_keyboard!(@<A: LayerApp> Inner<A>);
delegate_pointer!(@<A: LayerApp> Inner<A>);
delegate_touch!(@<A: LayerApp> Inner<A>);
