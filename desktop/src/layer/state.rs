use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use blit::input::Input;
use smithay_client_toolkit::reexports::{
    calloop::{
        EventLoop, LoopHandle,
        channel::{Event as ChannelEvent, Sender, channel},
        ping::{Ping, make_ping},
    },
    calloop_wayland_source::WaylandSource,
    client::{
        Connection, Dispatch, Proxy, QueueHandle,
        backend::ObjectId,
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
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    globals::GlobalData,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    seat::{Capability, SeatHandler, SeatState, keyboard::KeyEvent, pointer::ThemedPointer},
    shell::{
        WaylandSurface,
        wlr_layer::{LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    },
    shm::{Shm, ShmHandler},
};
use winit::dpi::PhysicalSize;

use super::{LayerApp, LayerOutput, LayerSettings, OutputLayerSettings, OutputSelector, control, host::LayerHost};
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

/// one layer surface and its blit application
pub(super) struct Window<A: LayerApp> {
    // none while the window is hidden and its surface has been released
    pub(super) layer: Option<LayerSurface>,
    pub(super) output: Option<wl_output::WlOutput>,
    pub(super) output_name: Option<String>,
    pub(super) output_info: LayerOutput,
    pub(super) host: Option<Arc<LayerHost>>,
    pub(super) core: Option<Core<A>>,
    pub(super) stages: Stages,
    pub(super) context: Option<A::Context>,
    pub(super) input: EventLoopProxy<A::Input>,
    pub(super) pending_events: Vec<Event<A::Input>>,
    pub(super) scale: i32,
    pub(super) viewport: Option<WpViewport>,
    // keeps the scale object alive so the compositor keeps sending preferred-scale events
    #[allow(dead_code)]
    pub(super) fractional_scale_object: Option<WpFractionalScaleV1>,
    pub(super) fractional_scale: Option<f32>,
    pub(super) logical_size: (u32, u32),
    // the layer settings survive a hide/show and are re-applied to a new surface
    pub(super) surface: control::SurfaceState,
    // runs once when a hidden window is shown again
    pub(super) pending_show: Option<control::ShowWith>,
    pub(super) first_configure: bool,
    pub(super) phase: SurfacePhase,
    pub(super) axis_active: bool,
    // identifies this window instance while its slot may be reused
    pub(super) generation: u64,
}

impl<A: LayerApp> Window<A> {
    fn surface_scale(&self, buffer_scale_supported: bool) -> f32 {
        effective_scale(
            self.fractional_scale,
            self.viewport.is_some(),
            self.scale,
            buffer_scale_supported,
        )
    }
}

/// where a session's contexts and output settings come from; a single window calls each of its
/// functions once, multi calls them for every output
pub(super) enum ContextSource<C> {
    Single {
        make_context: Option<Box<dyn FnOnce() -> C>>,
        output_settings: Option<Box<dyn FnOnce(&LayerOutput) -> OutputLayerSettings>>,
    },
    Multi {
        make_context: Box<dyn FnMut(&LayerOutput) -> C>,
        output_settings: Box<dyn FnMut(&LayerOutput) -> OutputLayerSettings>,
    },
}

/// where a layer surface is in its setup; only a ready surface runs the application
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SurfacePhase {
    /// a placeholder waiting for its output; only blank frames are presented
    AwaitingOutput,
    /// the output settings are committed and the compositor's configure for them is pending
    Settling,
    Ready,
}

/// state reached from wayland callbacks and calloop sources
pub(crate) struct Inner<A: LayerApp> {
    pub conn: Connection,
    // one clipboard worker for the whole session, shared by every window
    shared_clipboard: Option<crate::clipboard::Clipboard>,
    // keeps the channel open until every core owns a waker
    #[allow(dead_code)]
    pub sender: Sender<(usize, u64, Event<A::Input>)>,
    pub ping: Ping,
    pub exit: bool,
    pub error: Option<RunError>,

    pub(super) loop_handle: LoopHandle<'static, Inner<A>>,
    pub(super) qh: QueueHandle<Inner<A>>,
    pub(super) fractional_manager: Option<WpFractionalScaleManagerV1>,
    pub(super) viewporter: Option<WpViewporter>,
    pub(super) compositor: CompositorState,
    pub(super) layer_shell: LayerShell,
    pub(super) shm: Shm,
    pub(super) cursor_surface: wl_surface::WlSurface,

    pub(super) windows: Vec<Option<Window<A>>>,
    // one Vulkan device shared by every layer surface in this session
    shared_gpu: Option<crate::wgpu::SharedHandle>,
    pub(super) surface_slots: HashMap<ObjectId, usize>,
    pub(super) output_slots: HashMap<ObjectId, usize>,
    pub(super) keyboard_slots: HashMap<ObjectId, Option<usize>>,
    pub(super) touch_slots: HashMap<i32, usize>,
    pub(super) touch_positions: HashMap<i32, (f64, f64)>,
    pub(super) fractional_slots: HashMap<ObjectId, usize>,

    pub(super) pointer: Option<ThemedPointer>,
    pub(super) keyboard: Option<WlKeyboard>,
    pub(super) touch: Option<WlTouch>,
    pub(super) pointer_position: Option<(f64, f64)>,
    pub(super) pointer_slot: Option<usize>,

    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,

    settings: LayerSettings,
    selector: OutputSelector,
    contexts: ContextSource<A::Context>,
    // recycled single-window contexts, reused when a reconnected output creates a window again
    spare_contexts: Vec<A::Context>,
    // surfaces from a wl_compositor older than version 3 cannot set a buffer scale
    buffer_scale_supported: bool,
    // layer settings of outputs whose surface closed, restored when the output comes back
    retained: HashMap<String, control::SurfaceState>,
    multi: bool,
    // outputs are enumerated once after the first dispatch, when sctk has their info
    outputs_checked: bool,
    next_generation: u64,
}

/// the wl_surface buffer scale: 1 when a viewport applies a fractional scale, otherwise the
/// integer output scale (never 0, which is a protocol error)
fn buffer_scale(scale: i32, fractional: bool, has_viewport: bool) -> i32 {
    let scale = scale.max(1);
    if fractional && has_viewport { 1 } else { scale }
}

/// the scale a surface renders at, given what the compositor can apply: a viewport maps the buffer
/// to the logical size, so it takes the fractional scale when known; without one, the integer
/// scale needs wl_surface.set_buffer_scale, and without that the buffer is logical size
fn effective_scale(fractional: Option<f32>, has_viewport: bool, scale: i32, buffer_scale_supported: bool) -> f32 {
    match (fractional, has_viewport) {
        (Some(fractional), true) => fractional,
        _ if has_viewport || buffer_scale_supported => scale.max(1) as f32,
        _ => 1.0,
    }
}

/// the shorter of the next app deadline and the caller's timeout; `None` means no limit
fn wait_time(wake: Option<Duration>, timeout: Option<Duration>) -> Option<Duration> {
    match (wake, timeout) {
        (Some(wake), Some(timeout)) => Some(wake.min(timeout)),
        (Some(wake), None) => Some(wake),
        (None, timeout) => timeout,
    }
}

fn selector_matches(selector: &OutputSelector, name: Option<&str>) -> bool {
    match selector {
        OutputSelector::All => true,
        OutputSelector::Names(names) => name.is_some_and(|name| names.iter().any(|wanted| wanted == name)),
        OutputSelector::Name(wanted) => name == Some(wanted.as_str()),
        OutputSelector::Default => false,
    }
}

/// resolves a configure size, preferring the compositor, then the last request,
/// then the last configured size for axes the compositor leaves to the client
/// applies a size override on top of a configure, keeping the compositor's value for zero axes
fn resolve_override_size(
    new_size: (u32, u32),
    requested: (u32, u32),
    logical: (u32, u32),
    override_size: Option<(u32, u32)>,
) -> (u32, u32) {
    let base = resolve_configure_size(new_size, requested, logical);
    match override_size {
        Some(override_size) => (
            if override_size.0 != 0 { override_size.0 } else { base.0 },
            if override_size.1 != 0 { override_size.1 } else { base.1 },
        ),
        None => base,
    }
}

fn resolve_configure_size(new_size: (u32, u32), requested: (u32, u32), logical: (u32, u32)) -> (u32, u32) {
    let axis = |configured: u32, requested: u32, logical: u32| {
        if configured != 0 {
            configured
        } else if requested != 0 {
            requested
        } else {
            logical
        }
    };
    (
        axis(new_size.0, requested.0, logical.0),
        axis(new_size.1, requested.1, logical.1),
    )
}

impl<A: LayerApp> State<A> {
    pub fn new(settings: LayerSettings, contexts: ContextSource<A::Context>, multi: bool) -> Result<Self, RunError> {
        let conn = Connection::connect_to_env().map_err(|error| RunError::Wayland(error.to_string()))?;
        let (globals, event_queue) =
            registry_queue_init(&conn).map_err(|error| RunError::Wayland(error.to_string()))?;
        let qh = event_queue.handle();
        let compositor = CompositorState::bind(&globals, &qh).map_err(|error| RunError::Wayland(error.to_string()))?;
        let layer_shell = LayerShell::bind(&globals, &qh).map_err(|_| RunError::LayerShellUnavailable)?;
        let shm = Shm::bind(&globals, &qh).map_err(|error| RunError::Wayland(error.to_string()))?;
        let output_state = OutputState::new(&globals, &qh);
        let seat_state = SeatState::new(&globals, &qh);
        let cursor_surface = compositor.create_surface(&qh);
        let fractional_manager = globals
            .bind::<WpFractionalScaleManagerV1, Inner<A>, GlobalData>(&qh, 1..=1, GlobalData)
            .ok();
        let viewporter = globals
            .bind::<WpViewporter, Inner<A>, GlobalData>(&qh, 1..=1, GlobalData)
            .ok();

        let event_loop = EventLoop::try_new().map_err(|error| RunError::Wayland(error.to_string()))?;
        let handle = event_loop.handle();
        WaylandSource::new(conn.clone(), event_queue)
            .insert(handle.clone())
            .map_err(|error| RunError::Wayland(error.to_string()))?;
        let (sender, channel) = channel();
        handle
            .insert_source(channel, |event, _, inner: &mut Inner<A>| {
                if let ChannelEvent::Msg((slot, generation, event)) = event {
                    inner.handle_event(slot, generation, event);
                }
            })
            .map_err(|error| RunError::Wayland(error.to_string()))?;
        let (ping, ping_source) = make_ping().map_err(|error| RunError::Wayland(error.to_string()))?;
        handle
            .insert_source(ping_source, |_, _, _: &mut Inner<A>| {})
            .map_err(|error| RunError::Wayland(error.to_string()))?;

        let selector = settings.output.clone();
        let buffer_scale_supported = compositor.wl_compositor().version() >= 3;
        let mut inner = Inner {
            conn,
            shared_clipboard: None,
            sender: sender.clone(),
            ping,
            exit: false,
            error: None,
            loop_handle: handle.clone(),
            qh,
            fractional_manager,
            viewporter,
            compositor,
            layer_shell,
            shm,
            cursor_surface,
            windows: Vec::new(),
            shared_gpu: None,
            surface_slots: HashMap::new(),
            output_slots: HashMap::new(),
            keyboard_slots: HashMap::new(),
            touch_slots: HashMap::new(),
            touch_positions: HashMap::new(),
            fractional_slots: HashMap::new(),
            pointer: None,
            keyboard: None,
            touch: None,
            pointer_position: None,
            pointer_slot: None,
            registry_state: RegistryState::new(&globals),
            seat_state,
            output_state,
            settings,
            selector,
            contexts,
            spare_contexts: Vec::new(),
            buffer_scale_supported,
            retained: HashMap::new(),
            multi,
            outputs_checked: false,
            next_generation: 1,
        };

        // named outputs are created from OutputHandler::new_output, which sctk fires after
        // wl_output.done when OutputState::info is actually available
        if !multi && matches!(inner.selector, OutputSelector::Default) {
            inner.create_window(None);
        }

        Ok(Self { event_loop, inner })
    }

    /// dispatches one event loop iteration, waiting at most `timeout` or until the next app
    /// deadline if that is sooner; `None` waits indefinitely
    pub fn pump(&mut self, timeout: Option<Duration>) -> Result<bool, RunError> {
        if self.inner.exit {
            return Ok(false);
        }
        let mut wake: Option<Duration> = None;
        for window in self.inner.windows.iter().flatten() {
            if window.phase != SurfacePhase::Ready || !window.host.as_ref().is_some_and(|host| host.can_present()) {
                continue;
            }
            match window.core.as_ref().map(Core::next_wake) {
                Some(Wake::Redraw) => {
                    wake = Some(Duration::ZERO);
                    break;
                }
                Some(Wake::Until(instant)) => {
                    let due = instant.checked_duration_since(Instant::now());
                    wake = Some(match wake {
                        Some(current) => current.min(due.unwrap_or(Duration::ZERO)),
                        None => due.unwrap_or(Duration::ZERO),
                    });
                }
                _ => {}
            }
        }
        if let Err(error) = self.event_loop.dispatch(wait_time(wake, timeout), &mut self.inner) {
            return Err(RunError::Wayland(error.to_string()));
        }
        self.inner.check_outputs()?;
        self.inner.tick()
    }
}

impl<A: LayerApp> Inner<A> {
    fn wants_output(&self, output: &wl_output::WlOutput) -> bool {
        let name = self.output_state.info(output).and_then(|info| info.name);
        selector_matches(&self.selector, name.as_deref())
    }

    /// the name of every output, with a placeholder when the compositor exposes none
    fn connected_outputs(&self) -> Vec<String> {
        self.output_state
            .outputs()
            .map(|output| {
                self.output_state
                    .info(&output)
                    .and_then(|info| info.name)
                    .unwrap_or_else(|| "<unnamed>".into())
            })
            .collect()
    }

    /// runs once after the first dispatch: fails fast for a missing single output and warns for
    /// the selectors that intentionally wait for hotplug
    fn check_outputs(&mut self) -> Result<(), RunError> {
        if self.outputs_checked {
            return Ok(());
        }
        self.outputs_checked = true;
        let connected = self.connected_outputs();
        match &self.selector {
            OutputSelector::Name(name) => {
                if !connected.iter().any(|output| output == name) {
                    return Err(RunError::OutputNotFound {
                        requested: name.clone(),
                        connected,
                    });
                }
            }
            OutputSelector::Names(names) => {
                let missing: Vec<&str> = names
                    .iter()
                    .map(String::as_str)
                    .filter(|name| !connected.iter().any(|output| output == name))
                    .collect();
                if !missing.is_empty() {
                    eprintln!("warning: waiting for outputs: {}", missing.join(", "));
                }
            }
            OutputSelector::All => {
                if self.output_state.outputs().count() == 0 {
                    eprintln!("warning: waiting for an output");
                }
            }
            OutputSelector::Default => {}
        }
        Ok(())
    }

    /// the settings for an output's layer; a single window calls its function once
    fn output_settings(&mut self, output: &LayerOutput) -> OutputLayerSettings {
        match &mut self.contexts {
            ContextSource::Single { output_settings, .. } => output_settings
                .take()
                .map_or_else(OutputLayerSettings::default, |settings| settings(output)),
            ContextSource::Multi { output_settings, .. } => output_settings(output),
        }
    }

    /// applies the output's settings to a placeholder once the compositor has placed it there
    fn place_window(&mut self, slot: usize) {
        let Some(window) = self.windows[slot].as_ref() else {
            return;
        };
        let output = window.output_info.clone();
        let overrides = self.output_settings(&output);
        let Some(window) = self.windows[slot].as_mut() else {
            return;
        };
        let previous = window.surface.requested;
        window.surface =
            control::SurfaceState::new(&self.settings).with_output_settings(overrides, output.name.as_deref());
        if let Some(layer) = &window.layer {
            window.surface.apply(layer, &self.compositor);
            layer.commit();
        }
        window.phase = if window.surface.requested == previous {
            SurfacePhase::Ready
        } else {
            SurfacePhase::Settling
        };
        if window.phase == SurfacePhase::Ready
            && let Some(core) = &mut window.core
        {
            core.request_redraw();
        }
    }

    fn create_window(&mut self, output: Option<wl_output::WlOutput>) {
        // single mode keeps at most one live window, but a closed one may be recreated on hotplug
        if !self.multi && self.windows.iter().flatten().next().is_some() {
            return;
        }
        if let Some(output) = &output
            && self.output_slots.contains_key(&output.id())
        {
            return;
        }
        let layer_output = output
            .as_ref()
            .and_then(|output| self.output_state.info(output))
            .map(LayerOutput::from_info)
            .unwrap_or_else(LayerOutput::fallback);
        if cfg!(layer_trace) {
            eprintln!("[layer-trace] create_window output={:?}", layer_output.name);
        }
        let settings = self.settings.clone();
        let mut context = match &mut self.contexts {
            ContextSource::Single { make_context, .. } => match self.spare_contexts.pop() {
                Some(context) => context,
                None => match make_context.take() {
                    Some(make_context) => make_context(),
                    None => return,
                },
            },
            ContextSource::Multi { make_context, .. } => make_context(&layer_output),
        };
        let stages = {
            let desktop = context.as_mut();
            let stages = Stages {
                build: desktop.profiler.register("build"),
                layout: desktop.profiler.register("layout"),
                paint: desktop.profiler.register("paint"),
            };
            desktop.graphics.register_profiler(&mut desktop.profiler);
            stages
        };
        let name = layer_output.name.as_deref();
        let (surface_state, phase) = if output.is_none() {
            (control::SurfaceState::placeholder(), SurfacePhase::AwaitingOutput)
        } else {
            let base = match layer_output.name.as_ref().and_then(|key| self.retained.remove(key)) {
                Some(retained) => control::SurfaceState {
                    visible: true,
                    ..retained
                },
                None => control::SurfaceState::new(&settings),
            };
            let overrides = self.output_settings(&layer_output);
            (base.with_output_settings(overrides, name), SurfacePhase::Ready)
        };

        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            control::sctk_layer(surface_state.layer),
            Some(settings.namespace.clone()),
            output.as_ref(),
        );
        surface_state.apply(&layer, &self.compositor);
        layer.commit();

        let scale = layer_output.scale;
        let fractional_scale_object = self
            .fractional_manager
            .as_ref()
            .map(|manager| manager.get_fractional_scale(layer.wl_surface(), &self.qh, GlobalData));
        let viewport = self
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(layer.wl_surface(), &self.qh, GlobalData));

        let slot = self.windows.iter().position(Option::is_none).unwrap_or_else(|| {
            self.windows.push(None);
            self.windows.len() - 1
        });
        let generation = self.next_generation;
        self.next_generation += 1;
        let surface_handle = layer.wl_surface().clone();
        self.surface_slots.insert(surface_handle.id(), slot);
        if let Some(output) = &output {
            self.output_slots.insert(output.id(), slot);
        }
        if let Some(scale_object) = &fractional_scale_object {
            self.fractional_slots.insert(scale_object.id(), slot);
        }
        self.windows[slot] = Some(Window {
            layer: Some(layer),
            output,
            output_name: layer_output.name.clone(),
            output_info: layer_output,
            host: None,
            core: None,
            stages,
            context: Some(context),
            input: EventLoopProxy {
                inner: Waker::Layer {
                    sender: self.sender.clone(),
                    window: slot,
                    generation,
                },
            },
            pending_events: Vec::new(),
            scale,
            viewport,
            fractional_scale_object,
            fractional_scale: None,
            logical_size: (0, 0),
            surface: surface_state,
            phase,
            pending_show: None,
            first_configure: true,
            axis_active: false,
            generation,
        });
    }

    fn close_window(&mut self, slot: usize) {
        let trace = cfg!(layer_trace);
        if trace {
            eprintln!("[layer-trace] close_window slot={slot} entering");
        }
        let Some(window) = self.windows[slot].take() else {
            if trace {
                eprintln!("[layer-trace] close_window slot={slot} already closed");
            }
            return;
        };
        if trace {
            eprintln!(
                "[layer-trace] close_window slot={slot} core={} host={} layer={:?}",
                window.core.is_some(),
                window.host.is_some(),
                window.layer.as_ref().map(|layer| layer.wl_surface().id())
            );
        }
        if let Some(name) = window.output_name.clone()
            && !matches!(self.selector, OutputSelector::Default)
        {
            self.retained.insert(name, window.surface);
        }
        // a single-window session keeps its context so a reconnected output can create a window
        // again; multi sessions release everything belonging to this surface
        let recycle =
            matches!(&self.contexts, ContextSource::Single { .. }) && !matches!(self.selector, OutputSelector::Default);
        let (core, context) = (window.core, window.context);
        if recycle {
            let recycled = match core {
                Some(core) => Some(core.into_context()),
                None => context,
            };
            if let Some(mut context) = recycled {
                // Core::new rebinds these when the context is reused
                let desktop = context.as_mut();
                desktop.clipboard = None;
                desktop.host = None;
                desktop.pending_paste = None;
                desktop.paste_requested = false;
                desktop.quit = false;
                // stages are registered again when the context is reused
                desktop.profiler = Default::default();
                self.spare_contexts.push(context);
            }
        } else if let Some(mut core) = core {
            core.shutdown();
        }
        if trace {
            eprintln!("[layer-trace] close_window slot={slot} surface released");
        }
        if let Some(layer) = &window.layer {
            self.surface_slots.remove(&layer.wl_surface().id());
        }
        if let Some(output) = &window.output {
            self.output_slots.remove(&output.id());
        }
        if let Some(scale_object) = &window.fractional_scale_object {
            self.fractional_slots.remove(&scale_object.id());
        }
        for focused in self.keyboard_slots.values_mut() {
            if *focused == Some(slot) {
                *focused = None;
            }
        }
        self.touch_slots.retain(|_, owner| *owner != slot);
        self.touch_positions.retain(|id, _| self.touch_slots.contains_key(id));
        if self.pointer_slot == Some(slot) {
            self.pointer_slot = None;
        }
        // named and multi selectors stay alive without a window so a reconnected output can
        // create one again; the default selector exits when the compositor closes its surface
        if matches!(self.selector, OutputSelector::Default) && self.windows.iter().all(Option::is_none) {
            self.exit = true;
        }
        if trace {
            eprintln!("[layer-trace] close_window slot={slot} done, layer/host dropped");
        }
    }

    fn window_core_mut(&mut self, slot: usize) -> Option<&mut Core<A>> {
        self.windows.get_mut(slot)?.as_mut()?.core.as_mut()
    }

    fn release_keyboard(&mut self) {
        let Some(keyboard) = self.keyboard.take() else {
            return;
        };
        if let Some(slot) = self.keyboard_slots.remove(&keyboard.id()).flatten()
            && let Some(core) = self.window_core_mut(slot)
        {
            core.cancel_inputs();
            core.request_redraw();
        }
    }

    fn release_touch(&mut self) {
        self.touch = None;
        let mut slots: Vec<usize> = self.touch_slots.values().copied().collect();
        slots.sort_unstable();
        // one Cancel per window, not one per finger
        slots.dedup();
        for slot in slots {
            if let Some(core) = self.window_core_mut(slot) {
                core.cancel_inputs();
                core.request_redraw();
            }
        }
        self.touch_slots.clear();
        self.touch_positions.clear();
    }

    fn release_pointer(&mut self) {
        self.pointer = None;
        self.pointer_position = None;
        if let Some(slot) = self.pointer_slot.take()
            && let Some(core) = self.window_core_mut(slot)
        {
            core.push_input(Input::MouseLeave);
            core.request_redraw();
        }
    }

    fn handle_event(&mut self, slot: usize, generation: u64, event: Event<A::Input>) {
        let Some(window) = self.windows[slot].as_mut() else {
            return;
        };
        // ignore events from a waker that outlived the window now occupying this slot
        if window.generation != generation {
            return;
        }
        if let Some(core) = &mut window.core {
            core.handle_event(event);
        } else {
            window.pending_events.push(event);
        }
    }

    fn handle_configure(&mut self, slot: usize, configure: LayerSurfaceConfigure) -> Result<(), RunError> {
        let Some(window) = self.windows[slot].as_mut() else {
            return Ok(());
        };
        if window.layer.is_none() {
            return Ok(());
        }
        if window.first_configure {
            return self.finish_first_configure(slot, configure.new_size);
        }
        let Some(window) = self.windows[slot].as_mut() else {
            return Ok(());
        };
        let Some(layer) = window.layer.as_ref() else {
            return Ok(());
        };
        if window.phase == SurfacePhase::Settling {
            window.phase = SurfacePhase::Ready;
        }
        let (width, height) = resolve_configure_size(configure.new_size, window.surface.requested, window.logical_size);
        if width == 0 || height == 0 {
            return Ok(());
        }
        if std::env::var_os("BLIT_LAYER_LOG_SIZE").is_some() {
            eprintln!("configured {width}x{height}");
        }
        window.logical_size = (width, height);
        let scale = window.surface_scale(self.buffer_scale_supported);
        let size = PhysicalSize::new(
            (width as f32 * scale).round() as u32,
            (height as f32 * scale).round() as u32,
        );
        if let Some(viewport) = &window.viewport {
            viewport.set_destination(width as i32, height as i32);
        }
        let surface = layer.wl_surface();
        if surface.version() >= 3 {
            surface.set_buffer_scale(buffer_scale(
                window.scale,
                window.fractional_scale.is_some(),
                window.viewport.is_some(),
            ));
        }
        if let Some(host) = &window.host {
            host.set_size(size);
        }
        if let Some(core) = &mut window.core {
            core.resize(size)?;
        }
        Ok(())
    }

    fn finish_first_configure(&mut self, slot: usize, new_size: (u32, u32)) -> Result<(), RunError> {
        let Some(window) = self.windows[slot].as_mut() else {
            return Ok(());
        };
        let Some(layer) = window.layer.as_ref() else {
            return Ok(());
        };
        // nothing to attach the surface to yet
        if window.core.is_none() && window.context.is_none() {
            return Ok(());
        }
        let mut override_size = None;
        if let Some(show) = window.pending_show.take() {
            // the compositor's output is only reported after the surface is mapped, so fall
            // back to the first output here and update it when wl_surface.enter arrives
            let info = if window.output_info.name.is_some() {
                window.output_info.clone()
            } else {
                self.output_state
                    .outputs()
                    .next()
                    .and_then(|output| self.output_state.info(&output))
                    .map(LayerOutput::from_info)
                    .unwrap_or_else(LayerOutput::fallback)
            };
            let overrides = show(&info);
            let shown_size = overrides.size;
            let shown_margin = overrides.margin;
            let shown_region = overrides.input_region.clone();
            window.surface.apply_overrides(overrides, info.name.as_deref());
            if let Some(size) = shown_size {
                override_size = Some(size);
            }
            if let Some((width, height)) = shown_size {
                layer.set_size(width, height);
            }
            if let Some(margin) = shown_margin {
                layer.set_margin(margin.top, margin.right, margin.bottom, margin.left);
            }
            if let Some(region) = &shown_region {
                control::apply_input_region(&self.compositor, layer, region);
            }
            if shown_size.is_some() || shown_margin.is_some() || shown_region.is_some() {
                layer.commit();
            }
        }
        let size = resolve_override_size(new_size, window.surface.requested, window.logical_size, override_size);
        let (width, height) = size;
        if width == 0 || height == 0 {
            return Ok(());
        }
        if std::env::var_os("BLIT_LAYER_LOG_SIZE").is_some() {
            eprintln!("configured {width}x{height}");
        }
        window.logical_size = (width, height);
        let scale = window.surface_scale(self.buffer_scale_supported);
        let size = PhysicalSize::new(
            (width as f32 * scale).round() as u32,
            (height as f32 * scale).round() as u32,
        );
        if let Some(viewport) = &window.viewport {
            viewport.set_destination(width as i32, height as i32);
        }
        let surface = layer.wl_surface();
        if surface.version() >= 3 {
            surface.set_buffer_scale(buffer_scale(
                window.scale,
                window.fractional_scale.is_some(),
                window.viewport.is_some(),
            ));
        }
        window.first_configure = false;
        let frame_surface = surface.clone();
        let frame_qh = self.qh.clone();
        let request_frame: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            frame_surface.frame(&frame_qh, FrameCallbackData(frame_surface.clone()));
        });
        let host = Arc::new(LayerHost::new(
            self.conn.clone(),
            surface.clone(),
            self.ping.clone(),
            request_frame,
        ));
        host.set_size(size);
        host.set_scale(scale);
        window.host = Some(host.clone());
        if let Some(core) = window.core.as_mut() {
            // the application and its state survive a hide/show; only the surface changed
            core.reattach(host)?;
            core.set_layer_identity(slot, window.output_name.clone());
        } else {
            let Some(mut context) = window.context.take() else {
                return Ok(());
            };
            if let Some(handle) = self.shared_gpu.clone() {
                context.as_mut().graphics.set_shared(handle);
            }
            let clipboard = match &self.shared_clipboard {
                Some(clipboard) => clipboard.clone(),
                None => {
                    let clipboard = crate::clipboard::Clipboard::from_connection(self.conn.clone());
                    self.shared_clipboard = Some(clipboard.clone());
                    clipboard
                }
            };
            let mut core = Core::new(
                host,
                context,
                window.stages,
                window.input.clone(),
                true,
                Some(clipboard),
            )?;
            core.set_layer_identity(slot, window.output_name.clone());
            if self.shared_gpu.is_none() {
                self.shared_gpu = core.share_handle();
            }
            window.core = Some(core);
        }
        for event in window.pending_events.drain(..) {
            window.core.as_mut().expect("core").handle_event(event);
        }
        Ok(())
    }

    fn update_scale(&mut self, slot: usize) -> Result<(), RunError> {
        let Some(window) = self.windows[slot].as_mut() else {
            return Ok(());
        };
        let scale = window.surface_scale(self.buffer_scale_supported);
        let (width, height) = window.logical_size;
        // a preferred-scale event can arrive before the first configure, while the requested
        // size is still (0, 0). wp_viewport.set_destination rejects zero dimensions, so wait
        // for a real size; configure will apply the stored fractional scale itself.
        if width == 0 || height == 0 {
            return Ok(());
        }
        let size = PhysicalSize::new(
            (width as f32 * scale).round() as u32,
            (height as f32 * scale).round() as u32,
        );
        if let Some(viewport) = &window.viewport {
            viewport.set_destination(width as i32, height as i32);
        }
        let Some(layer) = window.layer.as_ref() else {
            return Ok(());
        };
        let surface = layer.wl_surface();
        if surface.version() >= 3 {
            surface.set_buffer_scale(buffer_scale(
                window.scale,
                window.fractional_scale.is_some(),
                window.viewport.is_some(),
            ));
        }
        if let Some(host) = &window.host {
            host.set_scale(scale);
            host.set_size(size);
        }
        if let Some(core) = &mut window.core {
            core.set_scale(scale)?;
        }
        Ok(())
    }

    fn hide_window(&mut self, slot: usize) -> Result<(), RunError> {
        let Some(window) = self.windows[slot].as_mut() else {
            return Ok(());
        };
        if !window.surface.visible {
            return Ok(());
        }
        window.surface.visible = false;
        window.pending_show = None;
        window.first_configure = false;
        window.axis_active = false;
        window.fractional_scale = None;
        window.logical_size = (0, 0);
        let host = window.core.as_mut().map(|core| core.detach());
        window.host = None;
        let layer = window.layer.take();
        let viewport = window.viewport.take();
        let scale_object = window.fractional_scale_object.take();
        if let Some(layer) = &layer {
            self.surface_slots.remove(&layer.wl_surface().id());
        }
        if let Some(scale_object) = &scale_object {
            self.fractional_slots.remove(&scale_object.id());
        }
        for focused in self.keyboard_slots.values_mut() {
            if *focused == Some(slot) {
                *focused = None;
            }
        }
        self.touch_slots.retain(|_, owner| *owner != slot);
        self.touch_positions.retain(|id, _| self.touch_slots.contains_key(id));
        if self.pointer_slot == Some(slot) {
            self.pointer_slot = None;
        }
        // the wgpu surface is already gone, so the wayland objects can be released now
        drop(viewport);
        drop(scale_object);
        drop(layer);
        drop(host);
        Ok(())
    }

    fn show_window(&mut self, slot: usize, overrides: Option<control::ShowWith>) -> Result<(), RunError> {
        let default = matches!(self.selector, OutputSelector::Default);
        let (old_output, name, visible) = {
            let Some(window) = self.windows[slot].as_ref() else {
                return Ok(());
            };
            (
                window.output.clone(),
                window.output_name.clone(),
                window.surface.visible,
            )
        };
        if visible {
            return Ok(());
        }
        // Default lets the compositor choose again, so it always gets None
        let target = if default {
            None
        } else {
            let mut found = None;
            for output in self.output_state.outputs() {
                if self.output_state.info(&output).and_then(|info| info.name) == name {
                    found = Some(output);
                    break;
                }
            }
            found.or(old_output.clone())
        };
        let info = target
            .as_ref()
            .and_then(|output| self.output_state.info(output))
            .map(LayerOutput::from_info)
            .unwrap_or_else(LayerOutput::fallback);
        let Some(window) = self.windows[slot].as_mut() else {
            return Ok(());
        };
        window.surface.visible = true;
        window.pending_show = overrides;
        window.first_configure = true;
        window.logical_size = (0, 0);
        window.fractional_scale = None;
        window.axis_active = false;
        if default {
            // wait for wl_surface.enter to report the compositor's current default output
            window.output = None;
            window.output_name = None;
            window.output_info = LayerOutput::fallback();
        } else {
            window.output_info = info;
            window.output_name = window.output_info.name.clone();
            window.scale = window.output_info.scale;
            window.output = target.clone();
            if let Some(old) = &old_output
                && self.output_slots.get(&old.id()) == Some(&slot)
            {
                self.output_slots.remove(&old.id());
            }
            if let Some(output) = &target {
                self.output_slots.insert(output.id(), slot);
            }
        }
        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            control::sctk_layer(window.surface.layer),
            Some(self.settings.namespace.clone()),
            target.as_ref(),
        );
        window.surface.apply(&layer, &self.compositor);
        let fractional_scale_object = self
            .fractional_manager
            .as_ref()
            .map(|manager| manager.get_fractional_scale(layer.wl_surface(), &self.qh, GlobalData));
        let viewport = self
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(layer.wl_surface(), &self.qh, GlobalData));
        let surface_id = layer.wl_surface().id();
        if let Some(scale_object) = &fractional_scale_object {
            self.fractional_slots.insert(scale_object.id(), slot);
        }
        self.surface_slots.insert(surface_id, slot);
        layer.commit();
        window.layer = Some(layer);
        window.viewport = viewport;
        window.fractional_scale_object = fractional_scale_object;
        Ok(())
    }

    fn apply_visibility(&mut self) -> Result<(), RunError> {
        enum Action {
            Hide,
            Show(Option<control::ShowWith>),
        }
        let mut actions = Vec::new();
        let default = matches!(self.selector, OutputSelector::Default);
        for slot in 0..self.windows.len() {
            let Some(window) = self.windows[slot].as_mut() else {
                continue;
            };
            let scale = window.surface_scale(self.buffer_scale_supported);
            // a hidden window reports no output; Default also has none until it is mapped
            let output = if !window.surface.visible || (default && window.output.is_none()) {
                None
            } else {
                Some(&window.output_info)
            };
            let control = window.core.as_mut().and_then(Core::layer_control_mut);
            let visibility = control::drain(
                control,
                window.layer.as_ref(),
                &mut window.surface,
                output,
                scale,
                Some(&self.compositor),
            );
            match visibility {
                Some(control::Visibility::Hide) if window.surface.visible => {
                    actions.push((slot, Action::Hide));
                }
                Some(control::Visibility::Show(overrides)) if !window.surface.visible => {
                    actions.push((slot, Action::Show(overrides)));
                }
                _ => {}
            }
        }
        for (slot, action) in actions {
            match action {
                Action::Hide => self.hide_window(slot)?,
                Action::Show(overrides) => self.show_window(slot, overrides)?,
            }
        }
        Ok(())
    }

    fn tick(&mut self) -> Result<bool, RunError> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        self.apply_visibility()?;
        for slot in 0..self.windows.len() {
            let Some(window) = self.windows[slot].as_mut() else {
                continue;
            };
            let can_present = window.host.as_ref().is_some_and(|host| host.can_present());
            if window.phase != SurfacePhase::Ready {
                if window.phase == SurfacePhase::AwaitingOutput
                    && can_present
                    && let Some(core) = &mut window.core
                {
                    core.present_blank()?;
                }
                continue;
            }
            if can_present {
                let redraw = window.host.as_ref().is_some_and(|host| host.take_redraw());
                if (redraw
                    || window
                        .core
                        .as_ref()
                        .is_some_and(|core| matches!(core.next_wake(), Wake::Redraw)))
                    && let Some(core) = &mut window.core
                {
                    match core.redraw() {
                        Ok(Flow::Quit) => self.exit = true,
                        Err(error) => return Err(error),
                        Ok(Flow::Continue) => {}
                    }
                }
            } else if !window.surface.visible
                && let Some(core) = &mut window.core
                && core.has_pending_work()
            {
                // a hidden window still runs the app for events, without painting or presenting
                match core.redraw_hidden() {
                    Ok(Flow::Quit) => self.exit = true,
                    Err(error) => return Err(error),
                    Ok(Flow::Continue) => {}
                }
            }
        }
        // a hidden build may have asked to show the window again
        self.apply_visibility()?;
        if self.exit {
            for window in self.windows.iter_mut().flatten() {
                if let Some(core) = &mut window.core {
                    core.suspend();
                }
            }
            if cfg!(layer_trace) {
                eprintln!("[layer-trace] session exit: dropping shared GPU");
            }
            self.shared_gpu = None;
        }
        Ok(!self.exit)
    }
}

