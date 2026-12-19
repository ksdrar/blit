use blit::{LogicalRect, Paint, PhysicalRect};
use blit_gui::blur::BackdropBlur;
use bytemuck::{Pod, Zeroable};

use crate::{DrawContext, PrepareContext, Render, RenderContext, Renderer};

/// the largest physical blur radius supported on GPU; the CPU stack blur caps at 2900px
const MAX_PHYSICAL_RADIUS: u32 = 128;
/// radii above this use the constant-time compute prefix-sum path instead of the shader
/// convolution loop
const COMPUTE_RADIUS: u32 = 16;
const INTERMEDIATE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const INTERMEDIATE_USAGE: wgpu::TextureUsages = wgpu::TextureUsages::RENDER_ATTACHMENT
    .union(wgpu::TextureUsages::STORAGE_BINDING)
    .union(wgpu::TextureUsages::TEXTURE_BINDING);
const EXTENDED_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::STORAGE_BINDING.union(wgpu::TextureUsages::TEXTURE_BINDING);
const SHRINK_FRAMES: u32 = 60;

impl Paint<BackdropBlur> for Renderer {
    fn paint(&mut self, bounds: LogicalRect, blur: &BackdropBlur) {
        if !blur.radius.is_finite() || blur.radius <= 0.0 {
            return;
        }
        // the logical radius is converted at replay time with the replay scale, so the
        // kernel and the replayed bounds always share one scale
        self.record(bounds).push(blur.radius.to_bits() as usize, draw);
    }
}

fn draw(radius: &usize, cx: &mut DrawContext<'_>) {
    if let Some(radius) = physical_radius(f32::from_bits(*radius as u32), cx.scale) {
        cx.render::<BlurRenderer>(&radius);
    }
}

fn physical_radius(logical: f32, scale: f32) -> Option<u32> {
    if !logical.is_finite() || logical <= 0.0 {
        return None;
    }
    let radius = (logical * scale).round();
    if radius <= 0.0 {
        return None;
    }
    Some(radius.min(MAX_PHYSICAL_RADIUS as f32) as u32)
}

/// the bounds widened by the blur radius on every side, saturating at the frame edges;
/// matches the CPU backends' reads region so edge texels replicate instead of bleeding
fn expanded_rect(bounds: PhysicalRect, radius: u32) -> PhysicalRect {
    let radius = radius as i32;
    PhysicalRect::new(
        bounds.x.saturating_sub(radius),
        bounds.y.saturating_sub(radius),
        bounds.width.saturating_add(radius.saturating_mul(2)),
        bounds.height.saturating_add(radius.saturating_mul(2)),
    )
}

struct Scratch {
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    size: [u32; 2],
}

fn create_scratch(device: &wgpu::Device, size: [u32; 2], usage: wgpu::TextureUsages, label: &str) -> Scratch {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: INTERMEDIATE_FORMAT,
        usage,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = texture.create_view(&Default::default());
    Scratch {
        _texture: texture,
        view,
        size,
    }
}

fn ensure_scratch(
    slot: &mut Option<Scratch>,
    device: &wgpu::Device,
    needed: [u32; 2],
    usage: wgpu::TextureUsages,
    label: &str,
) -> (wgpu::TextureView, [u32; 2]) {
    let size = slot.as_ref().map_or(needed, |scratch| {
        [scratch.size[0].max(needed[0]), scratch.size[1].max(needed[1])]
    });
    if slot.as_ref().is_none_or(|scratch| scratch.size != size) {
        *slot = Some(create_scratch(device, size, usage, label));
    }
    let scratch = slot.as_ref().unwrap();
    (scratch.view.clone(), scratch.size)
}

