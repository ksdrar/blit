use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use blit::{
    LogicalPoint,
    input::{Input, Key, KeyInput, Modifiers, MouseButton, ScrollPhase},
};
use blit_executor::LocalExecutor;
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalPosition,
    event::{ElementState, Ime, MouseButton as WinitMouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{Key as WindowKey, NamedKey},
    platform::pump_events::{EventLoopExtPumpEvents, PumpStatus},
    window::{Window, WindowAttributes, WindowId},
};

use crate::{
    Application, EventLoopProxy, GraphicsError, RunError, TaskScope,
    core::{Core, Flow, UNPRESENTED_BUILD_GRACE, Wake},
};

pub enum Event<T> {
    Input(T),
    TasksReady,
    Paste(String),
}

/// abstracts the event loop's wake channel so both drivers can feed the same core
pub(crate) enum Waker<T: 'static> {
    Winit(winit::event_loop::EventLoopProxy<Event<T>>),
    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    Layer {
        sender: smithay_client_toolkit::reexports::calloop::channel::Sender<(usize, u64, Event<T>)>,
        // slot/generation shared with the window's executor so a recycled app, its proxy and
        // its executor all stay tagged with the current window instance after a reconnect
        identity: Arc<std::sync::Mutex<(usize, u64)>>,
    },
}

impl<T> Clone for Waker<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Winit(proxy) => Self::Winit(proxy.clone()),
            #[cfg(all(feature = "layer-shell", target_os = "linux"))]
            Self::Layer { sender, identity } => Self::Layer {
                sender: sender.clone(),
                identity: identity.clone(),
            },
        }
    }
}

impl<T> Waker<T> {
    pub fn send(&self, event: Event<T>) -> Result<(), Event<T>> {
        match self {
            Self::Winit(proxy) => proxy.send_event(event).map_err(|error| error.0),
            #[cfg(all(feature = "layer-shell", target_os = "linux"))]
            Self::Layer { sender, identity } => {
                let (window, generation) = *identity.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                sender.send((window, generation, event)).map_err(|error| error.0.2)
            }
        }
    }
}

/// runs the desktop event loop, see [`Session::new`] for initialization
pub fn run<A: Application>(
    window: WindowAttributes,
    init: impl FnOnce(
        EventLoopProxy<A::Input>,
        TaskScope<A::Context, A>,
        Arc<Window>,
    ) -> Result<(A, A::Context), GraphicsError>,
) -> Result<(), RunError> {
    let Session {
        event_loop,
        mut runner,
        active,
    } = Session::new(window, init)?;
    if active {
        event_loop.run_app(&mut runner)?;
    }
    runner.error.map_or(Ok(()), Err)
}

/// owns the desktop event loop and application
pub struct Session<A: Application> {
    // drop runner before event_loop so the window and graphics surface tear down first
    runner: Runner<A>,
    event_loop: EventLoop<Event<A::Input>>,
    active: bool,
}

impl<A: Application> Session<A> {
    /// creates a session, opens the window, and runs `init` to construct the app and its context
    pub fn new(
        window: WindowAttributes,
        init: impl FnOnce(
            EventLoopProxy<A::Input>,
            TaskScope<A::Context, A>,
            Arc<Window>,
        ) -> Result<(A, A::Context), GraphicsError>,
    ) -> Result<Self, RunError> {
        struct Bootstrap<A: Application, F> {
            pending: Option<(WindowAttributes, EventLoopProxy<A::Input>, F)>,
            runner: Option<Runner<A>>,
            error: Option<RunError>,
        }

        impl<A, F> ApplicationHandler<Event<A::Input>> for Bootstrap<A, F>
        where
            A: Application,
            F: FnOnce(
                EventLoopProxy<A::Input>,
                TaskScope<A::Context, A>,
                Arc<Window>,
            ) -> Result<(A, A::Context), GraphicsError>,
        {
            fn resumed(&mut self, event_loop: &ActiveEventLoop) {
                let Some((window, input, init)) = self.pending.take() else {
                    return;
                };
                let setup = || -> Result<Runner<A>, RunError> {
                    let window = Arc::new(event_loop.create_window(window)?);
                    let wake = input.inner.clone();
                    let executor = LocalExecutor::new(move || {
                        let _ = wake.send(Event::TasksReady);
                    });
                    let core_input = input.clone();
                    let (app, context) = init(input, executor.root(), window.clone())?;
                    Ok(Runner {
                        core: Core::new(window.clone(), app, context, executor, core_input)?,
                        window,
                        cursor: None,
                        last_cursor: None,
                        error: None,
                        stalled_redraw_since: None,
                    })
                };
                match setup() {
                    Ok(runner) => self.runner = Some(runner),
                    Err(error) => {
                        self.error = Some(error);
                        event_loop.exit();
                    }
                }
            }

            fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Event<A::Input>) {
                if let Some(runner) = &mut self.runner {
                    runner.user_event(event_loop, event);
                }
            }

            fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
                if let Some(runner) = &mut self.runner {
                    runner.window_event(event_loop, window_id, event);
                }
            }

            fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
                if let Some(runner) = &mut self.runner {
                    runner.about_to_wait(event_loop);
                }
            }
        }

        let mut event_loop = EventLoop::<Event<A::Input>>::with_user_event().build()?;
        let input = EventLoopProxy {
            inner: Waker::Winit(event_loop.create_proxy()),
        };
        let mut bootstrap = Bootstrap {
            pending: Some((window, input, init)),
            runner: None,
            error: None,
        };
        let status = event_loop.pump_app_events(Some(Duration::ZERO), &mut bootstrap);
        if let Some(error) = bootstrap.error.take() {
            return Err(error);
        }
        let mut runner = bootstrap.runner.expect("event loop did not resume");
        if let Some(error) = runner.error.take() {
            return Err(error);
        }
        Ok(Self {
            runner,
            event_loop,
            active: matches!(status, PumpStatus::Continue),
        })
    }

    /// waits for and handles one event loop iteration
    /// returns false when the application exits
    pub fn pump(&mut self, timeout: Option<Duration>) -> Result<bool, RunError> {
        if !self.active {
            return Ok(false);
        }
        let status = self.event_loop.pump_app_events(timeout, &mut self.runner);
        if let Some(error) = self.runner.error.take() {
            self.active = false;
            return Err(error);
        }
        self.active = matches!(status, PumpStatus::Continue);
        Ok(self.active)
    }
}

struct Runner<A: Application> {
    core: Core<A>,
    window: Arc<Window>,
    cursor: Option<PhysicalPosition<f64>>,
    // last icon passed to the window, so unchanged requests cost nothing
    last_cursor: Option<blit::input::CursorIcon>,
    error: Option<RunError>,
    // when work was first seen waiting on a presenting redraw that did not arrive;
    // reset whenever an unpresented build runs
    stalled_redraw_since: Option<Instant>,
}

impl<A: Application> Runner<A> {
    fn fail(&mut self, event_loop: &ActiveEventLoop, error: impl Into<RunError>) {
        self.error = Some(error.into());
        event_loop.exit();
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        // a presenting redraw supersedes any stall clock: work it leaves behind (settle
        // frames, re-requested frames) starts the grace from here, not from before it
        self.stalled_redraw_since = None;
        match self.core.redraw() {
            Ok(Flow::Quit) => event_loop.exit(),
            Ok(Flow::Continue) => {}
            Err(error) => self.fail(event_loop, error),
        }
        self.apply_cursor();
    }

    fn redraw_unpresented(&mut self, event_loop: &ActiveEventLoop) {
        match self.core.redraw_unpresented() {
            Ok(Flow::Quit) => event_loop.exit(),
            Ok(Flow::Continue) => {}
            Err(error) => self.fail(event_loop, error),
        }
        self.apply_cursor();
    }

    fn apply_cursor(&mut self) {
        let icon = self.core.cursor();
        if self.last_cursor != Some(icon) {
            self.window.set_cursor(icon);
            self.last_cursor = Some(icon);
        }
    }
}

impl<A: Application> ApplicationHandler<Event<A::Input>> for Runner<A> {
    fn resumed(&mut self, _: &ActiveEventLoop) {}

