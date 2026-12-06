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
use winit::dpi::PhysicalSize;

use crate::{GraphicsBackend, GraphicsError, SurfaceHost};

#[cfg(target_os = "linux")]
const BACKENDS: wgpu::Backends = wgpu::Backends::VULKAN;
#[cfg(target_os = "macos")]
const BACKENDS: wgpu::Backends = wgpu::Backends::METAL;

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
    format: wgpu::TextureFormat,
    alpha: AlphaPreference,
    // dropped last, after the device that was created from it
    instance: wgpu::Instance,
}

impl SharedGpu {
    fn surface_config(
        &self,
        surface: &wgpu::Surface<'_>,
        width: u32,
        height: u32,
    ) -> Result<SurfaceConfiguration, IoError> {
        let mut config = surface
            .get_default_config(&self.adapter, width, height)
            .ok_or_else(|| IoError::other("GPU surface is not supported by the adapter"))?;
        let capabilities = surface.get_capabilities(&self.adapter);
        apply_alpha(&mut config, &capabilities, self.alpha);
        if !capabilities.formats.contains(&self.format) {
            return Err(IoError::other("GPU surface format changed"));
        }
        config.format = self.format;
        Ok(config)
    }
}

/// a cloneable handle to the session's GPU context
#[cfg(feature = "layer-shell")]
#[derive(Clone)]
pub struct SharedHandle(Arc<SharedGpu>);

pub struct Backend {
    pending: Option<(Box<dyn TextSystem>, Config)>,
    active: Option<Active>,
    renderer: Option<Renderer>,
    shared: Option<Arc<SharedGpu>>,
    // only used until the first resume moves it into SharedGpu
    instance: Option<wgpu::Instance>,
    stages: Stages,
    alpha: AlphaPreference,
    #[cfg(feature = "layer-shell")]
    layer_slot: Option<usize>,
    #[cfg(feature = "layer-shell")]
    layer_output: Option<String>,
}

impl Backend {
    pub fn new(text: impl TextSystem, config: Config) -> Self {
        #[cfg(feature = "layer-shell")]
        log_vulkan_layer_env();
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: BACKENDS,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!("[layer-trace] wgpu new instance={:p}", &instance);
        }
        Self {
            pending: Some((Box::new(text), config)),
            active: None,
            renderer: None,
            shared: None,
            instance: Some(instance),
            stages: Stages::default(),
            alpha: AlphaPreference::default(),
            #[cfg(feature = "layer-shell")]
            layer_slot: None,
            #[cfg(feature = "layer-shell")]
            layer_output: None,
        }
    }

    /// selects premultiplied alpha if the surface supports it
    pub fn alpha(mut self, preference: AlphaPreference) -> Self {
        self.alpha = preference;
        self
    }

    #[cfg(feature = "layer-shell")]
    pub(crate) fn share_handle(&self) -> Option<SharedHandle> {
        self.shared.as_ref().map(|shared| SharedHandle(shared.clone()))
    }

    #[cfg(feature = "layer-shell")]
    pub(crate) fn set_shared(&mut self, handle: SharedHandle) {
        self.shared = Some(handle.0);
        // this backend will never create its own instance/device
        self.instance = None;
    }

    #[cfg(feature = "layer-shell")]
    fn set_layer_identity_inner(&mut self, slot: usize, output: Option<String>) {
        self.layer_slot = Some(slot);
        self.layer_output = output;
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
        self.renderer
            .as_mut()
            .expect("GPU renderer is not initialized")
            .store_mut()
    }
}

impl<T> Paint<T> for Backend
where
    Renderer: Paint<T>,
{
    fn paint(&mut self, bounds: LogicalRect, command: &T) {
        self.renderer
            .as_mut()
            .expect("GPU renderer is not initialized")
            .paint(bounds, command);
    }
}

impl blit_gui::Context for Backend {
    fn text(&mut self) -> &mut dyn TextSystem {
        if let Some(renderer) = &mut self.renderer {
            renderer.text()
        } else {
            &mut *self.pending.as_mut().expect("GPU renderer config").0
        }
    }
}