fn shrink_scratch(
    device: &wgpu::Device,
    slot: &mut Option<Scratch>,
    peak: [u32; 2],
    frames: &mut u32,
    usage: wgpu::TextureUsages,
    label: &str,
) {
    let oversized = peak != [0, 0]
        && slot.as_ref().is_some_and(|scratch| {
            scratch.size[0] > peak[0].saturating_mul(2) || scratch.size[1] > peak[1].saturating_mul(2)
        });
    if !oversized {
        *frames = 0;
        return;
    }
    *frames += 1;
    if *frames >= SHRINK_FRAMES {
        *slot = Some(create_scratch(device, peak, usage, label));
        *frames = 0;
    }
}

struct BlurRenderer {
    device: wgpu::Device,
    horizontal: wgpu::RenderPipeline,
    vertical: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,
    compute: wgpu::ComputePipeline,
    compute_layout: wgpu::BindGroupLayout,
    params_layout: wgpu::BindGroupLayout,
    textures_layout: wgpu::BindGroupLayout,
    intermediate: Option<Scratch>,
    extended: Option<Scratch>,
    parameters: Vec<ParameterSlot>,
    parameters_used: usize,
    compute_buffers: Vec<Option<ComputeBuffers>>,
    frame_intermediate: [u32; 2],
    frame_extended: [u32; 2],
    shrink_frames: u32,
    extended_shrink_frames: u32,
    last_used: u64,
    last_compute_used: u64,
    max_size: u32,
    max_workgroups: u32,
}

struct ParameterSlot {
    buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

struct ComputeBuffers {
    passes: [wgpu::Buffer; 4],
}

struct Prepared {
    parameter: usize,
    target: Option<wgpu::TextureView>,
    horizontal: Option<wgpu::BindGroup>,
    vertical: wgpu::BindGroup,
    passes: Option<[wgpu::BindGroup; 4]>,
    target_size: [u32; 2],
    region: [u32; 2],
    output_scissor: PhysicalRect,
    workgroups: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    radius: i32,
    clip: u32,
    target_origin: [i32; 2],
    source_origin: [i32; 2],
    stage_origin: [i32; 2],
    stage_size: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ComputeParams {
    radius: u32,
    length: u32,
    vertical: u32,
    forward: u32,
    origin: i32,
    line_offset: i32,
    clamp_start: i32,
    clamp_end: i32,
    source_origin: [i32; 2],
    padding: [u32; 2],
}

fn compute_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    buffer: &wgpu::Buffer,
    source: &wgpu::TextureView,
    destination: &wgpu::TextureView,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("blit gpu blur compute"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(source),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(destination),
            },
        ],
    })
}

fn texture_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    stage: &wgpu::TextureView,
    original: &wgpu::TextureView,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("blit gpu blur textures"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(stage),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(original),
            },
        ],
    })
}

impl Render for BlurRenderer {
    type Input = u32;
    type Prepared = Prepared;

