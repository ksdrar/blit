//! runs blit in a native window
//!
//! supports wayland on linux and macos
//!
//! implement [`Application`] and pass it to [`run`]
//!
//! use [`Session::pump`] when the application owns its loop
//!
//! pick a renderer with a feature
//!
//! - `cpu` renders on the cpu with `cpu::Backend`
//! - `wgpu` renders with wgpu with `wgpu::Backend`
//!
//! # layer shell
//!
//! with the `layer-shell` feature (linux only) blit can run as a wayland layer surface. This
//! uses the wgpu backend only and needs a compositor supporting `zwlr_layer_shell_v1` (sway,
//! hyprland, labwc, river, KDE; not GNOME/Mutter). `KeyboardInteractivity::None` receives no
//! keyboard events; use `OnDemand` for a launcher or `Exclusive` for an overlay.
//!
//! ```ignore
//! blit_desktop::layer::run_layer::<MyApp, _, _>(blit_desktop::layer::LayerConfig {
//!     make_context: || DesktopContext::new(graphics),
//!     output_settings: |_output| blit_desktop::layer::LayerSettingsOverrides::default(),
//!     namespace: "my-bar".into(),
//!     layer: blit_desktop::layer::Layer::Top,
//!     anchor: blit_desktop::layer::Anchor::TOP | blit_desktop::layer::Anchor::LEFT,
//!     size: (0, 32),
//!     exclusive_zone: 32,
//!     margin: blit_desktop::layer::Margin::default(),
//!     keyboard: blit_desktop::layer::KeyboardInteractivity::None,
//!     output: blit_desktop::layer::OutputSelector::Default,
//! })?;
//! ```
//!
//! `run_layer_multi` creates one layer surface per selected output, with an independent
//! application and context for each. Use `OutputSelector::All` for every connected monitor or
//! `OutputSelector::Names` for a subset; outputs connected while running are added automatically.
//! `make_context` receives the `LayerOutput` and returns the context. `output_settings` receives the
//! same output and returns `LayerSettingsOverrides`; its `Some` fields override the size, margin,
//! anchor, layer, exclusive zone or keyboard setting for that monitor.
//!
//! A layer can let clicks pass through with `InputRegion::Empty`, or restrict input to
//! rectangles with `InputRegion::Rects`, set in the config, per output through
//! `output_settings`, or at runtime through `LayerControl::set_input_region`. The input
//! region only affects pointer and touch input; keyboard focus still follows the surface's
//! keyboard interactivity.
//!
//! A layer window can be hidden and shown at runtime through the `LayerControl` in its context
//! (`context.layer()`). Showing a `Default` window lets the compositor choose its current
//! default output again. `LayerControl::show_with` receives that output's `LayerOutput` and
//! returns `LayerSettingsOverrides` to override its layer settings before the window is drawn
//! again.
//!
//! # custom context
//!
//! wrap [`DesktopContext`] in your own struct, implement [`AsMut<DesktopContext<G>>`](AsMut) and
//! [`blit::Context`], and forward the [`blit`](blit#context) capability traits your widgets use

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("blit-desktop currently supports Linux and macOS only");

#[cfg(all(feature = "layer-shell", not(target_os = "linux")))]
compile_error!("layer-shell requires linux");

pub use blit_executor::{Borrow, Project, TaskCx, TaskId, TaskScope};
pub use winit;
pub use winit::event_loop::EventLoopClosed;
pub use winit::window::WindowAttributes;

pub use self::{
    context::DesktopContext,
    event_loop::{Session, run},
};

mod clipboard;
mod context;
mod core;
#[cfg(feature = "cpu")]
pub mod cpu;
mod event_loop;
mod host;
#[cfg(feature = "layer-shell")]
pub mod layer;
#[cfg(feature = "wgpu")]
pub mod wgpu;

pub use host::SurfaceHost;

use std::{error::Error, fmt, sync::Arc, time::Instant};

use blit::LogicalRect;
use blit_gui::{
    image::{ImageData, ImageHandle},
    style::BorderRadius,
};
use blit_profile::FrameProfiler;
use winit::dpi::PhysicalSize;

pub struct Config<C> {
    /// Initial window settings. Use `WindowAttributes::default()` for platform defaults.
    pub window: WindowAttributes,
    pub context: C,
}

pub type GraphicsError = Box<dyn Error>;

pub trait GraphicsBackend: blit_gui::Context + 'static {
    fn create_image(&mut self, data: ImageData) -> Result<ImageHandle, GraphicsError>;

    fn resume(&mut self, host: Arc<dyn SurfaceHost>) -> Result<(), GraphicsError>;

    fn suspend(&mut self);

    /// releases all surface-specific GPU resources
    fn shutdown(&mut self) {
        self.suspend();
    }

    fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), GraphicsError>;

    fn set_scale(&mut self, scale: f32);

    fn push_clip(&mut self, area: LogicalRect, radius: BorderRadius);

    fn pop_clip(&mut self);

    /// associates the backend with its layer window for diagnostics
    #[cfg(feature = "layer-shell")]
    fn set_layer_identity(&mut self, _slot: usize, _output: Option<String>) {}

    /// injects the session's shared GPU context before the backend resumes
    #[cfg(feature = "layer-shell")]
    fn set_shared(&mut self, _handle: wgpu::SharedHandle) {}

    /// returns the shared GPU context after the backend has resumed
    #[cfg(feature = "layer-shell")]
    fn share_handle(&self) -> Option<wgpu::SharedHandle> {
        None
    }

    /// registers backend specific stages with the frame profiler
    fn register_profiler(&mut self, _profiler: &mut FrameProfiler) {}

    /// clears pending inputs before a new frame
    fn reset_frame(&mut self);

    /// returns whether a frame was presented
    ///
    /// request a redraw before returning false to retry without new input
    fn render(&mut self, profiler: &mut FrameProfiler, started_at: Instant) -> Result<bool, GraphicsError>;
}

/// sends application input to the desktop event loop
pub struct EventLoopProxy<T: 'static> {
    inner: event_loop::Waker<T>,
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
            .map_err(|error| match error {
                event_loop::Event::Input(input) => EventLoopClosed(input),
                event_loop::Event::TasksReady | event_loop::Event::Paste(_) => unreachable!(),
            })
    }
}

pub trait Application: Sized + 'static {
    type Input: Send + 'static;
    type Graphics: GraphicsBackend;
    type Context: blit::Context<Scalar = f32> + AsMut<DesktopContext<Self::Graphics>>;

    fn new(input: EventLoopProxy<Self::Input>, scope: TaskScope<Self>, context: &mut Self::Context) -> Self;

    /// receives a value sent through the [`EventLoopProxy`]
    fn input(&mut self, input: Self::Input);

    /// builds the ui for a frame
    fn build(&mut self, ui: blit::Ui<'_, Self::Context>);
}

#[derive(Debug)]
#[non_exhaustive]
pub enum RunError {
    EventLoop(winit::error::EventLoopError),
    Window(winit::error::OsError),
    Graphics(GraphicsError),
    /// a wayland connection or protocol error
    Wayland(String),
    /// the compositor does not support `zwlr_layer_shell_v1`
    LayerShellUnavailable,
    /// a named output is not connected; only reported for `OutputSelector::Name`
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
            Self::OutputNotFound { requested, connected } => write!(
                formatter,
                "no output named {requested:?} is connected (connected: {})",
                connected.join(", ")
            ),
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
