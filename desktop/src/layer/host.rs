use std::{
    ptr::NonNull,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use smithay_client_toolkit::reexports::client::{Connection, Proxy, protocol::wl_surface::WlSurface};
use winit::{
    dpi::PhysicalSize,
    raw_window_handle::{
        HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle,
    },
};

use crate::SurfaceHost;

/// the wayland surface a layer backend renders into
///
/// holds its own connection clone so the display outlives the wgpu surface and clipboard
///
/// on drop the wgpu surface must go before the wl_surface: drivers call graphics.suspend()
/// before releasing the last LayerSurface/LayerHost handle
pub(crate) struct LayerHost {
    conn: Connection,
    surface: WlSurface,
    width: AtomicU32,
    height: AtomicU32,
    scale: AtomicU32,
    // wayland frame callbacks pace presents to the compositor's refresh rate; presenting
    // without waiting would unthrottle the render loop
    request_frame: Arc<dyn Fn() + Send + Sync>,
    frame_pending: AtomicBool,
    frame_ready: AtomicBool,
    force: AtomicBool,
}

impl LayerHost {
    pub fn new(conn: Connection, surface: WlSurface, request_frame: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self {
            conn,
            surface,
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            scale: AtomicU32::new(f32::to_bits(1.0)),
            request_frame,
            frame_pending: AtomicBool::new(false),
            // the first frame may be presented immediately
            frame_ready: AtomicBool::new(true),
            force: AtomicBool::new(false),
        }
    }

    pub fn set_size(&self, size: PhysicalSize<u32>) {
        self.width.store(size.width, Ordering::Relaxed);
        self.height.store(size.height, Ordering::Relaxed);
    }

    pub fn set_scale(&self, scale: f32) {
        self.scale.store(f32::to_bits(scale), Ordering::Relaxed);
    }

    /// true when a frame callback has fired since the last present
    pub fn can_present(&self) -> bool {
        self.frame_ready.load(Ordering::Acquire)
    }

    /// allows the next present to skip the frame-callback wait
    ///
    /// a size or scale change must be presented promptly, but the compositor may not fire
    /// the pending frame callback for an idle surface until it next commits or gets input,
    /// which would leave the surface rendering at the old size indefinitely
    pub fn force_present(&self) {
        self.force.store(true, Ordering::Release);
    }

    pub fn take_force(&self) -> bool {
        self.force.swap(false, Ordering::AcqRel)
    }

    /// whether a forced present is waiting, without consuming it
    pub fn forced(&self) -> bool {
        self.force.load(Ordering::Acquire)
    }

    pub fn frame_done(&self) {
        self.frame_pending.store(false, Ordering::Release);
        self.frame_ready.store(true, Ordering::Release);
    }
}

impl HasDisplayHandle for LayerHost {
    fn display_handle(
        &self,
    ) -> Result<winit::raw_window_handle::DisplayHandle<'_>, winit::raw_window_handle::HandleError> {
        let display = self.conn.backend().display_ptr();
        // safety: the connection keeps the display alive for the lifetime of this host
        let display = NonNull::new(display.cast()).ok_or(winit::raw_window_handle::HandleError::Unavailable)?;
        Ok(unsafe {
            winit::raw_window_handle::DisplayHandle::borrow_raw(RawDisplayHandle::Wayland(WaylandDisplayHandle::new(
                display,
            )))
        })
    }
}

impl HasWindowHandle for LayerHost {
    fn window_handle(
        &self,
    ) -> Result<winit::raw_window_handle::WindowHandle<'_>, winit::raw_window_handle::HandleError> {
        let surface = NonNull::new(self.surface.id().as_ptr().cast())
            .ok_or(winit::raw_window_handle::HandleError::Unavailable)?;
        // safety: the surface is kept alive by this host and by the layer surface
        Ok(unsafe {
            winit::raw_window_handle::WindowHandle::borrow_raw(RawWindowHandle::Wayland(WaylandWindowHandle::new(
                surface,
            )))
        })
    }
}

impl SurfaceHost for LayerHost {
    fn physical_size(&self) -> PhysicalSize<u32> {
        PhysicalSize::new(self.width.load(Ordering::Relaxed), self.height.load(Ordering::Relaxed))
    }

    fn scale_factor(&self) -> f64 {
        f32::from_bits(self.scale.load(Ordering::Relaxed)) as f64
    }

    fn request_redraw(&self) {}

    fn pre_present_notify(&self) {
        if !self.frame_pending.swap(true, Ordering::AcqRel) {
            self.frame_ready.store(false, Ordering::Release);
            (self.request_frame)();
        }
    }
}
