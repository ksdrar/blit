use std::{io::Error as IoError, sync::Arc, time::Instant};

use blit::{LogicalRect, Paint};
use blit_gui::{
    image::{ImageData, ImageHandle},
    style::BorderRadius,
    text::TextSystem,
};
use blit_profile::{FrameProfiler, StageId};
use blit_wgpu::Renderer;
use wgpu::{CurrentSurfaceTexture, SurfaceConfiguration};
use winit::{dpi::PhysicalSize, window::Window};

use crate::{GraphicsBackend, GraphicsError, SurfaceHost};

#[cfg(target_os = "linux")]
const BACKENDS: wgpu::Backends = wgpu::Backends::VULKAN;
#[cfg(target_os = "macos")]
const BACKENDS: wgpu::Backends = wgpu::Backends::METAL;
#[cfg(target_os = "windows")]
const BACKENDS: wgpu::Backends = wgpu::Backends::DX12;

pub use blit_wgpu::RendererConfig as Config;

/// whether the surface composites with an opaque or premultiplied alpha channel
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AlphaPreference {
    #[default]
    Opaque,
    PreMultiplied,
}

/// one Vulkan instance/device shared by every layer surface in a session
struct SharedGpu {
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    // dropped last, after the device that was created from it
    instance: wgpu::Instance,
}

#[cfg(all(feature = "layer-shell", target_os = "linux"))]
#[derive(Clone)]
pub(crate) struct SharedHandle(Arc<SharedGpu>);

/// gpu backend with a lazy surface lifecycle: pending holds the text system and config until
/// the first resume, which also creates the shared device and renderer. suspend drops only the
/// active surface; shutdown drops the renderer too, so the renderer stays usable for offscreen
/// layout between a suspend and the next resume. callers must not use the backend before its
/// first resume (other than text()) or after shutdown.
pub struct Backend {
    pending: Option<(Box<dyn TextSystem>, Config)>,
    active: Option<Active>,
    renderer: Option<Renderer>,
    shared: Option<Arc<SharedGpu>>,
    // the swapchain format this backend's renderer was built for
    format: Option<wgpu::TextureFormat>,
    // only used until the first resume moves it into SharedGpu
    instance: Option<wgpu::Instance>,
    stages: Stages,
    alpha: AlphaPreference,
    alpha_warned: bool,
}

struct Active {
    surface: wgpu::Surface<'static>,
    config: SurfaceConfiguration,
    host: Arc<dyn SurfaceHost>,
}

impl Backend {
    fn renderer(&self) -> &Renderer {
        self.renderer.as_ref().expect("GPU renderer is not initialized")
    }

    fn renderer_mut(&mut self) -> &mut Renderer {
        self.renderer.as_mut().expect("GPU renderer is not initialized")
    }

    /// creates a backend attached to a native window, ready to render
    pub fn new(window: Arc<Window>, text: impl TextSystem, config: Config) -> Result<Self, GraphicsError> {
        let mut backend = Self::new_pending(text, config);
        backend.resume(window)?;
        Ok(backend)
    }

    /// creates a backend with no surface yet; resume attaches one later
    pub fn new_pending(text: impl TextSystem, config: Config) -> Self {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: BACKENDS,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        Self {
            pending: Some((Box::new(text), config)),
            active: None,
            renderer: None,
            shared: None,
            format: None,
            instance: Some(instance),
            stages: Stages::default(),
            alpha: AlphaPreference::default(),
            alpha_warned: false,
        }
    }

    pub fn alpha(mut self, preference: AlphaPreference) -> Self {
        self.alpha = preference;
        self
    }

    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn share_handle(&self) -> Option<SharedHandle> {
        self.shared.as_ref().map(|shared| SharedHandle(shared.clone()))
    }

    #[cfg(all(feature = "layer-shell", target_os = "linux"))]
    pub(crate) fn set_shared(&mut self, handle: SharedHandle) {
        self.shared = Some(handle.0);
        // this backend will never create its own instance/device
        self.instance = None;
    }
}

impl blit::Context for Backend {
    type Scalar = f32;
}