    fn new(cx: &PrepareContext<'_>) -> Self {
        let device = cx.device();
        let params_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blit gpu blur parameters"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let textures_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blit gpu blur textures"),
            entries: &[0, 1].map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }),
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("blit gpu backdrop blur"),
            source: wgpu::ShaderSource::Wgsl([crate::SHADER, include_str!("blur.wgsl")].concat().into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blit gpu backdrop blur"),
            bind_group_layouts: &[Some(cx.layout()), Some(&params_layout), Some(&textures_layout)],
            immediate_size: 0,
        });
        let pipeline = |entry_point, format| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("blit gpu backdrop blur"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vertex"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry_point),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let compute_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("blit gpu backdrop blur compute"),
            source: wgpu::ShaderSource::Wgsl(include_str!("blur_compute.wgsl").into()),
        });
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("blit gpu blur compute"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: INTERMEDIATE_FORMAT,
                        view_dimension: wgpu::TextureViewDimension::D2,
                    },
                    count: None,
                },
            ],
        });
        let compute_layout_pipeline = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("blit gpu backdrop blur compute"),
            bind_group_layouts: &[Some(&compute_layout)],
            immediate_size: 0,
        });
        let compute = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some("blit gpu backdrop blur compute"),
            layout: Some(&compute_layout_pipeline),
            module: &compute_shader,
            entry_point: Some("main"),
            compilation_options: Default::default(),
            cache: None,
        });
        Self {
            device: device.clone(),
            horizontal: pipeline("horizontal", INTERMEDIATE_FORMAT),
            vertical: pipeline("vertical", cx.format()),
            composite: pipeline("composite", cx.format()),
            compute,
            compute_layout,
            params_layout,
            textures_layout,
            intermediate: None,
            extended: None,
            parameters: Vec::new(),
            parameters_used: 0,
            compute_buffers: Vec::new(),
            frame_intermediate: [0; 2],
            frame_extended: [0; 2],
            shrink_frames: 0,
            extended_shrink_frames: 0,
            last_used: 0,
            last_compute_used: 0,
            max_size: device.limits().max_texture_dimension_2d,
            max_workgroups: device.limits().max_compute_workgroups_per_dimension,
        }
    }

    fn prepare(&mut self, radius: &u32, cx: &mut PrepareContext<'_>) -> Option<Prepared> {
        let source = cx.source_ref()?;
        let source_view = source.view.clone();
        let source_area = source.area;
        let screen = PhysicalRect::new(0, 0, cx.size[0] as i32, cx.size[1] as i32);
        let bounds = cx.bounds.intersection(screen).unwrap_or_default();
        if bounds.width <= 0 || bounds.height <= 0 {
            return None;
        }
        let expanded = expanded_rect(bounds, *radius).intersection(screen).unwrap_or_default();
        if expanded.width <= 0 || expanded.height <= 0 {
            return None;
        }
        let width = bounds.width as u32;
        let height = bounds.height as u32;
        let expanded_height = expanded.height as u32;
        let intermediate_need = [width, expanded_height];
        let extended_need = width
            .checked_add(*radius)
            .zip(height.checked_add(*radius))
            .map(|(width, height)| [width, expanded_height.max(height)]);
        let compute = *radius > COMPUTE_RADIUS
            && intermediate_need[0] <= self.max_size
            && intermediate_need[1] <= self.max_size
            && width <= self.max_workgroups
            && expanded_height <= self.max_workgroups
            && extended_need.is_some_and(|need| need[0] <= self.max_size && need[1] <= self.max_size);
        let device = cx.device();
        let frame = cx.frame();
        self.last_used = frame;
        self.frame_intermediate = [
            self.frame_intermediate[0].max(intermediate_need[0]),
            self.frame_intermediate[1].max(intermediate_need[1]),
        ];
        let (intermediate_view, intermediate_size) = ensure_scratch(
            &mut self.intermediate,
            device,
            intermediate_need,
            INTERMEDIATE_USAGE,
            "blit gpu blur intermediate",
        );
        let parameter = self.parameters_used;
        self.parameters_used += 1;
        if self.parameters.len() <= parameter {
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("blit gpu blur parameters"),
                size: size_of::<Params>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("blit gpu blur parameters"),
                layout: &self.params_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                }],
            });
            self.parameters.push(ParameterSlot { buffer, bind_group });
        }
        let params = Params {
            radius: *radius as i32,
            clip: cx.clip,
            target_origin: [bounds.x, expanded.y],
            source_origin: [source_area.x, source_area.y],
            stage_origin: if compute {
                [bounds.x, bounds.y]
            } else {
                [bounds.x, expanded.y]
            },
            stage_size: if compute {
                [width, height]
            } else {
                [width, expanded_height]
            },
        };
        cx.queue()
            .write_buffer(&self.parameters[parameter].buffer, 0, bytemuck::bytes_of(&params));
        let vertical = texture_group(device, &self.textures_layout, &intermediate_view, &source_view);
        let mut workgroups = [0; 4];
        let mut passes = None;
        let mut horizontal = None;
        if compute {
            self.last_compute_used = frame;
            let need = extended_need.expect("compute blur has extended extent");
            self.frame_extended = [self.frame_extended[0].max(need[0]), self.frame_extended[1].max(need[1])];
            let (extended_view, _) = ensure_scratch(
                &mut self.extended,
                device,
                need,
                EXTENDED_USAGE,
                "blit gpu blur extended",
            );
            if self.compute_buffers.len() <= parameter {
                self.compute_buffers.resize_with(parameter + 1, || None);
            }
            if self.compute_buffers[parameter].is_none() {
                let make = || {
                    device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("blit gpu blur compute parameters"),
                        size: size_of::<ComputeParams>() as u64,
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    })
                };
                self.compute_buffers[parameter] = Some(ComputeBuffers {
                    passes: [make(), make(), make(), make()],
                });
            }
            let buffers = &self.compute_buffers[parameter].as_ref().unwrap().passes;
            let values = [
                ComputeParams {
                    radius: *radius,
                    length: width + *radius,
                    vertical: 0,
                    forward: 0,
                    origin: bounds.x,
                    line_offset: expanded.y,
                    clamp_start: 0,
                    clamp_end: screen.width - 1,
                    source_origin: [source_area.x, source_area.y],
                    padding: [0; 2],
                },
                ComputeParams {
                    radius: *radius,
                    length: width,
                    vertical: 0,
                    forward: 1,
                    origin: 0,
                    line_offset: 0,
                    clamp_start: 0,
                    clamp_end: 0,
                    source_origin: [0, 0],
                    padding: [0; 2],
                },
                ComputeParams {
                    radius: *radius,
                    length: height + *radius,
                    vertical: 1,
                    forward: 0,
                    origin: bounds.y - expanded.y,
                    line_offset: 0,
                    clamp_start: 0,
                    clamp_end: expanded.height - 1,
                    source_origin: [0, 0],
                    padding: [0; 2],
                },
                ComputeParams {
                    radius: *radius,
                    length: height,
                    vertical: 1,
                    forward: 1,
                    origin: 0,
                    line_offset: 0,
                    clamp_start: 0,
                    clamp_end: 0,
                    source_origin: [0, 0],
                    padding: [0; 2],
                },
            ];
            for (buffer, value) in buffers.iter().zip(values) {
                cx.queue().write_buffer(buffer, 0, bytemuck::bytes_of(&value));
            }
            workgroups = [expanded_height, expanded_height, width, width];
            let bind = |buffer: &wgpu::Buffer, source: &wgpu::TextureView, destination: &wgpu::TextureView| {
                compute_bind_group(device, &self.compute_layout, buffer, source, destination)
            };
            passes = Some([
                bind(&buffers[0], &source_view, &extended_view),
                bind(&buffers[1], &extended_view, &intermediate_view),
                bind(&buffers[2], &intermediate_view, &extended_view),
                bind(&buffers[3], &extended_view, &intermediate_view),
            ]);
        } else {
            horizontal = Some(texture_group(device, &self.textures_layout, &source_view, &source_view));
        }
        Some(Prepared {
            parameter,
            target: (!compute).then(|| intermediate_view.clone()),
            horizontal,
            vertical,
            passes,
            target_size: intermediate_size,
            region: intermediate_need,
            output_scissor: bounds,
            workgroups,
        })
    }

    fn render(&mut self, prepared: &[Prepared], cx: &mut RenderContext<'_>) {
        for prepared in prepared {
            let parameter = &self.parameters[prepared.parameter].bind_group;
            if let Some(passes) = &prepared.passes {
                {
                    let mut pass = cx.encoder().begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("blit gpu blur compute"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.compute);
                    for (index, pass_group) in passes.iter().enumerate() {
                        pass.set_bind_group(0, pass_group, &[]);
                        pass.dispatch_workgroups(prepared.workgroups[index], 1, 1);
                    }
                }
                let pass = cx.pass();
                pass.set_pipeline(&self.composite);
                pass.set_bind_group(1, parameter, &[]);
                pass.set_bind_group(2, &prepared.vertical, &[]);
                pass.set_scissor_rect(
                    prepared.output_scissor.x as u32,
                    prepared.output_scissor.y as u32,
                    prepared.output_scissor.width as u32,
                    prepared.output_scissor.height as u32,
                );
                pass.draw(0..4, 0..1);
                continue;
            }
            let target = prepared.target.as_ref().expect("shader blur prepared without target");
            let horizontal = prepared
                .horizontal
                .as_ref()
                .expect("shader blur prepared without horizontal bind group");
            {
                let binding = cx.binding;
                let mut pass = cx.encoder().begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("blit gpu blur horizontal"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                pass.set_pipeline(&self.horizontal);
                pass.set_bind_group(0, binding, &[]);
                pass.set_bind_group(1, parameter, &[]);
                pass.set_bind_group(2, horizontal, &[]);
                pass.set_viewport(
                    0.0,
                    0.0,
                    prepared.target_size[0] as f32,
                    prepared.target_size[1] as f32,
                    0.0,
                    1.0,
                );
                pass.set_scissor_rect(0, 0, prepared.region[0], prepared.region[1]);
                pass.draw(0..4, 0..1);
            }
            let pass = cx.pass();
            pass.set_pipeline(&self.vertical);
            pass.set_bind_group(1, parameter, &[]);
            pass.set_bind_group(2, &prepared.vertical, &[]);
            pass.set_scissor_rect(
                prepared.output_scissor.x as u32,
                prepared.output_scissor.y as u32,
                prepared.output_scissor.width as u32,
                prepared.output_scissor.height as u32,
            );
            pass.draw(0..4, 0..1);
        }
    }

    fn reads(&self, radius: &u32, bounds: PhysicalRect) -> Option<PhysicalRect> {
        (bounds.width > 0 && bounds.height > 0).then(|| expanded_rect(bounds, *radius))
    }

    fn finish_frame(&mut self) {
        self.parameters_used = 0;
        shrink_scratch(
            &self.device,
            &mut self.intermediate,
            self.frame_intermediate,
            &mut self.shrink_frames,
            INTERMEDIATE_USAGE,
            "blit gpu blur intermediate",
        );
        shrink_scratch(
            &self.device,
            &mut self.extended,
            self.frame_extended,
            &mut self.extended_shrink_frames,
            EXTENDED_USAGE,
            "blit gpu blur extended",
        );
        self.frame_intermediate = [0; 2];
        self.frame_extended = [0; 2];
    }

    fn prune(&mut self, frame: u64, idle_frames: u32) {
        if frame.saturating_sub(self.last_used) > u64::from(idle_frames) {
            self.release();
        } else if frame.saturating_sub(self.last_compute_used) > u64::from(idle_frames) && self.extended.is_some() {
            self.extended = None;
            self.compute_buffers.clear();
            self.extended_shrink_frames = 0;
        }
    }

    fn release(&mut self) {
        self.intermediate = None;
        self.extended = None;
        self.parameters.clear();
        self.parameters_used = 0;
        self.compute_buffers.clear();
        self.frame_intermediate = [0; 2];
        self.frame_extended = [0; 2];
        self.shrink_frames = 0;
        self.extended_shrink_frames = 0;
    }
}

