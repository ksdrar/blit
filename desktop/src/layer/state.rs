use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use blit_executor::LocalExecutor;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState, FrameCallbackData},
    delegate_registry,
    globals::GlobalData,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            EventLoop, LoopHandle,
            channel::{Event as ChannelEvent, Sender, channel},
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
    },
    registry::{ProvidesRegistryState, RegistryState},
    seat::{Capability, SeatHandler, SeatState, keyboard::KeyEvent, pointer::ThemedPointer},
    shell::{
        WaylandSurface,
        wlr_layer::{LayerShell, LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    },
    shm::{Shm, ShmHandler},
};
use winit::dpi::PhysicalSize;

use super::{LayerApp, LayerOutput, LayerSettings, LayerSettingsOverrides, OutputSelector, control, host::LayerHost};
use crate::{
    EventLoopProxy, RunError, SurfaceHost, TaskScope,
    core::{Core, Flow, Parked, UNPRESENTED_BUILD_GRACE, Wake},
    event_loop::{Event, Waker},
};

/// owns the calloop event loop and the wayland state it dispatches into
pub(crate) struct State<A: LayerApp> {
    event_loop: EventLoop<'static, Inner<A>>,
    inner: Inner<A>,
}

/// one layer surface and its blit application
pub(super) struct Window<A: LayerApp> {
    // fields drop in declaration order: the core or parked context (which own the GPU backend)
    // must release their surface before the wayland objects below are destroyed, even when
    // a window is dropped without going through close_window/hide_window first
    pub(super) core: Option<Core<A>>,
    pub(super) parked: Option<Parked<A>>,
    pub(super) host: Option<Arc<LayerHost>>,
    pub(super) viewport: Option<WpViewport>,
    // keeps the scale object alive so the compositor keeps sending preferred-scale events
    pub(super) fractional_scale_object: Option<WpFractionalScaleV1>,
    // none while the window is hidden and its surface has been released
    pub(super) layer: Option<LayerSurface>,
    pub(super) output: Option<wl_output::WlOutput>,
    pub(super) output_info: LayerOutput,
    pub(super) wake_identity: Arc<std::sync::Mutex<(usize, u64)>>,
    pub(super) input: EventLoopProxy<A::Input>,
    pub(super) pending_events: Vec<Event<A::Input>>,
    pub(super) fractional_scale: Option<f32>,
    pub(super) logical_size: (u32, u32),
    // config base plus runtime LayerControl requests, without per-output overrides;
    // None until the first output is known (a Default placeholder)
    pub(super) runtime: Option<control::SurfaceState>,
    // the output the settings were last computed for, to avoid re-running on unchanged info
    pub(super) last_settings_output: Option<LayerOutput>,
    pub(super) configured_once: bool,
    // the effective settings applied to the live surface: runtime merged with the current
    // output's overrides
    pub(super) surface: control::SurfaceState,
    pub(super) pending_show: Option<control::ShowWith>,
    pub(super) first_configure: bool,
    pub(super) phase: SurfacePhase,
    pub(super) axis_active: bool,
    // identifies this window instance while its slot may be reused
    pub(super) generation: u64,
    // when unpresented work was first seen waiting on a frame callback that did not
    // arrive (for example while the output is DPMS-off); reset by unpresented builds
    pub(super) stalled_redraw_since: Option<Instant>,
}

impl<A: LayerApp> Window<A> {
    fn surface_scale(&self, buffer_scale_supported: bool) -> f32 {
        // a viewport maps the buffer to the logical size, so it takes the fractional scale
        // when known; without one, the integer scale needs wl_surface.set_buffer_scale, and
        // without that the buffer is logical size
        match (self.fractional_scale, self.viewport.is_some()) {
            (Some(fractional), true) => fractional,
            _ if self.viewport.is_some() || buffer_scale_supported => self.output_info.scale.max(1) as f32,
            _ => 1.0,
        }
    }

    fn sync_fractional_scale(&mut self) {
        self.output_info.fractional_scale = self.fractional_scale;
    }
}

