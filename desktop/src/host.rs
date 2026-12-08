use winit::{
    dpi::PhysicalSize,
    raw_window_handle::{HasDisplayHandle, HasWindowHandle},
    window::Window,
};

/// the platform surface a graphics backend renders into
///
/// both winit windows and layer surfaces implement this, so the frame driver can be shared
pub trait SurfaceHost: HasWindowHandle + HasDisplayHandle + Send + Sync + 'static {
    fn physical_size(&self) -> PhysicalSize<u32>;

    fn scale_factor(&self) -> f64;

    fn request_redraw(&self);

    fn pre_present_notify(&self) {}

    /// returns whether the host has a title to set
    fn set_title(&self, _title: &str) -> bool {
        false
    }
}

impl SurfaceHost for Window {
    fn physical_size(&self) -> PhysicalSize<u32> {
        self.inner_size()
    }

    fn scale_factor(&self) -> f64 {
        self.scale_factor()
    }

    fn request_redraw(&self) {
        self.request_redraw()
    }

    fn pre_present_notify(&self) {
        self.pre_present_notify()
    }

    fn set_title(&self, title: &str) -> bool {
        self.set_title(title);
        true
    }
}

/// placeholder host used while a layer window is hidden and has no surface
///
/// keeps the last size and scale so the application can still build and lay out offscreen
#[cfg(feature = "layer-shell")]
pub(crate) struct DetachedHost {
    size: PhysicalSize<u32>,
    scale: f64,
}

#[cfg(feature = "layer-shell")]
impl DetachedHost {
    pub(crate) fn new(size: PhysicalSize<u32>, scale: f64) -> Self {
        Self { size, scale }
    }
}

#[cfg(feature = "layer-shell")]
impl HasWindowHandle for DetachedHost {
    fn window_handle(
        &self,
    ) -> Result<winit::raw_window_handle::WindowHandle<'_>, winit::raw_window_handle::HandleError> {
        Err(winit::raw_window_handle::HandleError::Unavailable)
    }
}

#[cfg(feature = "layer-shell")]
impl HasDisplayHandle for DetachedHost {
    fn display_handle(
        &self,
    ) -> Result<winit::raw_window_handle::DisplayHandle<'_>, winit::raw_window_handle::HandleError> {
        Err(winit::raw_window_handle::HandleError::Unavailable)
    }
}

#[cfg(feature = "layer-shell")]
impl SurfaceHost for DetachedHost {
    fn physical_size(&self) -> PhysicalSize<u32> {
        self.size
    }

    fn scale_factor(&self) -> f64 {
        self.scale
    }

    fn request_redraw(&self) {}
}