#[cfg(test)]
mod test {
    use blit::{Paint, PhysicalRect};
    use blit_gui::blur::BackdropBlur;

    use super::expanded_rect;
    use crate::Render;

    #[test]
    fn expanded_rect_matches_cpu_saturating_growth() {
        assert_eq!(
            expanded_rect(PhysicalRect::new(10, 10, 20, 20), 5),
            PhysicalRect::new(5, 5, 30, 30)
        );
        assert_eq!(
            expanded_rect(PhysicalRect::new(0, 0, 8, 8), 128),
            PhysicalRect::new(-128, -128, 264, 264)
        );
    }

    #[test]
    fn invalid_radii_record_nothing() {
        let (device, mut renderer) = crate::test::noop_renderer();
        let target = crate::test::target_texture(&device, 8);
        for radius in [0.0, -1.0, f32::NAN, f32::INFINITY, 0.4] {
            renderer.paint(blit::LogicalRect::new(0.0, 0.0, 8.0, 8.0), &BackdropBlur::new(radius));
        }
        renderer.render(&target);
        assert_eq!(renderer.batch_count(), 0, "invalid radii must not record a blur call");
    }

    #[test]
    fn physical_radius_rounds_clamps_and_rejects() {
        use super::physical_radius;
        assert_eq!(physical_radius(2.0, 1.0), Some(2));
        assert_eq!(physical_radius(2.0, 2.0), Some(4));
        assert_eq!(physical_radius(9999.0, 1.0), Some(super::MAX_PHYSICAL_RADIUS));
        assert_eq!(physical_radius(0.4, 1.0), None);
        assert_eq!(physical_radius(0.0, 1.0), None);
        assert_eq!(physical_radius(-1.0, 1.0), None);
        assert_eq!(physical_radius(f32::NAN, 1.0), None);
    }

