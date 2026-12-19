//! runs blit in a native window
//!
//! supports wayland on linux, macos, and windows
//!
//! implement [`Application`] and pass it to [`run`]
//!
//! use [`Session::pump`] when the application owns its loop
//!
//! pick a renderer with a feature
//!
//! - `cpu` renders on the cpu with [`cpu::Backend`]
//! - `wgpu` renders with wgpu with [`wgpu::Backend`]
//!
//! # layer shell
//!
//! with the `layer-shell` feature blit can run as a wayland layer surface, see [`layer`].
//!
//! # custom context
//!
//! wrap [`DesktopContext`] in your own struct, implement [`AsMut<DesktopContext<G>>`](AsMut) and
//! [`blit::Context`], and forward the [`blit`](blit#context) capability traits your widgets use

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
compile_error!("blit-desktop currently supports Linux, macOS, and Windows only");

#[cfg(all(feature = "layer-shell", not(target_os = "linux")))]
compile_error!("layer-shell requires linux");

pub use blit_executor::{Borrow, Project, TaskCx, TaskId, TaskScope};
pub use winit;

pub use self::{
    context::DesktopContext,
    event_loop::{Session, run},
    host::SurfaceHost,
};

mod clipboard;
mod context;
mod core;
#[cfg(feature = "cpu")]
pub mod cpu;
mod event_loop;
mod host;
#[cfg(all(feature = "layer-shell", target_os = "linux"))]
pub mod layer;
#[cfg(feature = "wgpu")]
pub mod wgpu;

use std::{error::Error, fmt, sync::Arc, time::Instant};

use blit::LogicalRect;
use blit_gui::{
    image::{ImageData, ImageHandle},
    style::BorderRadius,
};
use blit_profile::FrameProfiler;
use winit::{dpi::PhysicalSize, event_loop::EventLoopClosed};

pub type GraphicsError = Box<dyn Error>;

pub trait GraphicsBackend: blit_gui::Context + 'static {
    /// attaches the backend to a surface host; backends constructed for a window are already
    /// attached and treat this as a no-op. Attaching a different host requires suspend() first.
    fn resume(&mut self, _host: Arc<dyn SurfaceHost>) -> Result<(), GraphicsError> {
        Ok(())
    }

    /// releases the surface while keeping the device and renderer for a later resume
    fn suspend(&mut self) {}

    /// drops retained transient GPU resources without suspending the surface
    fn release_retained(&mut self) {}

    /// releases the surface and renderer; the device is released when the backend is dropped
    fn shutdown(&mut self) {
        self.suspend();
    }

    fn create_image(&mut self, data: ImageData) -> ImageHandle;

    fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), GraphicsError>;

    fn set_scale(&mut self, scale: f32);

    fn push_clip(&mut self, area: LogicalRect, radius: BorderRadius);

    fn pop_clip(&mut self);

    /// registers backend specific stages with the frame profiler
    fn register_profiler(&mut self, _profiler: &mut FrameProfiler) {}

    /// clears pending inputs before a new frame
    fn reset_frame(&mut self);

    /// advances retained-resource idle bookkeeping when no frame is presented
    fn advance_idle(&mut self) {}

    /// returns whether a frame was presented
    ///
    /// request a redraw before returning false to retry without new input
    fn render(&mut self, profiler: &mut FrameProfiler, started_at: Instant) -> Result<bool, GraphicsError>;
}

/// sends application input to the desktop event loop
pub struct EventLoopProxy<T: 'static> {
    pub(crate) inner: event_loop::Waker<T>,
}

impl<T> Clone for EventLoopProxy<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> EventLoopProxy<T> {
    pub fn send_event(&self, input: T) -> Result<(), EventLoopClosed<T>> {
        self.inner
            .send(event_loop::Event::Input(input))
            .map_err(|event| match event {
                event_loop::Event::Input(input) => EventLoopClosed(input),
                event_loop::Event::TasksReady | event_loop::Event::Paste(_) => unreachable!(),
            })
    }
}

pub trait Application: Sized + 'static {
    type Input: Send + 'static;
    type Graphics: GraphicsBackend;
    type Context: blit::Context<Scalar = f32> + AsMut<DesktopContext<Self::Graphics>>;

    /// receives a value sent through the [`EventLoopProxy`]
    fn input(&mut self, input: Self::Input);

    /// builds the ui for a frame
    ///
    /// build may also run without its frame being presented, when presentation is
    /// throttled (for example while the output is DPMS-off) or the window is hidden or
    /// occluded: queued inputs and one-shot timer edges are consumed by that build and a
    /// later presenting build receives Input::None, so build must not rely on presenting
    /// every build or on per-presented-frame edges, and side effects in build (paste or
    /// frame requests, task spawns) must tolerate repeating while presentation is stalled
    fn build(&mut self, ui: blit::Ui<'_, Self::Context>);
}

#[derive(Debug)]
pub enum RunError {
    EventLoop(winit::error::EventLoopError),
    Window(winit::error::OsError),
    Graphics(GraphicsError),
    /// a wayland connection or protocol error
    Wayland(String),
    /// the compositor does not support zwlr_layer_shell_v1
    LayerShellUnavailable,
    /// a named output is not connected; only reported for OutputSelector::Name
    OutputNotFound {
        requested: String,
        connected: Vec<String>,
    },
}

impl fmt::Display for RunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EventLoop(error) => error.fmt(formatter),
            Self::Window(error) => error.fmt(formatter),
            Self::Graphics(error) => error.fmt(formatter),
            Self::Wayland(message) => write!(formatter, "wayland error: {message}"),
            Self::LayerShellUnavailable => write!(formatter, "compositor does not support zwlr_layer_shell_v1"),
            Self::OutputNotFound { requested, connected } if connected.is_empty() => {
                write!(
                    formatter,
                    "no output named {requested:?} is connected (no outputs connected)"
                )
            }
            Self::OutputNotFound { requested, connected } => {
                write!(
                    formatter,
                    "no output named {requested:?} is connected (connected: {})",
                    connected.join(", ")
                )
            }
        }
    }
}

impl Error for RunError {}

impl From<winit::error::EventLoopError> for RunError {
    fn from(error: winit::error::EventLoopError) -> Self {
        Self::EventLoop(error)
    }
}

impl From<winit::error::OsError> for RunError {
    fn from(error: winit::error::OsError) -> Self {
        Self::Window(error)
    }
}

impl From<GraphicsError> for RunError {
    fn from(error: GraphicsError) -> Self {
        Self::Graphics(error)
    }
}