impl blit::HasFrameStore for Backend {
    fn store(&self) -> &blit::FrameStore {
        self.renderer().store()
    }

    fn store_mut(&mut self) -> blit::FrameStoreMut<'_> {
        self.renderer_mut().store_mut()
    }
}

impl<T> Paint<T> for Backend
where
    Renderer: Paint<T>,
{
    fn paint(&mut self, bounds: LogicalRect, command: &T) {
        self.renderer_mut().paint(bounds, command);
    }
}

impl blit_gui::Context for Backend {
    fn text(&mut self) -> &mut dyn TextSystem {
        if let Some(renderer) = &mut self.renderer {
            renderer.text()
        } else {
            &mut *self.pending.as_mut().expect("GPU renderer is not initialized").0
        }
    }
}

impl GraphicsBackend for Backend {
    fn resume(&mut self, host: Arc<dyn SurfaceHost>) -> Result<(), GraphicsError> {
        if self.active.is_some() {
            return Ok(());
        }
        if self.renderer.is_none() && self.pending.is_none() {
            return Err(IoError::other("GPU backend was shut down").into());
        }
        let size = host.physical_size();
        let surface = match (&self.shared, &self.instance) {
            (Some(shared), _) => shared.instance.create_surface(host.clone())?,
            (None, Some(instance)) => instance.create_surface(host.clone())?,
            (None, None) => return Err(IoError::other("GPU instance is not available").into()),
        };
        let shared = if let Some(shared) = self.shared.clone() {
            shared
        } else {
            let instance = self.instance.as_ref().expect("GPU instance");
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface: Some(&surface),
                ..Default::default()
            }))?;
            let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                required_features: adapter.features() & wgpu::Features::TIMESTAMP_QUERY,
                required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
                ..Default::default()
            }))?;
            // only move the instance once everything succeeded, so a failed resume can retry
            let shared = Arc::new(SharedGpu {
                adapter,
                device,
                queue,
                instance: self.instance.take().expect("GPU instance"),
            });
            self.shared = Some(shared.clone());
            shared
        };
        let mut config = surface
            .get_default_config(&shared.adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| IoError::other("GPU surface is not supported by the adapter"))?;
        let capabilities = surface.get_capabilities(&shared.adapter);
        apply_alpha(
            &mut config,
            &capabilities.alpha_modes,
            self.alpha,
            &mut self.alpha_warned,
        );
        config.format = choose_format(config.format, &capabilities.formats, self.format)?;
        self.format = Some(config.format);
        if self.renderer.is_none() {
            let (text, renderer_config) = self.pending.take().expect("GPU renderer config");
            self.renderer = Some(Renderer::new(
                shared.device.clone(),
                shared.queue.clone(),
                config.format,
                text,
                renderer_config,
            ));
        }
        self.active = Some(Active { surface, config, host });
        Ok(())
    }

    fn suspend(&mut self) {
        self.active = None;
    }

    fn shutdown(&mut self) {
        self.suspend();
        self.renderer = None;
    }

    fn create_image(&mut self, data: ImageData) -> ImageHandle {
        self.renderer_mut().create_image(data)
    }

    fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), GraphicsError> {
        let (Some(active), Some(shared)) = (&mut self.active, &self.shared) else {
            return Ok(());
        };
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        active.config.width = size.width;
        active.config.height = size.height;
        active.surface.configure(&shared.device, &active.config);
        Ok(())
    }

    fn set_scale(&mut self, scale: f32) {
        self.renderer_mut().set_scale(scale);
    }

    fn push_clip(&mut self, area: LogicalRect, radius: BorderRadius) {
        self.renderer_mut().push_clip(area, radius);
    }

    fn pop_clip(&mut self) {
        self.renderer_mut().pop_clip();
    }

    fn register_profiler(&mut self, profiler: &mut FrameProfiler) {
        self.stages = Stages {
            encode: profiler.register("encode"),
            present: profiler.register("present"),
            gpu: profiler.register("gpu"),
        };
    }

    fn reset_frame(&mut self) {
        if let Some(renderer) = &mut self.renderer {
            renderer.reset_frame();
        }
    }

    fn render(&mut self, profiler: &mut FrameProfiler, started_at: Instant) -> Result<bool, GraphicsError> {
        let (Some(active), Some(shared), Some(renderer)) = (&mut self.active, &self.shared, &mut self.renderer) else {
            return Ok(false);
        };
        let mut retried = false;
        let (frame, suboptimal) = loop {
            match active.surface.get_current_texture() {
                CurrentSurfaceTexture::Success(frame) => break (frame, false),
                CurrentSurfaceTexture::Suboptimal(frame) => break (frame, true),
                CurrentSurfaceTexture::Timeout => {
                    active.host.request_redraw();
                    return Ok(false);
                }
                CurrentSurfaceTexture::Occluded => return Ok(false),
                status @ (CurrentSurfaceTexture::Outdated | CurrentSurfaceTexture::Lost) if !retried => {
                    retried = true;
                    if matches!(status, CurrentSurfaceTexture::Lost) {
                        let surface = shared.instance.create_surface(active.host.clone())?;
                        let mut config = surface
                            .get_default_config(&shared.adapter, active.config.width, active.config.height)
                            .ok_or_else(|| IoError::other("GPU surface is not supported by the adapter"))?;
                        let capabilities = surface.get_capabilities(&shared.adapter);
                        apply_alpha(
                            &mut config,
                            &capabilities.alpha_modes,
                            self.alpha,
                            &mut self.alpha_warned,
                        );
                        config.format =
                            choose_format(config.format, &capabilities.formats, Some(active.config.format))?;
                        surface.configure(&shared.device, &config);
                        active.surface = surface;
                        active.config = config;
                    } else {
                        active.surface.configure(&shared.device, &active.config);
                    }
                }
                CurrentSurfaceTexture::Outdated | CurrentSurfaceTexture::Lost => {
                    active.host.request_redraw();
                    return Ok(false);
                }
                CurrentSurfaceTexture::Validation => {
                    return Err(IoError::other("GPU surface validation failed").into());
                }
            }
        };
        profiler.mark(self.stages.present, || started_at.elapsed());
        renderer.render_profiled(&frame.texture, profiler, self.stages.gpu);
        profiler.mark(self.stages.encode, || started_at.elapsed());
        active.host.pre_present_notify();
        shared.queue.present(frame);
        if suboptimal {
            active.surface.configure(&shared.device, &active.config);
        }
        profiler.mark(self.stages.present, || started_at.elapsed());
        Ok(true)
    }
}

