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
        Self {
            pending: Some((Box::new(text), config)),
            active: None,
            renderer: None,
            shared: None,
            format: None,
            stages: Stages::default(),
            alpha: AlphaPreference::default(),
            alpha_warned: false,
        }
    }

    /// sets the alpha preference; must be called before the backend is resumed
    /// (Backend::new resumes immediately, so use new_pending for a custom preference)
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
    }
}

impl blit::Context for Backend {
    type Scalar = f32;
}

impl blit::HasFrameStore for Backend {
    fn store(&self) -> &blit::FrameStore {
        self.renderer.as_ref().expect("GPU renderer is not initialized").store()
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
        // the instance is created lazily here: a backend pre-shared via set_shared (every
        // layer window after the first) never creates one at all
        let mut instance: Option<wgpu::Instance> = None;
        let surface = match &self.shared {
            Some(shared) => shared.instance.create_surface(host.clone())?,
            None => instance
                .get_or_insert_with(|| {
                    wgpu::Instance::new(wgpu::InstanceDescriptor {
                        backends: BACKENDS,
                        ..wgpu::InstanceDescriptor::new_without_display_handle()
                    })
                })
                .create_surface(host.clone())?,
        };
        let shared = if let Some(shared) = self.shared.clone() {
            shared
        } else {
            let adapter = pollster::block_on(
                instance
                    .as_ref()
                    .expect("instance created above for the surface")
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        compatible_surface: Some(&surface),
                        ..Default::default()
                    }),
            )?;
            let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                required_features: adapter.features() & wgpu::Features::TIMESTAMP_QUERY,
                required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
                ..Default::default()
            }))?;
            // only move the instance into SharedGpu once everything succeeded, so a failed
            // resume can retry with a fresh one
            let shared = Arc::new(SharedGpu {
                adapter,
                device,
                queue,
                instance: instance.take().expect("instance created above for the surface"),
            });
            self.shared = Some(shared.clone());
            shared
        };
        let config = make_config(
            &surface,
            &shared.adapter,
            size.width.max(1),
            size.height.max(1),
            self.alpha,
            self.format,
            &mut self.alpha_warned,
        )?;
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
        if let Some(renderer) = &mut self.renderer {
            renderer.release_retained();
        }
    }

    fn release_retained(&mut self) {
        if let Some(renderer) = &mut self.renderer {
            renderer.release_retained();
        }
    }

    fn shutdown(&mut self) {
        self.suspend();
        self.renderer = None;
        self.pending = None;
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

    fn advance_idle(&mut self) {
        if let Some(renderer) = &mut self.renderer {
            renderer.advance_idle();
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
                        let config = make_config(
                            &surface,
                            &shared.adapter,
                            active.config.width,
                            active.config.height,
                            self.alpha,
                            Some(active.config.format),
                            &mut self.alpha_warned,
                        )?;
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

fn make_config(
    surface: &wgpu::Surface,
    adapter: &wgpu::Adapter,
    width: u32,
    height: u32,
    alpha: AlphaPreference,
    remembered: Option<wgpu::TextureFormat>,
    warned: &mut bool,
) -> Result<SurfaceConfiguration, GraphicsError> {
    let mut config = surface
        .get_default_config(adapter, width, height)
        .ok_or_else(|| IoError::other("GPU surface is not supported by the adapter"))?;
    let capabilities = surface.get_capabilities(adapter);
    apply_alpha(&mut config, &capabilities.alpha_modes, alpha, warned);
    config.format = choose_format(config.format, &capabilities.formats, remembered)?;
    config.usage |= capabilities.usages & (wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST);
    Ok(config)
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