/// where a session's contexts and output settings come from; a single window creates its
/// context once (output_settings may still re-run), multi creates one per output
pub(super) enum ContextSource<A: LayerApp> {
    Single {
        make_context: Option<Box<dyn FnOnce(EventLoopProxy<A::Input>, TaskScope<A::Context, A>) -> (A, A::Context)>>,
        output_settings: Box<dyn FnMut(&LayerOutput) -> LayerSettingsOverrides>,
    },
    Multi {
        make_context:
            Box<dyn FnMut(&LayerOutput, EventLoopProxy<A::Input>, TaskScope<A::Context, A>) -> (A, A::Context)>,
        output_settings: Box<dyn FnMut(&LayerOutput) -> LayerSettingsOverrides>,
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
    conn: Connection,
    // one clipboard worker for the whole session, shared by every window
    shared_clipboard: Option<crate::clipboard::Clipboard>,
    // keeps the channel open until every core owns a waker
    sender: Sender<(usize, u64, Event<A::Input>)>,
    exit: bool,
    error: Option<RunError>,

    loop_handle: LoopHandle<'static, Inner<A>>,
    qh: QueueHandle<Inner<A>>,
    fractional_manager: Option<WpFractionalScaleManagerV1>,
    viewporter: Option<WpViewporter>,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    cursor_surface: wl_surface::WlSurface,

    pub(super) windows: Vec<Option<Window<A>>>,
    // one Vulkan device shared by every layer surface in this session
    shared_gpu: Option<crate::wgpu::SharedHandle>,
    pub(super) surface_slots: HashMap<ObjectId, usize>,
    output_slots: HashMap<ObjectId, usize>,
    pub(super) keyboard_slots: HashMap<ObjectId, Option<usize>>,
    pub(super) touch_slots: HashMap<i32, usize>,
    pub(super) touch_positions: HashMap<i32, (f64, f64)>,
    fractional_slots: HashMap<ObjectId, usize>,

    pub(super) pointer: Option<ThemedPointer>,
    keyboard: Option<WlKeyboard>,
    touch: Option<WlTouch>,
    pub(super) pointer_slot: Option<usize>,
    // last cursor icon applied to the pointer, so unchanged requests cost nothing
    pub(super) cursor: Option<blit::input::CursorIcon>,

    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,

    settings: LayerSettings,
    selector: OutputSelector,
    contexts: ContextSource<A>,
    // recycled single-window apps, contexts and executors, reused when a reconnected output
    // creates a window again
    spare_contexts: Vec<(Parked<A>, Arc<std::sync::Mutex<(usize, u64)>>)>,
    // surfaces from a wl_compositor older than version 3 cannot set a buffer scale
    buffer_scale_supported: bool,
    // runtime settings of outputs whose surface closed, restored when the output comes back;
    // output overrides are re-derived via output_settings at that point
    retained: HashMap<String, control::SurfaceState>,
    multi: bool,
    // outputs are enumerated once after the first dispatch, when sctk has their info
    outputs_checked: bool,
    next_generation: u64,
}

/// resolves a configure size, preferring the compositor, then the last request,
/// then the last configured size for axes the compositor leaves to the client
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

/// points a surface's viewport and buffer scale at a logical size and returns the physical size
/// to render at
fn present_size(
    surface: &wl_surface::WlSurface,
    viewport: Option<&WpViewport>,
    logical: (u32, u32),
    scale: f32,
    int_scale: i32,
    fractional: bool,
) -> PhysicalSize<u32> {
    if let Some(viewport) = viewport {
        viewport.set_destination(logical.0 as i32, logical.1 as i32);
    }
    if surface.version() >= 3 {
        // 1 when a viewport applies a fractional scale, otherwise the integer output scale
        // (never 0, which is a protocol error)
        surface.set_buffer_scale(if fractional && viewport.is_some() {
            1
        } else {
            int_scale.max(1)
        });
    }
    PhysicalSize::new(
        (logical.0 as f32 * scale).round() as u32,
        (logical.1 as f32 * scale).round() as u32,
    )
}

impl<A: LayerApp> State<A> {
    pub fn new(settings: LayerSettings, contexts: ContextSource<A>) -> Result<Self, RunError> {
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

        let selector = settings.output.clone();
        let buffer_scale_supported = compositor.wl_compositor().version() >= 3;
        let multi = matches!(contexts, ContextSource::Multi { .. });
        let mut inner = Inner {
            conn,
            shared_clipboard: None,
            sender: sender.clone(),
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
            pointer_slot: None,
            cursor: None,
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

    pub fn pump(&mut self, timeout: Option<Duration>) -> Result<bool, RunError> {
        if self.inner.exit {
            return Ok(false);
        }
        let mut wake: Option<Duration> = None;
        let now = Instant::now();
        for window in self.inner.windows.iter().flatten() {
            let Some(core) = window.core.as_ref() else {
                continue;
            };
            let wake_kind = core.next_wake();
            let can_present = window.host.as_ref().is_some_and(|host| host.can_present());
            let forced = window.host.as_ref().is_some_and(|host| host.forced());
            // a visible Ready window whose frame callback is outstanding still wakes: for
            // timer and present-retry deadlines, and at the unpresented-build grace expiry
            // while work waits on the callback (which a DPMS-off output never answers)
            let stall_deadline = window.stalled_redraw_since.map(|since| since + UNPRESENTED_BUILD_GRACE);
            let stalled = window.phase == SurfacePhase::Ready && window.surface.visible && !can_present;
            // Ready windows wake on pending work once a frame may present; a stalled visible
            // window also wakes for pending work and its grace deadline; AwaitingOutput
            // windows additionally wake for a present-retry deadline while they blank
            // pending build work counts, but a dirty frame alone does not: the frame
            // callback event itself wakes dispatch to present it, so waking here would
            // only poll at the grace cadence while stalled
            let candidate = match window.phase {
                SurfacePhase::Ready => {
                    can_present
                        || (stalled
                            && (stall_deadline.is_some()
                                || core.has_pending_build()
                                || matches!(wake_kind, Wake::Until(_))))
                }
                SurfacePhase::AwaitingOutput => {
                    (can_present && !core.has_blanked()) || matches!(wake_kind, Wake::Until(_))
                }
                SurfacePhase::Settling => false,
            };
            if !candidate {
                continue;
            }
            // a stalled redraw waits out its grace instead of spinning on a zero timeout;
            // tick records the stall start, so an unrecorded stall waits a full grace here
            let offer = match wake_kind {
                Wake::Redraw if stalled && forced => Some(Duration::ZERO),
                Wake::Redraw if stalled => Some(
                    stall_deadline
                        .map(|deadline| deadline.saturating_duration_since(now))
                        .unwrap_or(UNPRESENTED_BUILD_GRACE),
                ),
                Wake::Redraw => {
                    wake = Some(Duration::ZERO);
                    break;
                }
                Wake::Until(instant) => {
                    let due = instant.checked_duration_since(now).unwrap_or(Duration::ZERO);
                    Some(match stall_deadline {
                        Some(stall) if stalled => due.min(stall.saturating_duration_since(now)),
                        _ => due,
                    })
                }
                // a deferred window reporting Idle with build work pending has no
                // recorded stall yet: probe after one grace so tick can record it
                Wake::Idle => match stall_deadline {
                    Some(stall) if stalled => Some(stall.saturating_duration_since(now)),
                    _ if stalled => Some(UNPRESENTED_BUILD_GRACE),
                    _ => None,
                },
            };
            if let Some(offer) = offer {
                wake = Some(match wake {
                    Some(current) => current.min(offer),
                    None => offer,
                });
            }
        }
        // the shorter of the next app deadline and the caller's timeout; `None` means no limit
        let wait = match (wake, timeout) {
            (Some(wake), Some(timeout)) => Some(wake.min(timeout)),
            (Some(wake), None) => Some(wake),
            (None, timeout) => timeout,
        };
        if let Err(error) = self.event_loop.dispatch(wait, &mut self.inner) {
            return Err(RunError::Wayland(error.to_string()));
        }
        self.inner.check_outputs()?;
        self.inner.tick()
    }
}

impl<A: LayerApp> Inner<A> {
    fn wants_output(&self, output: &wl_output::WlOutput) -> bool {
        let name = self.output_state.info(output).and_then(|info| info.name);
        match &self.selector {
            OutputSelector::All => true,
            OutputSelector::Names(names) => name
                .as_deref()
                .is_some_and(|name| names.iter().any(|wanted| wanted == name)),
            OutputSelector::Name(wanted) => name.as_deref() == Some(wanted.as_str()),
            OutputSelector::Default => false,
        }
    }

    /// runs once after the first dispatch: fails fast for a missing single output and warns for
    /// the selectors that intentionally wait for hotplug
    fn check_outputs(&mut self) -> Result<(), RunError> {
        if self.outputs_checked {
            return Ok(());
        }
        self.outputs_checked = true;
        // every connected output's name, with a placeholder when the compositor exposes none
        let connected: Vec<String> = self
            .output_state
            .outputs()
            .map(|output| {
                self.output_state
                    .info(&output)
                    .and_then(|info| info.name)
                    .unwrap_or_else(|| "<unnamed>".into())
            })
            .collect();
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
                if connected.is_empty() {
                    eprintln!("warning: waiting for an output");
                }
            }
            OutputSelector::Default => {}
        }
        Ok(())
    }

