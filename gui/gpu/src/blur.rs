use blit::{LogicalRect, Paint, PhysicalRect};
use blit_gui::blur::BackdropBlur;
use bytemuck::{Pod, Zeroable};

use crate::{DrawContext, PrepareContext, Render, RenderContext, Renderer};

/// the largest physical blur radius supported on GPU; the CPU stack blur is O(1) per pixel
/// in the radius while the GPU convolution is O(radius), so absurd radii are clamped
/// (typical backdrop radii are a few logical pixels)
const MAX_PHYSICAL_RADIUS: u32 = 128;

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

/// converts a logical blur radius to the physical kernel radius: rounded at the replay
/// scale, clamped to MAX_PHYSICAL_RADIUS, and None for radii that round to zero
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
    params_layout: wgpu::BindGroupLayout,
    textures_layout: wgpu::BindGroupLayout,
    intermediate: Option<(wgpu::Texture, wgpu::TextureView)>,
}

struct Prepared {
    params: wgpu::BindGroup,
    horizontal_textures: wgpu::BindGroup,
    vertical_textures: wgpu::BindGroup,
    expanded: PhysicalRect,
    intermediate: wgpu::TextureView,
    size: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    radius: i32,
    clip: u32,
    padding: [u32; 2],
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
        let pipeline = |entry_point| {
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
                        format: cx.format(),
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        Self {
            horizontal: pipeline("horizontal"),
            vertical: pipeline("vertical"),
            params_layout,
            textures_layout,
            intermediate: None,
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
                format: cx.format(),
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&Default::default());
            self.intermediate = Some((texture, view));
        }
        let intermediate = &self.intermediate.as_ref().unwrap().1;
        let texture_group = |stage: &wgpu::TextureView, original: &wgpu::TextureView| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("blit gpu blur textures"),
                layout: &self.textures_layout,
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
        };
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("blit gpu blur parameters"),
            size: size_of::<Params>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        cx.queue().write_buffer(
            &buffer,
            0,
            bytemuck::bytes_of(&Params {
                radius: *radius as i32,
                clip: cx.clip,
                padding: [0; 2],
            }),
        );
        let params = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("blit gpu blur parameters"),
            layout: &self.params_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: buffer.as_entire_binding(),
            }],
        });
        let screen = PhysicalRect::new(0, 0, cx.size[0] as i32, cx.size[1] as i32);
        Some(Prepared {
            intermediate: intermediate.clone(),
            size: cx.size,
            params,
            // the horizontal pass only samples binding 0: binding 1 must not reference the
            // intermediate texture it renders into (conflicting usages in one pass)
            horizontal_textures: texture_group(&source, &source),
            vertical_textures: texture_group(intermediate, &source),
            expanded: expanded_rect(cx.bounds, *radius)
                .intersection(screen)
                .unwrap_or_default(),
        })
    }

    fn render(&mut self, prepared: &[Prepared], cx: &mut RenderContext<'_>) {
        for prepared in prepared {
            let intermediate = &prepared.intermediate;
            // horizontal pass over the fully expanded rect, ignoring clip: the vertical
            // pass mixes by clip coverage, and its edge texels sample intermediate pixels
            // from outside the rounded clip, like the CPU span mixing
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
                pass.set_bind_group(1, &prepared.params, &[]);
                pass.set_bind_group(2, &prepared.horizontal_textures, &[]);
                pass.set_viewport(0.0, 0.0, prepared.size[0] as f32, prepared.size[1] as f32, 0.0, 1.0);
                pass.set_scissor_rect(
                    prepared.expanded.x.max(0) as u32,
                    prepared.expanded.y.max(0) as u32,
                    prepared.expanded.width.max(0) as u32,
                    prepared.expanded.height.max(0) as u32,
                );
                pass.draw(0..4, 0..1);
            }
            // vertical pass replaces the backdrop texels mixed by clip coverage (blend:
            // None): the destination currently holds exactly the snapshot texel, and a
            // convex mix of premultiplied pixels stays premultiplied
            let pass = cx.pass();
            pass.set_pipeline(&self.vertical);
            pass.set_bind_group(1, &prepared.params, &[]);
            pass.set_bind_group(2, &prepared.vertical_textures, &[]);
            pass.draw(0..4, 0..1);
        }
    }

    fn reads(&self, radius: &u32, bounds: PhysicalRect) -> Option<PhysicalRect> {
        Some(expanded_rect(bounds, *radius))
    }
}

#[cfg(test)]
mod test {
    use blit::Paint;
    use blit_gui::blur::BackdropBlur;

    use super::expanded_rect;
    use crate::Renderer;

    fn renderer() -> (wgpu::Device, wgpu::Queue, Renderer) {
        let (device, queue) = wgpu::Device::noop(&Default::default());
        let text = blit_text_parley::Backend::new(blit_text_parley::parley::FontContext {
            collection: blit_text_parley::parley::fontique::Collection::new(
                blit_text_parley::parley::fontique::CollectionOptions {
                    shared: false,
                    system_fonts: false,
                },
            ),
            source_cache: Default::default(),
        });
        let renderer = Renderer::new(
            device.clone(),
            queue.clone(),
            wgpu::TextureFormat::Rgba8Unorm,
            Box::new(text),
            crate::RendererConfig::default(),
        );
        (device, queue, renderer)
    }

    fn target(device: &wgpu::Device, size: u32) -> wgpu::Texture {
        device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: size,
                height: size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    }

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
        let (device, _, mut renderer) = renderer();
        let target = target(&device, 8);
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
        let (device, _, mut renderer) = renderer();
        let target = target(&device, 512);
        renderer.paint(blit::LogicalRect::new(0.0, 0.0, 8.0, 8.0), &BackdropBlur::new(9999.0));
        renderer.render(&target);
        assert_eq!(renderer.batch_count(), 1);
    }
}
