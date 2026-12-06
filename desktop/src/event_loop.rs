use std::{sync::Arc, time::Duration};

use blit::{
    LogicalPoint,
    input::{Input, Key, KeyInput, Modifiers, MouseButton, ScrollPhase},
};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalPosition,
    event::{ElementState, Ime, MouseButton as WinitMouseButton, MouseScrollDelta, TouchPhase, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy as WinitEventLoopProxy},
    keyboard::{Key as WindowKey, NamedKey},
    platform::pump_events::{EventLoopExtPumpEvents, PumpStatus},
    window::{WindowAttributes, WindowId},
};

use crate::{
    Application, Config, EventLoopProxy, GraphicsBackend, RunError,
    clipboard::Clipboard,
    core::{Core, Flow, Stages, Wake},
};

pub enum Event<T> {
    Input(T),
    TasksReady,
    Paste(String),
}

/// abstracts the event loop's wake channel so both drivers can feed the same core
pub(crate) enum Waker<T: 'static> {
    Winit(WinitEventLoopProxy<Event<T>>),
    #[cfg(feature = "layer-shell")]
    Layer {
        sender: smithay_client_toolkit::reexports::calloop::channel::Sender<(usize, u64, Event<T>)>,
        window: usize,
        generation: u64,
    },
}

impl<T> Clone for Waker<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Winit(proxy) => Self::Winit(proxy.clone()),
            #[cfg(feature = "layer-shell")]
            Self::Layer {
                sender,
                window,
                generation,
            } => Self::Layer {
                sender: sender.clone(),
                window: *window,
                generation: *generation,
            },
        }
    }
}

impl<T> Waker<T> {
    pub fn send(&self, event: Event<T>) -> Result<(), Event<T>> {
        match self {
            Self::Winit(proxy) => proxy.send_event(event).map_err(|error| error.0),
            #[cfg(feature = "layer-shell")]
            Self::Layer {
                sender,
                window,
                generation,
            } => sender.send((*window, *generation, event)).map_err(|error| error.0.2),
        }
    }
}

pub fn run<A>(config: Config<A::Context>) -> Result<(), RunError>
where
    A: Application,
{
    let Session {
        event_loop, mut runner, ..
    } = Session::<A>::new(config)?;
    event_loop.run_app(&mut runner)?;
    runner.error.map_or(Ok(()), Err)
}

/// owns the desktop event loop and application
pub struct Session<A: Application> {
    event_loop: EventLoop<Event<A::Input>>,
    runner: Runner<A>,
    active: bool,
}