    fn output_settings(&mut self, output: &LayerOutput) -> LayerSettingsOverrides {
        match &mut self.contexts {
            ContextSource::Single { output_settings, .. } | ContextSource::Multi { output_settings, .. } => {
                output_settings(output)
            }
        }
    }

    /// re-runs `output_settings` for a window whose output or fractional scale changed, then
    /// recomputes its effective settings from the runtime state plus the new overrides, so a
    /// previous output's overrides do not stick
    ///
    /// skipped before the first configure (the initial settings were already applied when the
    /// surface was created, and the first preferred-scale event typically arrives before
    /// then) and when the output is unchanged since the last run
    fn refresh_output_settings(&mut self, slot: usize) {
        let output = {
            let Some(window) = self.windows[slot].as_ref() else {
                return;
            };
            if !window.configured_once
                || window.phase == SurfacePhase::AwaitingOutput
                || window.phase == SurfacePhase::Settling
                || window.last_settings_output.as_ref() == Some(&window.output_info)
            {
                return;
            }
            window.output_info.clone()
        };
        let overrides = self.output_settings(&output);
        let Some(window) = self.windows[slot].as_mut() else {
            return;
        };
        window.last_settings_output = Some(output);
        let Some(runtime) = &window.runtime else {
            return;
        };
        let mut merged = runtime
            .clone()
            .with_output_settings(overrides, window.output_info.name.as_deref());
        // visibility is tracked on the effective state by hide/show, not by runtime requests
        merged.visible = window.surface.visible;
        if merged == window.surface {
            return;
        }
        let requested_changed = merged.requested != window.surface.requested;
        window.surface = merged;
        if requested_changed && window.phase == SurfacePhase::Ready && window.layer.is_some() {
            // wait for the compositor's configure for the new size instead of presenting
            // an intermediate frame at the old size
            window.phase = SurfacePhase::Settling;
        }
        if let Some(layer) = &window.layer {
            window.surface.apply(layer, &self.compositor);
            layer.commit();
        }
    }

