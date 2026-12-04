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