    #[test]
    fn valid_radius_records_one_call() {
        // the reads expansion at the capped radius is covered by expanded_rect above;
        // calls are cleared by reset_frame at the end of render, batches are not
        let (device, mut renderer) = crate::test::noop_renderer();
        let target = crate::test::target_texture(&device, 512);
        renderer.paint(blit::LogicalRect::new(0.0, 0.0, 8.0, 8.0), &BackdropBlur::new(9999.0));
        renderer.render(&target);
        assert_eq!(renderer.batch_count(), 1);
    }

    #[test]
    fn blur_scratch_is_region_sized_and_released_when_idle() {
        let (device, mut renderer) = crate::test::noop_renderer();
        let target = crate::test::target_texture(&device, 512);
        renderer.paint(
            blit::LogicalRect::new(100.0, 100.0, 40.0, 20.0),
            &BackdropBlur::new(4.0),
        );
        renderer.render(&target);
        let blur = renderer
            .renderers
            .iter()
            .position(|renderer| renderer.kind == std::any::TypeId::of::<super::BlurRenderer>())
            .expect("blur renderer");
        let blur = unsafe {
            &mut *renderer.renderers[blur]
                .value
                .cast::<crate::render::State<super::BlurRenderer>>()
                .as_ptr()
        };
        let intermediate = blur.value.intermediate.as_ref().expect("intermediate allocated");
        assert_eq!(intermediate.size, [40, 28]);
        assert!(
            blur.value.extended.is_none(),
            "non-compute blur must not allocate extended"
        );
        // the shared effect source is also region sized
        assert_eq!(renderer.sources[0].size, [48, 28]);
        blur.value.prune(renderer.frame + 61, 60);
        assert!(blur.value.intermediate.is_none());
        assert!(blur.value.parameters.is_empty());
        assert!(blur.value.compute_buffers.is_empty());
    }