#[derive(Clone, Copy, Default)]
struct Stages {
    encode: StageId,
    gpu: StageId,
    present: StageId,
}

fn apply_alpha(
    config: &mut SurfaceConfiguration,
    alpha_modes: &[wgpu::CompositeAlphaMode],
    preference: AlphaPreference,
    warned: &mut bool,
) {
    if preference != AlphaPreference::PreMultiplied {
        return;
    }
    if alpha_modes.contains(&wgpu::CompositeAlphaMode::PreMultiplied) {
        config.alpha_mode = wgpu::CompositeAlphaMode::PreMultiplied;
    } else if !*warned {
        *warned = true;
        eprintln!("warning: surface does not support premultiplied alpha; using the default mode");
    }
}

/// keeps a surface on the format its renderer was built for, or picks the first usable one
fn choose_format(
    default: wgpu::TextureFormat,
    formats: &[wgpu::TextureFormat],
    remembered: Option<wgpu::TextureFormat>,
) -> Result<wgpu::TextureFormat, IoError> {
    if let Some(format) = remembered {
        return if formats.contains(&format) {
            Ok(format)
        } else {
            Err(IoError::other(format!(
                "output surface does not support the session's GPU format {format:?}"
            )))
        };
    }
    let linear = default.remove_srgb_suffix();
    if formats.contains(&linear) {
        return Ok(linear);
    }
    formats
        .iter()
        .copied()
        .find(|format| !format.has_srgb_suffix())
        .ok_or_else(|| IoError::other("GPU surface has no non-sRGB format"))
}
