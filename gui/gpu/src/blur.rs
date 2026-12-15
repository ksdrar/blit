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

struct BlurRenderer {
    horizontal: wgpu::RenderPipeline,
    vertical: wgpu::RenderPipeline,
    composite: wgpu::RenderPipeline,
    compute: wgpu::ComputePipeline,
    compute_layout: wgpu::BindGroupLayout,
    params_layout: wgpu::BindGroupLayout,
    textures_layout: wgpu::BindGroupLayout,
    intermediate: Option<(wgpu::Texture, wgpu::TextureView)>,
    extended: Option<(wgpu::Texture, wgpu::TextureView)>,
    textures: Option<TextureGroups>,
    compute_slots: Vec<Option<ComputeSlot>>,
    parameters: Vec<ParameterSlot>,
    parameters_used: usize,
    max_size: u32,
}

struct TextureGroups {
    size: [u32; 2],
    horizontal: wgpu::BindGroup,
    vertical: wgpu::BindGroup,
}

struct ParameterSlot {
    buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

struct ComputeSlot {
    passes: [ComputePass; 4],
}

struct ComputePass {
    buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

struct Prepared {
    parameter: usize,
    intermediate: wgpu::TextureView,
    scissor: PhysicalRect,
    size: [u32; 2],
    compute: bool,
    workgroups: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    radius: i32,
    clip: u32,
    origin: [i32; 2],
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
    padding: [u32; 4],
}

fn compute_pass(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    source: &wgpu::TextureView,
    destination: &wgpu::TextureView,
) -> ComputePass {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("blit gpu blur compute parameters"),
        size: size_of::<ComputeParams>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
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
    });
    ComputePass { buffer, bind_group }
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
            horizontal: pipeline("horizontal", INTERMEDIATE_FORMAT),
            vertical: pipeline("vertical", cx.format()),
            composite: pipeline("composite", cx.format()),
            compute,
            compute_layout,
            params_layout,
            textures_layout,
            intermediate: None,
            extended: None,
            textures: None,
            compute_slots: Vec::new(),
            parameters: Vec::new(),
            parameters_used: 0,
            max_size: device.limits().max_texture_dimension_2d,
        }
    }

    fn prepare(&mut self, radius: &u32, cx: &mut PrepareContext<'_>) -> Option<Prepared> {
        let source = cx.source()?.clone();
        let device = cx.device();
        let extent = wgpu::Extent3d {
            width: cx.size[0],
            height: cx.size[1],
            depth_or_array_layers: 1,
        };
        if self
            .intermediate
            .as_ref()
            .is_none_or(|(texture, _)| texture.size() != extent)
        {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("blit gpu blur intermediate"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: INTERMEDIATE_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::STORAGE_BINDING
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&Default::default());
            self.intermediate = Some((texture, view));
            self.textures = None;
            self.compute_slots.clear();
        }
        let intermediate = self.intermediate.as_ref().unwrap().1.clone();
        if self.textures.as_ref().is_none_or(|textures| textures.size != cx.size) {
            // the horizontal pass only samples binding 0: binding 1 must not reference the
            // intermediate texture it renders into (conflicting usages in one pass)
            let horizontal = texture_group(device, &self.textures_layout, &source, &source);
            let vertical = texture_group(device, &self.textures_layout, &intermediate, &source);
            self.textures = Some(TextureGroups {
                size: cx.size,
                horizontal,
                vertical,
            });
        }
        let screen = PhysicalRect::new(0, 0, cx.size[0] as i32, cx.size[1] as i32);
        let bounds = cx.bounds.intersection(screen).unwrap_or_default();
        let expanded = expanded_rect(cx.bounds, *radius)
            .intersection(screen)
            .unwrap_or_default();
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
        cx.queue().write_buffer(
            &self.parameters[parameter].buffer,
            0,
            bytemuck::bytes_of(&Params {
                radius: *radius as i32,
                clip: cx.clip,
                origin: [bounds.x, bounds.y],
            }),
        );
        let compute = *radius > COMPUTE_RADIUS
            && cx.size[0]
                .checked_add(MAX_PHYSICAL_RADIUS)
                .is_some_and(|width| width <= self.max_size)
            && cx.size[1]
                .checked_add(MAX_PHYSICAL_RADIUS)
                .is_some_and(|height| height <= self.max_size)
            && bounds.width > 0
            && bounds.height > 0
            && expanded.width > 0
            && expanded.height > 0;
        let mut workgroups = [0; 4];
        if compute {
            let needed = wgpu::Extent3d {
                width: cx.size[0] + MAX_PHYSICAL_RADIUS,
                height: cx.size[1] + MAX_PHYSICAL_RADIUS,
                depth_or_array_layers: 1,
            };
            if self
                .extended
                .as_ref()
                .is_none_or(|(texture, _)| texture.size() != needed)
            {
                let texture = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("blit gpu blur extended"),
                    size: needed,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: INTERMEDIATE_FORMAT,
                    usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                });
                let view = texture.create_view(&Default::default());
                self.extended = Some((texture, view));
                self.compute_slots.clear();
            }
            let extended = self.extended.as_ref().unwrap().1.clone();
            if self.compute_slots.len() <= parameter {
                self.compute_slots.resize_with(parameter + 1, || None);
            }
            if self.compute_slots[parameter].is_none() {
                let pass = |source: &wgpu::TextureView, destination: &wgpu::TextureView| {
                    compute_pass(device, &self.compute_layout, source, destination)
                };
                let passes = [
                    pass(&source, &extended),
                    pass(&extended, &intermediate),
                    pass(&intermediate, &extended),
                    pass(&extended, &intermediate),
                ];
                self.compute_slots[parameter] = Some(ComputeSlot { passes });
            }
            let slot = self.compute_slots[parameter].as_ref().unwrap();
            workgroups = [
                expanded.height as u32,
                expanded.height as u32,
                bounds.width as u32,
                bounds.width as u32,
            ];
            let values = [
                ComputeParams {
                    radius: *radius,
                    length: bounds.width as u32 + *radius,
                    vertical: 0,
                    forward: 0,
                    origin: bounds.x,
                    line_offset: expanded.y,
                    clamp_start: 0,
                    clamp_end: screen.width - 1,
                    padding: [0; 4],
                },
                ComputeParams {
                    radius: *radius,
                    length: bounds.width as u32,
                    vertical: 0,
                    forward: 1,
                    origin: 0,
                    line_offset: 0,
                    clamp_start: 0,
                    clamp_end: 0,
                    padding: [0; 4],
                },
                ComputeParams {
                    radius: *radius,
                    length: bounds.height as u32 + *radius,
                    vertical: 1,
                    forward: 0,
                    origin: bounds.y - expanded.y,
                    line_offset: 0,
                    clamp_start: 0,
                    clamp_end: expanded.height - 1,
                    padding: [0; 4],
                },
                ComputeParams {
                    radius: *radius,
                    length: bounds.height as u32,
                    vertical: 1,
                    forward: 1,
                    origin: 0,
                    line_offset: 0,
                    clamp_start: 0,
                    clamp_end: 0,
                    padding: [0; 4],
                },
            ];
            for (pass, value) in slot.passes.iter().zip(values) {
                cx.queue().write_buffer(&pass.buffer, 0, bytemuck::bytes_of(&value));
            }
        }
        Some(Prepared {
            parameter,
            intermediate,
            scissor: PhysicalRect::new(bounds.x, expanded.y, bounds.width, expanded.height),
            size: cx.size,
            compute,
            workgroups,
        })
    }

    fn render(&mut self, prepared: &[Prepared], cx: &mut RenderContext<'_>) {
        let textures = self
            .textures
            .as_ref()
            .expect("blur prepared without texture bind groups");
        for prepared in prepared {
            let intermediate = &prepared.intermediate;
            let parameter = &self.parameters[prepared.parameter].bind_group;
            if prepared.compute {
                let slot = self.compute_slots[prepared.parameter]
                    .as_ref()
                    .expect("compute blur prepared without resources");
                {
                    let mut pass = cx.encoder().begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("blit gpu blur compute"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&self.compute);
                    for (index, pass_slot) in slot.passes.iter().enumerate() {
                        pass.set_bind_group(0, &pass_slot.bind_group, &[]);
                        pass.dispatch_workgroups(prepared.workgroups[index], 1, 1);
                    }
                }
                let pass = cx.pass();
                pass.set_pipeline(&self.composite);
                pass.set_bind_group(1, parameter, &[]);
                pass.set_bind_group(2, &textures.vertical, &[]);
                pass.draw(0..4, 0..1);
                continue;
            }
            // horizontal pass spans the node's x extent and the vertically expanded rect,
            // ignoring clip: the vertical pass mixes by clip coverage, and its edge texels
            // sample intermediate pixels from outside the rounded clip, like the CPU span
            // mixing
            {
                let binding = cx.binding;
                let mut pass = cx.encoder().begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("blit gpu blur horizontal"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: intermediate,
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
                pass.set_bind_group(2, &textures.horizontal, &[]);
                pass.set_viewport(0.0, 0.0, prepared.size[0] as f32, prepared.size[1] as f32, 0.0, 1.0);
                pass.set_scissor_rect(
                    prepared.scissor.x.max(0) as u32,
                    prepared.scissor.y.max(0) as u32,
                    prepared.scissor.width.max(0) as u32,
                    prepared.scissor.height.max(0) as u32,
                );
                pass.draw(0..4, 0..1);
            }
            // vertical pass replaces the backdrop texels mixed by clip coverage (blend:
            // None): the destination currently holds exactly the snapshot texel, and a
            // convex mix of premultiplied pixels stays premultiplied
            let pass = cx.pass();
            pass.set_pipeline(&self.vertical);
            pass.set_bind_group(1, parameter, &[]);
            pass.set_bind_group(2, &textures.vertical, &[]);
            pass.draw(0..4, 0..1);
        }
    }

    fn reads(&self, radius: &u32, bounds: PhysicalRect) -> Option<PhysicalRect> {
        Some(expanded_rect(bounds, *radius))
    }

    fn finish_frame(&mut self) {
        self.parameters_used = 0;
    }
}

#[cfg(test)]
mod test {
    use blit::Paint;
    use blit_gui::blur::BackdropBlur;

    use super::expanded_rect;

    #[test]
    fn expanded_rect_matches_cpu_saturating_growth() {
        use blit::PhysicalRect;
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
}