impl GraphicsBackend for Backend {
    #[cfg(feature = "layer-shell")]
    fn set_layer_identity(&mut self, slot: usize, output: Option<String>) {
        self.set_layer_identity_inner(slot, output);
    }

    #[cfg(feature = "layer-shell")]
    fn set_shared(&mut self, handle: SharedHandle) {
        self.set_shared(handle);
    }

    #[cfg(feature = "layer-shell")]
    fn share_handle(&self) -> Option<SharedHandle> {
        self.share_handle()
    }

    fn create_image(&mut self, data: ImageData) -> Result<ImageHandle, GraphicsError> {
        let renderer = self
            .renderer
            .as_mut()
            .ok_or_else(|| IoError::other("GPU renderer is not initialized"))?;
        Ok(renderer.create_image(data))
    }

    fn resume(&mut self, host: Arc<dyn SurfaceHost>) -> Result<(), GraphicsError> {
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!(
                "[layer-trace] wgpu {:p} resume slot={:?} output={:?}",
                self as *const _, self.layer_slot, self.layer_output
            );
        }
        let size = host.physical_size();
        let width = size.width.max(1);
        let height = size.height.max(1);
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!("[layer-trace] wgpu {:p} resume: creating surface", self as *const _);
        }
        let surface = if let Some(shared) = &self.shared {
            shared.instance.create_surface(host.clone())?
        } else {
            self.instance
                .as_ref()
                .ok_or_else(|| IoError::other("GPU instance is not available"))?
                .create_surface(host.clone())?
        };
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!("[layer-trace] wgpu {:p} resume: surface created", self as *const _);
        }

        let surface_config = if let Some(shared) = &self.shared {
            shared.surface_config(&surface, width, height)?
        } else {
            #[cfg(feature = "layer-shell")]
            if cfg!(layer_trace) {
                eprintln!("[layer-trace] wgpu {:p} resume: requesting adapter", self as *const _);
            }
            let instance = self.instance.take().expect("GPU instance");
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                compatible_surface: Some(&surface),
                ..Default::default()
            }))?;
            #[cfg(feature = "layer-shell")]
            if cfg!(layer_trace) {
                eprintln!("[layer-trace] wgpu {:p} resume: adapter ready", self as *const _);
            }
            let mut surface_config = surface
                .get_default_config(&adapter, width, height)
                .ok_or_else(|| IoError::other("GPU surface is not supported by the adapter"))?;
            let capabilities = surface.get_capabilities(&adapter);
            apply_alpha(&mut surface_config, &capabilities, self.alpha);
            let formats = capabilities.formats;
            let linear_format = surface_config.format.remove_srgb_suffix();
            if formats.contains(&linear_format) {
                surface_config.format = linear_format;
            } else {
                surface_config.format = formats
                    .into_iter()
                    .find(|format| !format.is_srgb())
                    .ok_or_else(|| IoError::other("GPU surface has no non-sRGB format"))?;
            }
            #[cfg(feature = "layer-shell")]
            if cfg!(layer_trace) {
                eprintln!("[layer-trace] wgpu {:p} resume: requesting device", self as *const _);
            }
            let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                required_features: adapter.features() & wgpu::Features::TIMESTAMP_QUERY,
                required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
                ..Default::default()
            }))?;
            #[cfg(feature = "layer-shell")]
            if cfg!(layer_trace) {
                eprintln!(
                    "[layer-trace] wgpu {:p} device created adapter={:p} device={:p}",
                    self as *const _, &adapter, &device
                );
            }
            let shared = Arc::new(SharedGpu {
                adapter,
                device,
                queue,
                format: surface_config.format,
                alpha: self.alpha,
                instance,
            });
            self.shared = Some(shared);
            surface_config
        };

        if self.renderer.is_none() {
            let shared = self.shared.as_ref().expect("shared GPU");
            let (text, config) = self.pending.take().expect("GPU renderer config");
            self.renderer = Some(Renderer::new(
                shared.device.clone(),
                shared.queue.clone(),
                surface_config.format,
                text,
                config,
            ));
        }
        self.active = Some(Active {
            surface,
            config: surface_config,
            host,
        });
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            if let (Some(shared), Some(active)) = (self.shared.as_ref(), self.active.as_ref()) {
                eprintln!(
                    "[layer-trace] wgpu {:p} ready slot={:?} output={:?} instance={:p} device={:p} surface={:p}",
                    self as *const _,
                    self.layer_slot,
                    self.layer_output,
                    &shared.instance,
                    &shared.device,
                    &active.surface
                );
            }
        }
        Ok(())
    }

    fn suspend(&mut self) {
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!(
                "[layer-trace] wgpu {:p} suspend slot={:?} output={:?} active={} shared={}",
                self as *const _,
                self.layer_slot,
                self.layer_output,
                self.active.is_some(),
                self.shared.is_some()
            );
        }
        self.active = None;
    }

    fn shutdown(&mut self) {
        self.suspend();
        self.renderer = None;
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!("[layer-trace] wgpu {:p} shutdown: renderer=None", self as *const _);
        }
    }

    fn resize(&mut self, size: PhysicalSize<u32>) -> Result<(), GraphicsError> {
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!(
                "[layer-trace] wgpu {:p} resize slot={:?} output={:?} size={size:?}",
                self as *const _, self.layer_slot, self.layer_output
            );
        }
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
        #[cfg(feature = "layer-shell")]
        if cfg!(layer_trace) {
            eprintln!(
                "[layer-trace] wgpu {:p} set_scale slot={:?} output={:?} scale={scale}",
                self as *const _, self.layer_slot, self.layer_output
            );
        }
        self.renderer
            .as_mut()
            .expect("GPU renderer is not initialized")
            .set_scale(scale);
    }

    fn push_clip(&mut self, area: LogicalRect, radius: BorderRadius) {
        self.renderer
            .as_mut()
            .expect("GPU renderer is not initialized")
            .push_clip(area, radius);
    }

    fn pop_clip(&mut self) {
        self.renderer
            .as_mut()
            .expect("GPU renderer is not initialized")
            .pop_clip();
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
        let trace = cfg!(layer_trace);
        let self_ptr = self as *const _;
        #[cfg(feature = "layer-shell")]
        let (layer_slot, layer_output) = (self.layer_slot, self.layer_output.clone());
        #[cfg(feature = "layer-shell")]
        let device_ptr = self.shared.as_ref().map(|shared| &shared.device as *const _);
        if trace {
            #[cfg(feature = "layer-shell")]
            eprintln!(
                "[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?} output={layer_output:?} device={device_ptr:?}: get_current_texture"
            );
        }
        let (Some(active), Some(shared), Some(renderer)) = (&mut self.active, &self.shared, &mut self.renderer) else {
            return Ok(false);
        };
        let mut retried = false;
        let (frame, suboptimal) = loop {
            match active.surface.get_current_texture() {
                CurrentSurfaceTexture::Success(frame) => break (frame, false),
                CurrentSurfaceTexture::Suboptimal(frame) => break (frame, true),
                CurrentSurfaceTexture::Timeout => {
                    if trace {
                        #[cfg(feature = "layer-shell")]
                        eprintln!("[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?}: Timeout");
                    }
                    active.host.request_redraw();
                    return Ok(false);
                }
                CurrentSurfaceTexture::Occluded => {
                    if trace {
                        #[cfg(feature = "layer-shell")]
                        eprintln!("[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?}: Occluded");
                    }
                    return Ok(false);
                }
                status @ (CurrentSurfaceTexture::Outdated | CurrentSurfaceTexture::Lost) if !retried => {
                    if trace {
                        #[cfg(feature = "layer-shell")]
                        eprintln!(
                            "[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?}: recover from {status:?}"
                        );
                    }
                    retried = true;
                    if matches!(status, CurrentSurfaceTexture::Lost) {
                        if trace {
                            #[cfg(feature = "layer-shell")]
                            eprintln!("[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?}: recreate surface");
                        }
                        let surface = shared.instance.create_surface(active.host.clone())?;
                        let config = shared.surface_config(&surface, active.config.width, active.config.height)?;
                        if trace {
                            #[cfg(feature = "layer-shell")]
                            eprintln!(
                                "[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?}: configure recreated surface"
                            );
                        }
                        surface.configure(&shared.device, &config);
                        active.surface = surface;
                        active.config = config;
                    } else {
                        if trace {
                            #[cfg(feature = "layer-shell")]
                            eprintln!(
                                "[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?}: reconfigure surface"
                            );
                        }
                        active.surface.configure(&shared.device, &active.config);
                    }
                }
                CurrentSurfaceTexture::Outdated | CurrentSurfaceTexture::Lost => {
                    if trace {
                        #[cfg(feature = "layer-shell")]
                        eprintln!("[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?}: retry exhausted");
                    }
                    active.host.request_redraw();
                    return Ok(false);
                }
                CurrentSurfaceTexture::Validation => {
                    return Err(IoError::other("GPU surface validation failed").into());
                }
            }
        };
        if trace {
            #[cfg(feature = "layer-shell")]
            eprintln!(
                "[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?}: get_current_texture result suboptimal={suboptimal}"
            );
        }

        profiler.mark(self.stages.present, || started_at.elapsed());
        renderer.render_profiled(&frame.texture, profiler, self.stages.gpu);
        profiler.mark(self.stages.encode, || started_at.elapsed());
        if trace {
            #[cfg(feature = "layer-shell")]
            eprintln!("[layer-trace] wgpu {self_ptr:p} render slot={layer_slot:?}: present");
        }
        active.host.pre_present_notify();
        shared.queue.present(frame);
        if suboptimal {
            active.surface.configure(&shared.device, &active.config);
        }
        profiler.mark(self.stages.present, || started_at.elapsed());
        Ok(true)
    }
}