    #[test]
    fn blur_compute_scratch_covers_region_and_releases_idle() {
        let (device, mut renderer) = crate::test::noop_renderer();
        let target = crate::test::target_texture(&device, 128);
        renderer.paint(blit::LogicalRect::new(20.0, 20.0, 20.0, 10.0), &BackdropBlur::new(18.0));
        renderer.render(&target);
        let index = renderer
            .renderers
            .iter()
            .position(|renderer| renderer.kind == std::any::TypeId::of::<super::BlurRenderer>())
            .expect("blur renderer");
        let blur = unsafe {
            &mut *renderer.renderers[index]
                .value
                .cast::<crate::render::State<super::BlurRenderer>>()
                .as_ptr()
        };
        // bounds are clipped to the 128 frame: x 20..40, y 20..30, expanded by 18
        let intermediate = blur.value.intermediate.as_ref().expect("intermediate allocated");
        assert_eq!(intermediate.size, [20, 46]);
        let extended = blur.value.extended.as_ref().expect("extended allocated");
        assert_eq!(extended.size, [38, 46]);
        assert_eq!(renderer.sources[0].size, [56, 46]);
        blur.value.release();
        assert!(blur.value.intermediate.is_none());
        assert!(blur.value.extended.is_none());
        assert!(blur.value.parameters.is_empty());
        assert!(blur.value.compute_buffers.is_empty());
    }
}