    /// applies the output's settings to a placeholder once the compositor has placed it there;
    /// a deferred show_with, if any, is stored as a runtime request and applied over them
    fn place_window(&mut self, slot: usize) {
        let output = {
            let Some(window) = self.windows[slot].as_ref() else {
                return;
            };
            window.output_info.clone()
        };
        let overrides = self.output_settings(&output);
        let show_overrides = {
            let Some(window) = self.windows[slot].as_mut() else {
                return;
            };
            window.pending_show.take().map(|show| show(&output))
        };
        let Some(window) = self.windows[slot].as_mut() else {
            return;
        };
        window.last_settings_output = Some(output.clone());
        if window.runtime.is_none() {
            window.runtime = Some(control::SurfaceState::new(&self.settings));
        }
        let visible = window.surface.visible;
        let runtime = window.runtime.clone().expect("runtime set above");
        let mut effective = runtime.clone().with_output_settings(overrides, output.name.as_deref());
        if let Some(show) = show_overrides {
            // show_with persists as a runtime request, applied over the output's overrides
            window.runtime = Some(runtime.with_output_settings(show.clone(), output.name.as_deref()));
            effective = effective.with_output_settings(show, output.name.as_deref());
        }
        effective.visible = visible;
        window.surface = effective;
        if let Some(layer) = &window.layer {
            window.surface.apply(layer, &self.compositor);
            layer.commit();
        }
        // the placeholder surface was 1x1, whatever requests were recorded meanwhile
        window.phase = if window.surface.requested == (1, 1) {
            SurfacePhase::Ready
        } else {
            SurfacePhase::Settling
        };
        if let Err(error) = self.update_scale(slot) {
            self.error = Some(error);
        }
    }

    /// creates a layer surface with its settings applied and committed, plus the fractional
    /// scale and viewport objects when the compositor offers them
    fn make_layer_surface(
        &mut self,
        state: &control::SurfaceState,
        output: Option<&wl_output::WlOutput>,
    ) -> (LayerSurface, Option<WpViewport>, Option<WpFractionalScaleV1>) {
        let surface = self.compositor.create_surface(&self.qh);
        let layer = self.layer_shell.create_layer_surface(
            &self.qh,
            surface,
            control::sctk_layer(state.layer),
            Some(self.settings.namespace.clone()),
            output,
        );
        state.apply(&layer, &self.compositor);
        let fractional_scale_object = self
            .fractional_manager
            .as_ref()
            .map(|manager| manager.get_fractional_scale(layer.wl_surface(), &self.qh, GlobalData));
        let viewport = self
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(layer.wl_surface(), &self.qh, GlobalData));
        layer.commit();
        (layer, viewport, fractional_scale_object)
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
        let settings = self.settings.clone();
        let slot = self
            .windows
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.windows.len());
        let generation = self.next_generation;
        // a recycled single window keeps its executor; its wake closure and the app's stored
        // proxy read the slot/generation from this shared cell, updated here on reuse
        let spare = matches!(&self.contexts, ContextSource::Single { .. })
            .then(|| self.spare_contexts.pop())
            .flatten();
        let identity = match &spare {
            Some((_, identity)) => identity.clone(),
            None => Arc::new(std::sync::Mutex::new((slot, generation))),
        };
        if spare.is_some() {
            *identity.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = (slot, generation);
        }
        let proxy = EventLoopProxy {
            inner: Waker::Layer {
                sender: self.sender.clone(),
                identity: identity.clone(),
            },
        };
        let parked = match spare {
            Some((parked, _)) => parked,
            None => {
                let task_sender = self.sender.clone();
                let task_identity = identity.clone();
                let executor = LocalExecutor::new(move || {
                    let (window, generation) = *task_identity.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let _ = task_sender.send((window, generation, Event::TasksReady));
                });
                let scope = executor.root();
                let (app, context) = match &mut self.contexts {
                    ContextSource::Single { make_context, .. } => match make_context.take() {
                        Some(make_context) => make_context(proxy.clone(), scope),
                        None => return,
                    },
                    ContextSource::Multi { make_context, .. } => make_context(&layer_output, proxy.clone(), scope),
                };
                Parked { app, context, executor }
            }
        };
        let name = layer_output.name.as_deref();
        let (runtime, surface_state, phase, last_settings_output, hidden) = if output.is_none() {
            (
                None,
                control::SurfaceState::placeholder(),
                SurfacePhase::AwaitingOutput,
                None,
                false,
            )
        } else {
            let runtime = match layer_output.name.as_ref().and_then(|key| self.retained.remove(key)) {
                Some(retained) => retained,
                None => control::SurfaceState::new(&settings),
            };
            let overrides = self.output_settings(&layer_output);
            let surface_state = runtime.clone().with_output_settings(overrides.clone(), name);
            let hidden = !runtime.visible;
            (
                Some(runtime),
                surface_state,
                SurfacePhase::Ready,
                Some(layer_output.clone()),
                hidden,
            )
        };