impl<A: LayerApp> CompositorHandler for Inner<A> {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        let Some(slot) = self.surface_slots.get(&surface.id()).copied() else {
            return;
        };
        if let Some(window) = self.windows[slot].as_mut() {
            window.scale = factor;
        }
        if let Err(error) = self.update_scale(slot) {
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
        let Some(slot) = self.surface_slots.get(&surface.id()).copied() else {
            return;
        };
        if let Some(host) = self.windows[slot].as_ref().and_then(|window| window.host.as_ref()) {
            host.frame_done();
            host.request_redraw();
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        let default = matches!(self.selector, OutputSelector::Default);
        let Some(slot) = self.surface_slots.get(&surface.id()).copied() else {
            return;
        };
        // Default always learns its output here; other selectors only when it was unknown
        let track = default
            || self.windows[slot]
                .as_ref()
                .is_some_and(|window| window.output.is_none());
        if !track {
            return;
        }
        let info = self
            .output_state
            .info(output)
            .map(LayerOutput::from_info)
            .unwrap_or_else(LayerOutput::fallback);
        if let Some(window) = self.windows[slot].as_mut() {
            window.output = Some(output.clone());
            window.output_name = info.name.clone();
            window.scale = info.scale;
            window.output_info = info;
        }
        if !default {
            self.output_slots.insert(output.id(), slot);
        }
        if self.windows[slot]
            .as_ref()
            .is_some_and(|window| window.phase == SurfacePhase::AwaitingOutput)
        {
            self.place_window(slot);
        }
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        let Some(slot) = self.surface_slots.get(&surface.id()).copied() else {
            return;
        };
        if let Some(window) = self.windows[slot].as_mut()
            && window.output.as_ref().is_some_and(|current| current == output)
        {
            window.output = None;
            window.output_name = None;
            window.output_info = LayerOutput::fallback();
        }
    }
}

impl<A: LayerApp> OutputHandler for Inner<A> {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.wants_output(&output) {
            self.create_window(Some(output));
        }
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.wants_output(&output) {
            self.create_window(Some(output));
        }
    }

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        let slot = self.output_slots.get(&output.id()).copied();
        if cfg!(layer_trace) {
            eprintln!("[layer-trace] output_destroyed {:?} slot={slot:?}", output.id());
        }
        if let Some(slot) = slot {
            self.close_window(slot);
        }
    }
}