impl<A: Application> Session<A> {
    pub fn new(config: Config<A::Context>) -> Result<Self, RunError> {
        let Config { window, mut context } = config;
        let desktop = context.as_mut();
        let stages = Stages {
            build: desktop.profiler.register("build"),
            layout: desktop.profiler.register("layout"),
            paint: desktop.profiler.register("paint"),
        };
        desktop.graphics.register_profiler(&mut desktop.profiler);
        let event_loop = EventLoop::<Event<A::Input>>::with_user_event().build()?;
        let waker = Waker::Winit(event_loop.create_proxy());
        let runner = Runner {
            state: Some(State::Pending(Box::new(Pending {
                window,
                context,
                stages,
                input: EventLoopProxy { inner: waker },
            }))),
            window_id: None,
            cursor: None,
            error: None,
        };
        Ok(Self {
            event_loop,
            runner,
            active: true,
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
    state: Option<State<A>>,
    window_id: Option<WindowId>,
    cursor: Option<PhysicalPosition<f64>>,
    error: Option<RunError>,
}

enum State<A: Application> {
    Pending(Box<Pending<A>>),
    Active(Core<A>),
}

struct Pending<A: Application> {
    window: WindowAttributes,
    context: A::Context,
    stages: Stages,
    input: EventLoopProxy<A::Input>,
}

impl<A: Application> Runner<A> {
    fn fail(&mut self, event_loop: &ActiveEventLoop, error: impl Into<RunError>) {
        self.error = Some(error.into());
        event_loop.exit();
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        let result = match &mut self.state {
            Some(State::Active(core)) => core.redraw(),
            _ => return,
        };
        match result {
            Ok(Flow::Continue) => {}
            Ok(Flow::Quit) => event_loop.exit(),
            Err(error) => self.fail(event_loop, error),
        }
    }
}

impl<A: Application> ApplicationHandler<Event<A::Input>> for Runner<A> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let Pending {
            window,
            context,
            stages,
            input,
        } = match self.state.take() {
            Some(State::Pending(pending)) => *pending,
            Some(State::Active(mut core)) => {
                if let Err(error) = core.resume() {
                    self.fail(event_loop, error);
                    return;
                }
                self.state = Some(State::Active(core));
                return;
            }
            None => return,
        };
        let window = match event_loop.create_window(window) {
            Ok(window) => Arc::new(window),
            Err(error) => return self.fail(event_loop, error),
        };
        self.window_id = Some(window.id());
        let clipboard = Clipboard::new(window.clone());
        let core = match Core::new(window, context, stages, input, false, clipboard) {
            Ok(core) => core,
            Err(error) => return self.fail(event_loop, error),
        };
        self.state = Some(State::Active(core));
    }

    fn suspended(&mut self, _: &ActiveEventLoop) {
        if let Some(State::Active(core)) = &mut self.state {
            core.suspend();
        }
    }

    fn user_event(&mut self, _: &ActiveEventLoop, event: Event<A::Input>) {
        let Some(State::Active(core)) = &mut self.state else {
            return;
        };
        core.handle_event(event);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        if self.window_id != Some(window_id) {
            return;
        }
        let Some(State::Active(core)) = &mut self.state else {
            return;
        };
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Err(error) = core.resize(size) {
                    self.fail(event_loop, error);
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                if let Err(error) = core.set_scale(scale_factor as f32) {
                    self.fail(event_loop, error);
                }
            }
            WindowEvent::Occluded(occluded) => {
                if let Err(error) = core.set_occluded(occluded) {
                    self.fail(event_loop, error);
                }
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            WindowEvent::ModifiersChanged(state) => {
                let state = state.state();
                core.set_modifiers(Modifiers::new(
                    state.shift_key(),
                    state.control_key(),
                    state.alt_key(),
                    state.super_key(),
                ));
            }
            WindowEvent::CursorMoved { position, .. } => {
                core.request_redraw();
                self.cursor = Some(position);
                let position = logical_position(position, core.scale());
                core.push_input(Input::MouseMove {
                    position,
                    modifiers: core.modifiers(),
                });
            }
            WindowEvent::CursorLeft { .. } => {
                core.request_redraw();
                core.push_input(Input::MouseLeave);
            }
            WindowEvent::Focused(false) => {
                core.request_redraw();
                core.cancel_inputs();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                if let Some(position) = self.cursor {
                    let position = logical_position(position, core.scale());
                    let button = match button {
                        WinitMouseButton::Left => MouseButton::Primary,
                        WinitMouseButton::Right => MouseButton::Secondary,
                        WinitMouseButton::Middle => MouseButton::Middle,
                        WinitMouseButton::Back => MouseButton::Back,
                        WinitMouseButton::Forward => MouseButton::Forward,
                        WinitMouseButton::Other(button) => MouseButton::Other(button),
                    };
                    core.request_redraw();
                    core.push_input(if state == ElementState::Pressed {
                        Input::MouseDown {
                            position,
                            button,
                            modifiers: core.modifiers(),
                        }
                    } else {
                        Input::MouseUp {
                            position,
                            button,
                            modifiers: core.modifiers(),
                            leave: false,
                        }
                    });
                }
            }
            WindowEvent::MouseWheel { delta, phase, .. } => {
                let scale = core.scale();
                let position = self.cursor.map_or_else(
                    || {
                        let size = core.host_size();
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
                core.request_redraw();
                core.push_input(Input::Scroll {
                    position,
                    delta,
                    modifiers: core.modifiers(),
                    continuous,
                    phase,
                });
            }
            WindowEvent::KeyboardInput { event, .. } => {
                core.request_redraw();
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
                let modifiers = core.modifiers();
                if let Some(key) = key {
                    core.handle_scale_shortcut(&key, modifiers, event.state == ElementState::Pressed);
                    core.push_input(Input::Key(KeyInput {
                        key,
                        modifiers,
                        pressed: event.state == ElementState::Pressed,
                        repeat: event.repeat,
                    }));
                }
                if event.state == ElementState::Pressed
                    && !modifiers.control()
                    && (cfg!(target_os = "macos") || !modifiers.alt())
                    && !modifiers.super_key()
                    && let Some(text) = event.text
                    && !text.chars().any(char::is_control)
                {
                    core.push_text(&text);
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                core.request_redraw();
                core.push_text(&text);
            }
            WindowEvent::Touch(touch) => {
                let position = logical_position(touch.location, core.scale());
                core.request_redraw();
                core.push_input(Input::Touch {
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
        let Some(State::Active(core)) = &mut self.state else {
            return;
        };
        match core.next_wake() {
            Wake::Idle => event_loop.set_control_flow(ControlFlow::Wait),
            Wake::Redraw => {
                core.request_redraw();
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Wake::Until(deadline) => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
        }
    }
}

fn logical_position(position: PhysicalPosition<f64>, scale_factor: f32) -> LogicalPoint {
    LogicalPoint {
        x: (position.x / scale_factor as f64) as f32,
        y: (position.y / scale_factor as f64) as f32,
    }
}