        let (layer, viewport, fractional_scale_object) = if hidden {
            (None, None, None)
        } else {
            let (layer, viewport, fractional_scale_object) = self.make_layer_surface(&surface_state, output.as_ref());
            (Some(layer), viewport, fractional_scale_object)
        };

        if slot == self.windows.len() {
            self.windows.push(None);
        }
        self.next_generation += 1;
        if let Some(layer) = &layer {
            self.surface_slots.insert(layer.wl_surface().id(), slot);
        }
        if let Some(output) = &output {
            self.output_slots.insert(output.id(), slot);
        }
        if let Some(scale_object) = &fractional_scale_object {
            self.fractional_slots.insert(scale_object.id(), slot);
        }
        self.windows[slot] = Some(Window {
            layer,
            output,
            output_info: layer_output,
            host: None,
            core: None,
            parked: Some(parked),
            wake_identity: identity,
            input: proxy,
            pending_events: Vec::new(),
            viewport,
            fractional_scale_object,
            fractional_scale: None,
            logical_size: (0, 0),
            runtime,
            last_settings_output,
            configured_once: false,
            surface: surface_state,
            phase,
            pending_show: None,
            first_configure: true,
            axis_active: false,
            generation,
            stalled_redraw_since: None,
        });
    }

    /// drops this slot's keyboard, touch and pointer routing
    fn clear_input_slots(&mut self, slot: usize) {
        if self.pointer_slot == Some(slot) {
            self.cursor = None;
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
    }

    fn close_window(&mut self, slot: usize) {
        let Some(window) = self.windows[slot].take() else {
            return;
        };
        if !matches!(self.selector, OutputSelector::Default)
            && let (Some(name), Some(mut runtime)) = (window.output_info.name.clone(), window.runtime.clone())
        {
            runtime.visible = window.surface.visible;
            self.retained.insert(name, runtime);
        }
        // a single-window session keeps its app, context and executor so a reconnected output
        // can create a window again; multi sessions release everything belonging to this surface
        let recycle =
            matches!(&self.contexts, ContextSource::Single { .. }) && !matches!(self.selector, OutputSelector::Default);
        let wake_identity = window.wake_identity;
        let parked = match window.core {
            Some(core) if recycle => Some(core.into_parts()),
            Some(mut core) => {
                core.shutdown();
                None
            }
            None => window.parked,
        };
        if recycle && let Some(mut parked) = parked {
            parked.reset();
            self.spare_contexts.push((parked, wake_identity));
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
        self.clear_input_slots(slot);
        // named and multi selectors stay alive without a window so a reconnected output can
        // create one again; the default selector exits when the compositor closes its surface
        if matches!(self.selector, OutputSelector::Default) && self.windows.iter().all(Option::is_none) {
            self.exit = true;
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
            }
        }
        self.touch_slots.clear();
        self.touch_positions.clear();
    }

    fn release_pointer(&mut self) {
        self.pointer = None;
        self.cursor = None;
        if let Some(slot) = self.pointer_slot.take()
            && let Some(core) = self.window_core_mut(slot)
        {
            core.cancel_inputs();
        }
    }

    /// events for a closed window are dropped: there is no surface to deliver them to, and
    /// a recycled slot must not receive its predecessor's events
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
        let window = self.windows[slot].as_mut().expect("window checked above");
        let layer = window.layer.as_ref().expect("layer checked above");
        let (width, height) = resolve_configure_size(configure.new_size, window.surface.requested, window.logical_size);
        if width == 0 || height == 0 {
            return Ok(());
        }
        let was_settling = window.phase == SurfacePhase::Settling;
        if was_settling {
            window.phase = SurfacePhase::Ready;
        }
        let scale = window.surface_scale(self.buffer_scale_supported);
        let retry_pending = window
            .core
            .as_ref()
            .is_some_and(|core| matches!(core.next_wake(), Wake::Until(_)));
        let unchanged = !retry_pending
            && (width, height) == window.logical_size
            && window
                .host
                .as_ref()
                .is_some_and(|host| host.scale_factor() as f32 == scale);
        if !unchanged {
            window.logical_size = (width, height);
            let size = present_size(
                layer.wl_surface(),
                window.viewport.as_ref(),
                (width, height),
                scale,
                window.output_info.scale,
                window.fractional_scale.is_some(),
            );
            if let Some(host) = &window.host {
                host.set_size(size);
                host.set_scale(scale);
                host.force_present();
            }
            if let Some(core) = &mut window.core {
                core.set_scale(scale)?;
            }
        }
        if was_settling {
            // a refresh arriving during Settling was deferred; run it now that the
            // placement is ready (it re-enters Settling itself if size changes again)
            self.refresh_output_settings(slot);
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
        if window.core.is_none() && window.parked.is_none() {
            return Ok(());
        }
        let mut override_size = None;
        let mut show_applied = false;
        // in AwaitingOutput (a Default placeholder, including on re-show) the real output is
        // not known yet: defer show_with to place_window, which runs it with the real output
        if window.phase != SurfacePhase::AwaitingOutput
            && let Some(show) = window.pending_show.take()
        {
            // the output is known unless it has not entered yet; only then fall back to
            // the first connected output's info (place_window corrects it on enter)
            let info = if window.output.is_some() {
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
            show_applied = true;
            let shown_size = overrides.size;
            let has_overrides = overrides.size.is_some()
                || overrides.margin.is_some()
                || overrides.anchor.is_some()
                || overrides.layer.is_some()
                || overrides.exclusive_zone.is_some()
                || overrides.keyboard.is_some()
                || overrides.input_region.is_some();
            // show_with overrides persist as runtime requests, applied over the output's
            let runtime = window
                .runtime
                .clone()
                .unwrap_or_else(|| control::SurfaceState::new(&self.settings));
            window.runtime = Some(runtime.with_output_settings(overrides.clone(), info.name.as_deref()));
            window.surface = window
                .surface
                .clone()
                .with_output_settings(overrides, info.name.as_deref());
            if let Some(size) = shown_size {
                override_size = Some(size);
            }
            if has_overrides {
                window.surface.apply(layer, &self.compositor);
                layer.commit();
            }
        }
        let base = resolve_configure_size(new_size, window.surface.requested, window.logical_size);
        let (width, height) = match override_size {
            Some((width, height)) => (
                if width != 0 { width } else { base.0 },
                if height != 0 { height } else { base.1 },
            ),
            None => base,
        };
        if width == 0 || height == 0 {
            return Ok(());
        }
        window.logical_size = (width, height);
        let scale = window.surface_scale(self.buffer_scale_supported);
        let size = present_size(
            layer.wl_surface(),
            window.viewport.as_ref(),
            (width, height),
            scale,
            window.output_info.scale,
            window.fractional_scale.is_some(),
        );
        window.first_configure = false;
        window.configured_once = true;
        if window.phase == SurfacePhase::Settling {
            window.phase = SurfacePhase::Ready;
        }
        let frame_surface = layer.wl_surface().clone();
        let frame_qh = self.qh.clone();
        let request_frame: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            frame_surface.frame(&frame_qh, FrameCallbackData(frame_surface.clone()));
        });
        let host = Arc::new(LayerHost::new(
            self.conn.clone(),
            layer.wl_surface().clone(),
            request_frame,
        ));
        host.set_size(size);
        host.set_scale(scale);
        window.host = Some(host.clone());
        if let Some(core) = window.core.as_mut() {
            core.reattach(host)?;
        } else {
            let Some(Parked {
                app,
                mut context,
                executor,
            }) = window.parked.take()
            else {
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
            let desktop = context.as_mut();
            desktop.clipboard = Some(clipboard);
            desktop.layer = Some(control::LayerControl::default());
            let mut core = Core::new(host, app, context, executor, window.input.clone())?;
            if self.shared_gpu.is_none() {
                self.shared_gpu = core.share_handle();
            }
            window.core = Some(core);
        }
        for event in window.pending_events.drain(..) {
            window.core.as_mut().expect("core").handle_event(event);
        }
        if !show_applied {
            self.refresh_output_settings(slot);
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
        let Some(layer) = window.layer.as_ref() else {
            return Ok(());
        };
        if let Some(host) = &window.host {
            let expected = PhysicalSize::new(
                (width as f32 * scale).round() as u32,
                (height as f32 * scale).round() as u32,
            );
            let retry_pending = window
                .core
                .as_ref()
                .is_some_and(|core| matches!(core.next_wake(), Wake::Until(_)));
            if !retry_pending && host.scale_factor() as f32 == scale && host.physical_size() == expected {
                return Ok(());
            }
        }
        let size = present_size(
            layer.wl_surface(),
            window.viewport.as_ref(),
            (width, height),
            scale,
            window.output_info.scale,
            window.fractional_scale.is_some(),
        );
        if let Some(host) = &window.host {
            host.set_scale(scale);
            host.set_size(size);
            host.force_present();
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
        if window.phase == SurfacePhase::Settling {
            window.phase = SurfacePhase::Ready;
        }
        window.pending_show = None;
        window.first_configure = false;
        window.axis_active = false;
        window.fractional_scale = None;
        window.sync_fractional_scale();
        window.logical_size = (0, 0);
        let _host = window.core.as_mut().map(|core| core.detach());
        window.host = None;
        let layer = window.layer.take();
        let _viewport = window.viewport.take();
        let scale_object = window.fractional_scale_object.take();
        if let Some(layer) = &layer {
            self.surface_slots.remove(&layer.wl_surface().id());
        }
        if let Some(scale_object) = &scale_object {
            self.fractional_slots.remove(&scale_object.id());
        }
        self.clear_input_slots(slot);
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
                window.output_info.name.clone(),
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
        {
            let Some(window) = self.windows[slot].as_mut() else {
                return Ok(());
            };
            window.surface.visible = true;
            window.pending_show = overrides;
            window.first_configure = true;
            window.logical_size = (0, 0);
            window.fractional_scale = None;
            window.sync_fractional_scale();
            window.axis_active = false;
            if default {
                // wait for wl_surface.enter to report the compositor's current default output:
                // re-enter the placeholder gate so no real frame is presented at the fallback
                // scale before the output (and its scale) is known
                window.output = None;
                window.output_info = LayerOutput::fallback();
                window.last_settings_output = None;
                window.surface = control::SurfaceState::placeholder();
                window.phase = SurfacePhase::AwaitingOutput;
            } else {
                window.output_info = info;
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
        }
        if !default {
            self.refresh_output_settings(slot);
        }
        let surface_state = {
            let Some(window) = self.windows[slot].as_ref() else {
                return Ok(());
            };
            window.surface.clone()
        };
        let (layer, viewport, fractional_scale_object) = self.make_layer_surface(&surface_state, target.as_ref());
        let surface_id = layer.wl_surface().id();
        if let Some(scale_object) = &fractional_scale_object {
            self.fractional_slots.insert(scale_object.id(), slot);
        }
        self.surface_slots.insert(surface_id, slot);
        let Some(window) = self.windows[slot].as_mut() else {
            return Ok(());
        };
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
            // requests are recorded in the runtime state and applied live to the effective
            // state, so they win over output overrides until the next output refresh
            // recomputes the effective state. Before the first placement there is no runtime
            // state yet and the app has not built a frame, so there is nothing to drain.
            // while the placeholder gate is active, requests are recorded in the runtime
            // and effective states only (not sent live); place_window recomputes the
            // effective state from runtime once the output is known
            let live = if window.phase == SurfacePhase::AwaitingOutput {
                None
            } else {
                window.layer.as_ref().map(|layer| (layer, &self.compositor))
            };
            let visibility = match window.runtime.as_mut() {
                Some(runtime) => control::drain(control, runtime, &mut window.surface, live, output, scale),
                None => None,
            };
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
                // a stall clock must not survive into a later Ready episode on a new surface
                window.stalled_redraw_since = None;
                if window.phase == SurfacePhase::AwaitingOutput
                    && can_present
                    && let Some(core) = &mut window.core
                    && !core.has_blanked()
                    && matches!(core.next_wake(), Wake::Redraw)
                {
                    core.present_blank()?;
                }
                continue;
            }
            // wants_present decides: it covers pending frames, inputs, timers, and an
            // unpresented frame, and honours the present-retry deadline, which a redraw
            // flag would bypass. force is only consumed when actually presenting
            let forced = window.host.as_ref().is_some_and(|host| host.forced());
            let wants_present = window.core.as_ref().is_some_and(|core| core.wants_present());
            let mut presented_attempt = false;
            if (can_present || forced) && wants_present {
                if let Some(host) = &window.host {
                    host.take_force();
                }
                presented_attempt = true;
                if let Some(core) = window.core.as_mut() {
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
                match core.redraw_unpresented() {
                    Ok(Flow::Quit) => self.exit = true,
                    Err(error) => return Err(error),
                    Ok(Flow::Continue) => {}
                }
            }
            // a visible window whose frame callback is outstanding cannot present, and a
            // DPMS-off output answers none at all: run the application without presenting
            // once the work has waited out the grace, so input and timers are not gated on
            // presentation. the built tree is presented when the callback arrives. skipped
            // after a presenting attempt this tick, whose settle work is not a stall
            if presented_attempt {
                window.stalled_redraw_since = None;
            } else if window.surface.visible && !can_present {
                let pending = window.core.as_mut().is_some_and(|core| core.has_stalled_work());
                if pending && let Some(core) = window.core.as_mut() {
                    let now = Instant::now();
                    let stalled_since = *window.stalled_redraw_since.get_or_insert(now);
                    if stalled_since.elapsed() >= UNPRESENTED_BUILD_GRACE {
                        match core.redraw_unpresented() {
                            Ok(Flow::Quit) => self.exit = true,
                            Err(error) => return Err(error),
                            Ok(Flow::Continue) => {}
                        }
                        // stamp after the build, and clear when it consumed the stalled
                        // work: the frame callback alone wakes dispatch to present it
                        window.stalled_redraw_since = core.has_stalled_work().then_some(Instant::now());
                    }
                } else {
                    window.stalled_redraw_since = None;
                }
            } else {
                window.stalled_redraw_since = None;
            }
        }
        // applies in every phase: AwaitingOutput and Settling surfaces are mapped and
        // hoverable even though their application does not run
        if let Some(slot) = self.pointer_slot {
            let icon = self
                .windows
                .get(slot)
                .and_then(|window| window.as_ref())
                .and_then(|window| window.core.as_ref())
                .map(Core::cursor)
                .unwrap_or_default();
            if self.cursor != Some(icon)
                && let Some(pointer) = &self.pointer
                && pointer.set_cursor(&self.conn, icon).is_ok()
            {
                self.cursor = Some(icon);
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
            // refresh the whole info snapshot when the output is known, so a settings
            // re-run triggered here sees coherent mode/logical values, not just the scale
            let info = window
                .output
                .clone()
                .and_then(|output| self.output_state.info(&output))
                .map(LayerOutput::from_info);
            match info {
                Some(mut info) => {
                    info.fractional_scale = window.fractional_scale;
                    window.output_info = info;
                }
                None => window.output_info.scale = factor,
            }
        }
        if let Err(error) = self.update_scale(slot) {
            self.error = Some(error);
        }
        self.refresh_output_settings(slot);
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
        // the compositor transforms the surface itself; buffers are always rendered
        // upright in surface-local coordinates, so there is nothing to apply here
    }

    fn frame(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        let Some(slot) = self.surface_slots.get(&surface.id()).copied() else {
            return;
        };
        if let Some(host) = self.windows[slot].as_ref().and_then(|window| window.host.as_ref()) {
            host.frame_done();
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
            window.output_info = info;
            window.sync_fractional_scale();
        }
        if !default {
            self.output_slots.insert(output.id(), slot);
        }
        if self.windows[slot]
            .as_ref()
            .is_some_and(|window| window.phase == SurfacePhase::AwaitingOutput)
        {
            self.place_window(slot);
        } else {
            if let Err(error) = self.update_scale(slot) {
                self.error = Some(error);
            }
            self.refresh_output_settings(slot);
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
            window.fractional_scale = None;
            window.output_info = LayerOutput::fallback();
            window.sync_fractional_scale();
            if matches!(self.selector, OutputSelector::Default) {
                // re-enter the placeholder gate: the next output is unknown again, so no
                // real frame may present until place_window runs on enter
                window.phase = SurfacePhase::AwaitingOutput;
                window.last_settings_output = None;
                if let Some(core) = &mut window.core {
                    core.reset_blank();
                }
            }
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
        // a resolution, scale or transform change on an output that already has a window:
        // refresh its output info so LayerControl::output stays current (a size change for
        // the surface itself arrives separately as a configure); Default windows are not in
        // output_slots, so fall back to scanning for the window on this output
        let slot = self.output_slots.get(&output.id()).copied().or_else(|| {
            self.windows.iter().position(|window| {
                window.as_ref().is_some_and(|window| {
                    window
                        .output
                        .as_ref()
                        .is_some_and(|current| current.id() == output.id())
                })
            })
        });
        if let Some(slot) = slot {
            let Some(info) = self.output_state.info(&output).map(LayerOutput::from_info) else {
                return;
            };
            let scale_changed = {
                let Some(window) = self.windows[slot].as_mut() else {
                    return;
                };
                let changed = window.output_info.scale != info.scale;
                window.output_info = info.clone();
                // the fractional scale is per-surface and survives output info refreshes
                window.sync_fractional_scale();
                changed
            };
            if scale_changed && let Err(error) = self.update_scale(slot) {
                self.error = Some(error);
            }
            self.refresh_output_settings(slot);
            return;
        }
        if self.wants_output(&output) {
            self.create_window(Some(output));
        }
    }

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, output: wl_output::WlOutput) {
        let slot = self.output_slots.get(&output.id()).copied();
        if let Some(slot) = slot {
            self.close_window(slot);
        }
    }
}

impl<A: LayerApp> LayerShellHandler for Inner<A> {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        let slot = self.surface_slots.get(&layer.wl_surface().id()).copied();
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
            window.sync_fractional_scale();
        }
        if let Err(error) = state.update_scale(slot) {
            state.error = Some(error);
        }
        state.refresh_output_settings(slot);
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