impl<A: LayerApp> LayerShellHandler for Inner<A> {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        let slot = self.surface_slots.get(&layer.wl_surface().id()).copied();
        if cfg!(layer_trace) {
            eprintln!("[layer-trace] layer closed {:?} slot={slot:?}", layer.wl_surface().id());
        }
        if let Some(slot) = slot {
            self.close_window(slot);
        }
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        let Some(slot) = self.surface_slots.get(&layer.wl_surface().id()).copied() else {
            return;
        };
        if let Err(error) = self.handle_configure(slot, configure) {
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
                let callback = Box::new(|inner: &mut Self, keyboard: &WlKeyboard, event: KeyEvent| {
                    inner.key_input(keyboard, &event, true, true);
                });
                if let Ok(keyboard) = self
                    .seat_state
                    .get_keyboard_with_repeat(qh, &seat, None, handle, callback)
                {
                    self.keyboard_slots.insert(keyboard.id(), None);
                    self.keyboard = Some(keyboard);
                }
            }
            Capability::Pointer if self.pointer.is_none() => {
                let pointer: Result<ThemedPointer, _> = self.seat_state.get_pointer_with_theme::<_, ()>(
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
            Capability::Keyboard => self.release_keyboard(),
            Capability::Pointer => self.release_pointer(),
            Capability::Touch => self.release_touch(),
            _ => {}
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {
        self.release_keyboard();
        self.release_pointer();
        self.release_touch();
    }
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
        scale_object: &WpFractionalScaleV1,
        event: FractionalScaleEvent,
        _: &GlobalData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let FractionalScaleEvent::PreferredScale { scale } = event else {
            return;
        };
        let Some(slot) = state.fractional_slots.get(&scale_object.id()).copied() else {
            return;
        };
        if let Some(window) = state.windows[slot].as_mut() {
            window.fractional_scale = Some(scale as f32 / 120.0);
        }
        if let Err(error) = state.update_scale(slot) {
            state.error = Some(error);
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

delegate_registry!(@<A: LayerApp> Inner<A>);
smithay_client_toolkit::delegate_dispatch2!(@<A: LayerApp> Inner<A>);

#[cfg(test)]
mod tests {
    use super::{
        OutputSelector, buffer_scale, effective_scale, resolve_configure_size, resolve_override_size, selector_matches,
        wait_time,
    };
    use std::time::Duration;

    #[test]
    fn configure_size_prefers_compositor_then_request_then_logical() {
        assert_eq!(resolve_configure_size((1920, 32), (0, 40), (800, 30)), (1920, 32));
        assert_eq!(resolve_configure_size((0, 0), (800, 40), (640, 30)), (800, 40));
        assert_eq!(resolve_configure_size((0, 0), (0, 40), (640, 30)), (640, 40));
        assert_eq!(resolve_configure_size((0, 0), (0, 0), (0, 0)), (0, 0));
    }

    #[test]
    fn size_overrides_only_replace_the_axes_they_name() {
        // a zero axis keeps the compositor's value
        assert_eq!(
            resolve_override_size((1920, 1080), (0, 40), (0, 0), Some((0, 40))),
            (1920, 40)
        );
        assert_eq!(
            resolve_override_size((1920, 1080), (0, 40), (0, 0), Some((2560, 0))),
            (2560, 1080)
        );
        assert_eq!(
            resolve_override_size((0, 0), (800, 40), (640, 30), Some((0, 0))),
            (800, 40)
        );
        assert_eq!(resolve_override_size((1920, 1080), (0, 40), (0, 0), None), (1920, 1080));
    }

    #[test]
    fn wait_time_caps_the_app_deadline_with_the_timeout() {
        let short = Duration::from_millis(5);
        let long = Duration::from_millis(10);
        assert_eq!(wait_time(Some(short), Some(long)), Some(short));
        assert_eq!(wait_time(Some(long), Some(short)), Some(short));
        assert_eq!(wait_time(Some(short), None), Some(short));
        assert_eq!(wait_time(None, Some(short)), Some(short));
        assert_eq!(wait_time(None, None), None);
        assert_eq!(wait_time(Some(Duration::ZERO), Some(long)), Some(Duration::ZERO));
    }

    #[test]
    fn buffer_scale_uses_one_only_with_a_fractional_viewport() {
        assert_eq!(buffer_scale(2, true, true), 1);
        assert_eq!(buffer_scale(2, true, false), 2);
        assert_eq!(buffer_scale(2, false, true), 2);
        assert_eq!(buffer_scale(0, false, false), 1);
    }

    #[test]
    fn effective_scale_uses_the_fraction_only_with_a_viewport() {
        assert_eq!(effective_scale(Some(1.5), true, 2, true), 1.5);
        assert_eq!(effective_scale(Some(1.5), true, 2, false), 1.5);
        assert_eq!(effective_scale(Some(1.5), false, 2, true), 2.0);
        assert_eq!(effective_scale(None, true, 2, false), 2.0);
        assert_eq!(effective_scale(None, false, 0, true), 1.0);
    }

    #[test]
    fn effective_scale_without_a_viewport_needs_buffer_scale() {
        assert_eq!(effective_scale(None, false, 2, true), 2.0);
        assert_eq!(effective_scale(None, false, 2, false), 1.0);
        assert_eq!(effective_scale(Some(1.5), false, 2, false), 1.0);
    }

    #[test]
    fn selectors_match_output_names() {
        assert!(selector_matches(&OutputSelector::All, None));
        assert!(selector_matches(&OutputSelector::All, Some("eDP-1")));
        assert!(!selector_matches(&OutputSelector::Default, Some("eDP-1")));
        assert!(selector_matches(&OutputSelector::Name("eDP-1".into()), Some("eDP-1")));
        assert!(!selector_matches(
            &OutputSelector::Name("eDP-1".into()),
            Some("HDMI-A-1")
        ));
        assert!(!selector_matches(&OutputSelector::Name("eDP-1".into()), None));
        let names = OutputSelector::Names(vec!["eDP-1".into(), "DP-2".into()]);
        assert!(selector_matches(&names, Some("DP-2")));
        assert!(!selector_matches(&names, Some("HDMI-A-1")));
        assert!(!selector_matches(&names, None));
    }
}