    fn user_event(&mut self, _: &ActiveEventLoop, event: Event<A::Input>) {
        self.core.handle_event(event);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        if self.window.id() != window_id {
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                self.core.request_quit();
                self.redraw(event_loop);
            }
            WindowEvent::Resized(size) => {
                if let Err(error) = self.core.resize(size) {
                    self.fail(event_loop, error);
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Err(error) = self.core.set_scale(scale_factor as f32) {
                    self.fail(event_loop, error);
                }
            }
            WindowEvent::Occluded(occluded) => {
                if let Err(error) = self.core.set_occluded(occluded) {
                    self.fail(event_loop, error);
                }
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            WindowEvent::ModifiersChanged(state) => {
                let state = state.state();
                let mut modifiers = Modifiers::NONE;
                if state.shift_key() {
                    modifiers |= Modifiers::SHIFT;
                }
                if state.control_key() {
                    modifiers |= Modifiers::CONTROL;
                }
                if state.alt_key() {
                    modifiers |= Modifiers::ALT;
                }
                if state.super_key() {
                    modifiers |= Modifiers::SUPER;
                }
                self.core.set_modifiers(modifiers);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.window.request_redraw();
                self.cursor = Some(position);
                let position = logical_position(position, self.core.scale());
                self.core.push_input(Input::MouseMove {
                    position,
                    modifiers: self.core.modifiers(),
                });
            }
            WindowEvent::CursorLeft { .. } => {
                self.window.request_redraw();
                self.core.push_input(Input::MouseLeave);
            }
            WindowEvent::CursorEntered { .. } => {
                // force a fresh set_cursor call so the window re-asserts it on enter
                self.last_cursor = None;
                self.apply_cursor();
            }
            WindowEvent::Focused(true) => {
                self.core.redraw_requested();
            }
            WindowEvent::Focused(false) => {
                self.window.request_redraw();
                self.core.cancel_inputs();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(position) = self.cursor {
                    let position = logical_position(position, self.core.scale());
                    let button = match button {
                        WinitMouseButton::Left => MouseButton::Primary,
                        WinitMouseButton::Right => MouseButton::Secondary,
                        WinitMouseButton::Middle => MouseButton::Middle,
                        WinitMouseButton::Back => MouseButton::Back,
                        WinitMouseButton::Forward => MouseButton::Forward,
                        WinitMouseButton::Other(button) => MouseButton::Other(button),
                    };
                    self.window.request_redraw();
                    self.core.push_input(if state == ElementState::Pressed {
                        Input::MouseDown {
                            position,
                            button,
                            modifiers: self.core.modifiers(),
                        }
                    } else {
                        Input::MouseUp {
                            position,
                            button,
                            modifiers: self.core.modifiers(),
                            leave: false,
                        }
                    });
                }
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                let scale = self.core.scale();
                let position = self.cursor.map_or_else(
                    || {
                        let size = self.window.inner_size();
                        LogicalPoint {
                            x: size.width as f32 / scale / 2.0,
                            y: size.height as f32 / scale / 2.0,
                        }
                    },
                    |position| logical_position(position, scale),
                );
                let (delta, continuous) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (LogicalPoint::new(-x * 40.0, -y * 40.0), false),
                    MouseScrollDelta::PixelDelta(delta) => (
                        LogicalPoint::new((-delta.x / scale as f64) as f32, (-delta.y / scale as f64) as f32),
                        true,
                    ),
                };
                let phase = match phase {
                    TouchPhase::Started => ScrollPhase::Started,
                    TouchPhase::Moved => ScrollPhase::Moved,
                    TouchPhase::Ended => ScrollPhase::Ended,
                    TouchPhase::Cancelled => ScrollPhase::Cancelled,
                };
                self.window.request_redraw();
                self.core.push_input(Input::Scroll {
                    position,
                    delta,
                    modifiers: self.core.modifiers(),
                    continuous,
                    phase,
                });
            }
            WindowEvent::KeyboardInput { event, .. } => {
                self.window.request_redraw();
                let key = match event.logical_key {
                    WindowKey::Character(character) => character.chars().next().map(Key::Character),
                    WindowKey::Named(NamedKey::Space) => Some(Key::Character(' ')),
                    WindowKey::Named(NamedKey::Backspace) => Some(Key::Backspace),
                    WindowKey::Named(NamedKey::Delete) => Some(Key::Delete),
                    WindowKey::Named(NamedKey::ArrowLeft) => Some(Key::ArrowLeft),
                    WindowKey::Named(NamedKey::ArrowRight) => Some(Key::ArrowRight),
                    WindowKey::Named(NamedKey::ArrowUp) => Some(Key::ArrowUp),
                    WindowKey::Named(NamedKey::ArrowDown) => Some(Key::ArrowDown),
                    WindowKey::Named(NamedKey::Enter) => Some(Key::Enter),
                    WindowKey::Named(NamedKey::Tab) => Some(Key::Tab),
                    WindowKey::Named(NamedKey::Escape) => Some(Key::Escape),
                    WindowKey::Named(NamedKey::Home) => Some(Key::Home),
                    WindowKey::Named(NamedKey::End) => Some(Key::End),
                    WindowKey::Named(NamedKey::PageUp) => Some(Key::PageUp),
                    WindowKey::Named(NamedKey::PageDown) => Some(Key::PageDown),
                    WindowKey::Named(NamedKey::Insert) => Some(Key::Insert),
                    WindowKey::Named(key) => match key {
                        NamedKey::F1 => Some(Key::Function(1)),
                        NamedKey::F2 => Some(Key::Function(2)),
                        NamedKey::F3 => Some(Key::Function(3)),
                        NamedKey::F4 => Some(Key::Function(4)),
                        NamedKey::F5 => Some(Key::Function(5)),
                        NamedKey::F6 => Some(Key::Function(6)),
                        NamedKey::F7 => Some(Key::Function(7)),
                        NamedKey::F8 => Some(Key::Function(8)),
                        NamedKey::F9 => Some(Key::Function(9)),
                        NamedKey::F10 => Some(Key::Function(10)),
                        NamedKey::F11 => Some(Key::Function(11)),
                        NamedKey::F12 => Some(Key::Function(12)),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(key) = key {
                    self.core
                        .handle_scale_shortcut(&key, self.core.modifiers(), event.state == ElementState::Pressed);
                    self.core.push_input(Input::Key(KeyInput {
                        key,
                        modifiers: self.core.modifiers(),
                        pressed: event.state == ElementState::Pressed,
                        repeat: event.repeat,
                    }));
                }
                let non_text = if cfg!(target_os = "macos") {
                    Modifiers::CONTROL | Modifiers::SUPER
                } else {
                    Modifiers::CONTROL | Modifiers::ALT | Modifiers::SUPER
                };
                if event.state == ElementState::Pressed
                    && !self.core.modifiers().intersects(non_text)
                    && let Some(text) = event.text
                    && !text.chars().any(char::is_control)
                {
                    self.core.push_text(&text);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                self.window.request_redraw();
                self.core.push_text(&text);
            }
            WindowEvent::Touch(touch) => {
                let position = logical_position(touch.location, self.core.scale());
                self.window.request_redraw();
                self.core.push_input(Input::Touch {
                    id: touch.id,
                    position,
                    phase: match touch.phase {
                        TouchPhase::Started => blit::input::TouchPhase::Down,
                        TouchPhase::Moved => blit::input::TouchPhase::Move,
                        TouchPhase::Ended => blit::input::TouchPhase::Up,
                        TouchPhase::Cancelled => blit::input::TouchPhase::Cancel,
                    },
                });
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // RedrawRequested is dispatched before this callback, so stalled work still queued
        // here was not presented: on Wayland winit withholds it while a frame callback is
        // outstanding, and a DPMS-off output answers no frame callbacks at all. Give the
        // presenting redraw a grace period, then run the application without presenting so
        // queued input and due timers are not gated on presentation; the paint is discarded
        // and the built tree is presented by a later RedrawRequested
        if self.core.has_stalled_work() {
            let now = Instant::now();
            let stalled_since = match self.stalled_redraw_since {
                Some(since) => since,
                None => {
                    self.window.request_redraw();
                    self.stalled_redraw_since = Some(now);
                    now
                }
            };
            if stalled_since.elapsed() >= UNPRESENTED_BUILD_GRACE {
                self.redraw_unpresented(event_loop);
                // stamp after the build so a slow build cannot leave the deadline in the
                // past, and clear when the build consumed the stalled work: the pending
                // frame callback alone will wake the loop to present the built tree
                self.stalled_redraw_since = self.core.has_stalled_work().then_some(Instant::now());
            }
        } else {
            self.stalled_redraw_since = None;
        }
        // wake for the grace expiry while stalled so the check above runs again even when
        // next_wake reports only a timer or retry deadline (or nothing, while deferred)
        let stall_deadline = self.stalled_redraw_since.map(|since| since + UNPRESENTED_BUILD_GRACE);
        let wake = match self.core.next_wake() {
            Wake::Redraw => {
                self.window.request_redraw();
                stall_deadline
            }
            Wake::Until(deadline) => Some(match stall_deadline {
                Some(stall) => stall.min(deadline),
                None => deadline,
            }),
            Wake::Idle => stall_deadline,
        };
        match wake {
            Some(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

fn logical_position(position: PhysicalPosition<f64>, scale_factor: f32) -> LogicalPoint {
    LogicalPoint {
        x: (position.x / scale_factor as f64) as f32,
        y: (position.y / scale_factor as f64) as f32,
    }
}