#[cfg(feature = "layer-shell")]
fn log_vulkan_layer_env() {
    if !cfg!(layer_trace) {
        return;
    }
    for key in [
        "VK_INSTANCE_LAYERS",
        "VK_ADD_LAYER_PATH",
        "VK_LOADER_LAYERS_DISABLE",
        "VK_LOADER_LAYERS_DISABLE_IMPLICIT",
        "VK_ICD_FILENAMES",
        "VK_ADD_DRIVER_FILES",
        "VK_DRIVER_FILES",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
    ] {
        eprintln!("[layer-trace] env {key}={:?}", std::env::var_os(key));
    }
    let mut dirs = vec![
        std::path::PathBuf::from("/usr/share/vulkan/implicit_layer.d"),
        std::path::PathBuf::from("/usr/local/share/vulkan/implicit_layer.d"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(std::path::PathBuf::from(home).join(".local/share/vulkan/implicit_layer.d"));
    }
    for dir in dirs {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|extension| extension == "json") {
                    eprintln!("[layer-trace] implicit layer file {path:?}");
                    if let Ok(contents) = std::fs::read_to_string(&path) {
                        eprintln!("[layer-trace] implicit layer contents {path:?}: {}", contents.trim());
                    }
                }
            }
        }
    }
}

#[cfg(feature = "layer-shell")]
impl Drop for Backend {
    fn drop(&mut self) {
        if cfg!(layer_trace) {
            eprintln!(
                "[layer-trace] wgpu {:p} drop slot={:?} shared={} active={}",
                self as *const _,
                self.layer_slot,
                self.shared.is_some(),
                self.active.is_some()
            );
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Stages {
    encode: StageId,
    gpu: StageId,
    present: StageId,
}

struct Active {
    surface: wgpu::Surface<'static>,
    config: SurfaceConfiguration,
    host: Arc<dyn SurfaceHost>,
}

fn apply_alpha(
    config: &mut SurfaceConfiguration,
    capabilities: &wgpu::SurfaceCapabilities,
    preference: AlphaPreference,
) {
    if preference != AlphaPreference::PreMultiplied {
        return;
    }
    if capabilities
        .alpha_modes
        .contains(&wgpu::CompositeAlphaMode::PreMultiplied)
    {
        config.alpha_mode = wgpu::CompositeAlphaMode::PreMultiplied;
    } else {
        eprintln!("warning: surface does not support premultiplied alpha; using the default mode");
    }
}
