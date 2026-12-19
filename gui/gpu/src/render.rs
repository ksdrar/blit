use std::{any::TypeId, ops::Range, ptr::NonNull};

use blit::{FrameStore, LogicalRect, PhysicalRect};
use blit_gui::display_list::{Compare, DisplayList};

use crate::{
    Batch, Effects, Renderer,
    pipeline::{CaptureRecord, EffectSource, Snapshot},
    timestamp::ActivePass,
};

/// the maximum number of retained snapshot slots
///
/// slots are app-coordinated and global to one renderer: each slot retains a snapshot
/// texture, so the count is capped rather than growing without bound
pub const MAX_SNAPSHOTS: u32 = 8;

/// a validated retained-snapshot slot
///
/// values must be below MAX_SNAPSHOTS; construct one with SnapshotSlot::new.
/// slots are global to the renderer, so independent custom renderers must coordinate
/// allocation across themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SnapshotSlot(u32);

impl SnapshotSlot {
    /// returns a slot in 0..MAX_SNAPSHOTS, or None outside that range
    pub fn new(slot: u32) -> Option<Self> {
        (slot < MAX_SNAPSHOTS).then_some(Self(slot))
    }

    /// raw slot index
    pub fn get(self) -> u32 {
        self.0
    }
}

/// a framebuffer region to retain for sampling later in the same frame
///
/// the region is intersected with the framebuffer; an empty region captures nothing.
/// retained pixels are in the output format (linear, premultiplied) in an area-sized
/// texture. see SnapshotRef for the texture coordinate mapping and premultiplied-alpha
/// compositing conventions
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capture {
    area: PhysicalRect,
    slot: SnapshotSlot,
}

impl Capture {
    /// creates a capture request for area in slot
    pub fn new(area: PhysicalRect, slot: SnapshotSlot) -> Self {
        Self { area, slot }
    }

    /// framebuffer region to retain
    pub fn area(self) -> PhysicalRect {
        self.area
    }

    /// retained slot
    pub fn slot(self) -> SnapshotSlot {
        self.slot
    }
}

/// a retained snapshot view and the region valid in it
///
/// snapshot slots store only the captured area. to sample framebuffer pixel p in area,
/// use textureLoad(view, vec2<i32>(p - area.xy + texel_origin), 0); texel_origin is zero
/// for area-sized slot textures and nonzero when the view is a shared atlas
#[derive(Clone, Copy, Debug)]
pub struct SnapshotRef<'a> {
    /// retained snapshot texture view
    pub view: &'a wgpu::TextureView,
    /// framebuffer region valid in the view
    pub area: PhysicalRect,
    /// texel coordinate in view corresponding to area's top-left
    pub texel_origin: [u32; 2],
    /// increments whenever the slot texture is recreated; key persistent bind groups by
    /// this value and rebuild them when it changes
    pub generation: u64,
}

/// a framebuffer read region copied for the current command
///
/// the view is region-sized and contains the pixels of [`Self::area`] in the
/// output format, linear and premultiplied. sample framebuffer pixel `p` at
/// `textureLoad(view, vec2<i32>(p - area.xy), 0)`. bind groups that cache this
/// view must be rebuilt whenever `generation` changes.
#[derive(Clone, Copy, Debug)]
pub struct SourceRef<'a> {
    /// region-sized ephemeral framebuffer pixels for the current command
    pub view: &'a wgpu::TextureView,
    /// framebuffer region copied into the view
    pub area: PhysicalRect,
    /// increments whenever the source texture is recreated
    pub generation: u64,
}

/// prepares GPU resources and encodes ordered drawing commands
pub trait Render: Sized + 'static {
    type Input: Compare;
    type Prepared: 'static;

    /// creates persistent resources for this renderer
    fn new(context: &PrepareContext<'_>) -> Self;

    /// prepares before encoding any draws using distinct storage for each command's uploads
    /// returns None when culled or lowered into native batches
    fn prepare(&mut self, input: &Self::Input, context: &mut PrepareContext<'_>) -> Option<Self::Prepared>;

    /// draws adjacent prepared inputs in painter order with a shared clip
    /// each prepared input retains its own geometry within the batch bounds
    /// framebuffer readers are drawn individually
    fn render(&mut self, prepared: &[Self::Prepared], context: &mut RenderContext<'_>);

    /// uploads accumulated resources after all commands have been prepared
    fn upload(&mut self, _: &wgpu::Device, _: &wgpu::Queue) {}

    /// declares framebuffer pixels read ephemerally before this command draws and
    /// prevents batching
    ///
    /// use this for framebuffer reads that only this command needs: the pixels are copied
    /// into a region-sized source texture immediately before the command draws and are
    /// sampled through PrepareContext::source_ref. requests with the same dimensions may
    /// share a texture, so another command in the frame can overwrite it after this command
    /// has drawn. use capture() instead when the copy must remain valid for later commands
    fn reads(&self, _: &Self::Input, _: PhysicalRect) -> Option<PhysicalRect> {
        None
    }

    /// declares a framebuffer region to retain in a snapshot slot for sampling later in
    /// the frame, independent of reads() and of other renderers' reads() calls
    ///
    /// the copy happens at this command's position in display-list order, before the
    /// command draws, and is recorded whether or not prepare returns a draw (a
    /// capture-only command may return None from prepare), provided the declaring command
    /// is visible after screen and rectangular clip clipping; rounded clip coverage does
    /// not suppress the copy. an empty or off-screen region captures nothing and does not
    /// disturb the slot's previous contents. the slot stays valid until it is captured
    /// again or the frame ends; sampling a slot in the same call that captures it sees the
    /// new copy (the framebuffer as of before this command drew)
    fn capture(&self, _: &Self::Input, _: PhysicalRect) -> Option<Capture> {
        None
    }

    fn finish_frame(&mut self) {}

    /// releases cached resources that have been idle for more than `idle_frames`
    fn prune(&mut self, _frame: u64, _idle_frames: u32) {}

    /// drops transient GPU resources, for example while a surface is suspended
    fn release(&mut self) {}
}

/// resource preparation before any frame commands are submitted
pub struct PrepareContext<'a> {
    pub scale: f32,
    /// logical layout area of the recorded command
    pub area: LogicalRect,
    /// visible physical output after screen and rectangular ancestor clipping
    pub bounds: PhysicalRect,
    pub clip: u32,
    pub size: [u32; 2],
    pub(super) renderer: &'a mut Renderer,
    pub(super) list: &'a DisplayList,
    pub(super) reads: Option<PhysicalRect>,
    pub(super) source: Option<usize>,
}

impl PrepareContext<'_> {
    pub fn device(&self) -> &wgpu::Device {
        &self.renderer.device
    }
    pub fn queue(&self) -> &wgpu::Queue {
        &self.renderer.queue
    }
    pub fn format(&self) -> wgpu::TextureFormat {
        self.renderer.format
    }
    pub fn layout(&self) -> &wgpu::BindGroupLayout {
        &self.renderer.bind_group_layout
    }
    pub fn store(&self) -> &FrameStore {
        self.list.store()
    }
    /// region-sized framebuffer pixels declared by `reads`, copied immediately before
    /// this command draws
    ///
    /// the view only covers this command's declared read region; use `area` to map
    /// framebuffer coordinates and `generation` to detect a recreated texture. the
    /// pixels of other commands in the same frame may overwrite the same texture after
    /// this command has drawn.
    pub fn source_ref(&self) -> Option<SourceRef<'_>> {
        let source = self.renderer.sources.get(self.source?)?;
        Some(SourceRef {
            view: &source.source,
            area: self.reads?,
            generation: source.generation,
        })
    }

    /// renderer frame counter for resource retention bookkeeping
    pub fn frame(&self) -> u64 {
        self.renderer.frame
    }
    /// retained snapshot view and the region recorded into it this frame, if a capture
    /// for the slot was already recorded earlier in display-list order
    ///
    /// bind groups made from the view should live in Prepared state, or if cached in
    /// persistent renderer state must be keyed on SnapshotRef::generation and rebuilt when
    /// the slot texture is recreated after a capture-extent change, idle release, or resize.
    /// snapshot textures are kept for `RendererConfig::snapshot_idle_frames` frames without use.
    /// pixels are linear premultiplied output-format texels in an area-sized texture; see
    /// SnapshotRef for sampling coordinates. use RenderContext::executed_snapshot for the
    /// capture that actually executed at a consumer's position in display-list order
    pub fn recorded_snapshot(&self, slot: SnapshotSlot) -> Option<SnapshotRef<'_>> {
        let snapshot = self.renderer.snapshots.get(slot.get() as usize)?.as_ref()?;
        Some(SnapshotRef {
            view: &snapshot.view,
            area: snapshot.valid_area?,
            texel_origin: [0, 0],
            generation: snapshot.generation,
        })
    }
    /// bind group layout for sampling one snapshot or image texture with textureLoad
    ///
    /// the layout has one non-filterable texture binding (binding 0); renderers that
    /// combine multiple textures must create their own layout
    pub fn texture_layout(&self) -> &wgpu::BindGroupLayout {
        &self.renderer.texture_bind_group_layout
    }
    /// creates the one-texture bind group expected by texture_layout
    pub fn texture_bind_group(&self, view: &wgpu::TextureView) -> wgpu::BindGroup {
        self.renderer.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("blit gpu texture"),
            layout: &self.renderer.texture_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            }],
        })
    }
}

/// drawing facilities for a recorded input
pub struct DrawContext<'a> {
    pub scale: f32,
    pub area: LogicalRect,
    pub bounds: PhysicalRect,
    pub clip: u32,
    pub size: [u32; 2],
    pub(crate) renderer: &'a mut Renderer,
    pub(crate) list: &'a DisplayList,
}

impl DrawContext<'_> {
    /// prepares and queues this input using a persistent renderer
    pub fn render<R: Render>(&mut self, input: &R::Input) {
        let bounds = self.bounds;
        let screen = PhysicalRect::new(0, 0, self.size[0] as i32, self.size[1] as i32);
        let mut context = PrepareContext {
            scale: self.scale,
            area: self.area,
            bounds,
            clip: self.clip,
            size: self.size,
            list: self.list,
            renderer: self.renderer,
            reads: None,
            source: None,
        };
        let kind = TypeId::of::<R>();
        let index = context
            .renderer
            .renderers
            .iter()
            .position(|renderer| renderer.kind == kind)
            .unwrap_or_else(|| {
                let value = R::new(&context);
                context.renderer.renderers.push(ErasedRenderer::new(value));
                context.renderer.renderers.len() - 1
            });
        let renderer = context.renderer.renderers[index].value;
        // safety: lookup selects the entry created for R
        let state = unsafe { renderer.cast::<State<R>>().as_mut() };
        context.reads = state.value.reads(input, bounds).and_then(|area| {
            let area = area.intersection(screen)?;
            (area.width > 0 && area.height > 0).then_some(area)
        });
        let capture = state.value.capture(input, bounds).and_then(|capture| {
            let area = capture.area.intersection(screen).unwrap_or_default();
            (area.width > 0 && area.height > 0).then_some(Capture {
                area,
                slot: capture.slot,
            })
        });
        if let Some(reads) = context.reads {
            let source = context
                .renderer
                .source_texture([reads.width as u32, reads.height as u32]);
            context.source = Some(source);
        }
        if let Some(capture) = capture {
            // record the copy at this command's display-list position, before its draw
            // (and whether prepare below produces one): the slot is frame-sized and
            // allocated now so prepare can already bind its view
            let area = capture.area;
            let (texture, view, generation) = {
                let snapshot = context
                    .renderer
                    .snapshot_texture(capture.slot, [area.width as u32, area.height as u32]);
                snapshot.valid_area = Some(area);
                (snapshot.texture.clone(), snapshot.view.clone(), snapshot.generation)
            };
            let capture_index = context.renderer.frame_captures.len();
            context.renderer.frame_captures.push(CaptureRecord {
                texture,
                view,
                area,
                texel_origin: [0, 0],
                generation,
            });
            context.renderer.batches.push(Batch::Capture {
                slot: capture.slot,
                area,
                capture: capture_index,
            });
            context.renderer.uses_effects = true;
        }
        if let Some(value) = state.value.prepare(input, &mut context) {
            if let Some(source) = context.source {
                context.renderer.sources[source].last_used = context.renderer.frame;
            }
            let start = state.prepared.len();
            state.prepared.push(value);
            let previous = context.renderer.batches.last().and_then(|batch| match batch {
                Batch::Custom(index) => context.renderer.calls.get_mut(*index),
                _ => None,
            });
            if let Some(previous) = previous
                && context.reads.is_none()
                && capture.is_none()
                && previous.reads.is_none()
                && previous.renderer == index
                && previous.clip == context.clip
                && previous.range.end == start
            {
                previous.range.end += 1;
                previous.bounds = previous.bounds.union(bounds);
            } else {
                if context.reads.is_some() {
                    context.renderer.uses_effects = true;
                }
                let call = context.renderer.calls.len();
                context.renderer.calls.push(Call {
                    renderer: index,
                    range: start..start + 1,
                    bounds,
                    clip: context.clip,
                    reads: context.reads,
                    source: context.source,
                });
                context.renderer.batches.push(Batch::Custom(call));
            }
        }
    }

    pub fn store(&self) -> &FrameStore {
        self.list.store()
    }
}

/// coordinates the active output pass and effect encoder
pub struct RenderContext<'a> {
    /// union scissor for the batch and each prepared input must respect its own bounds
    pub bounds: PhysicalRect,
    pub clip: u32,
    pub size: [u32; 2],
    // the active pass must drop before its encoder
    pub(super) pass: Option<wgpu::RenderPass<'static>>,
    pub(super) encoder: wgpu::CommandEncoder,
    pub(super) view: &'a wgpu::TextureView,
    pub(super) binding: &'a wgpu::BindGroup,
    pub(super) timestamps: Option<ActivePass>,
    pub(super) captures: &'a [CaptureRecord],
    // capture record index most recently executed per slot in this frame
    pub(super) executed: [Option<usize>; MAX_SNAPSHOTS as usize],
}

impl RenderContext<'_> {
    /// resumes output with shared bindings and the commands' rectangular bounds
    /// shaders apply rounded coverage with SHADER and the clip recorded during preparation
    /// the static lifetime is wgpu encoder tracking and does not extend borrowed user data
    pub fn pass(&mut self) -> &mut wgpu::RenderPass<'static> {
        let pass = self.pass.get_or_insert_with(|| {
            let timestamp_writes = self.timestamps.as_mut().and_then(ActivePass::next);
            self.encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("blit gpu output"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: self.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    timestamp_writes,
                    ..Default::default()
                })
                .forget_lifetime()
        });
        pass.set_bind_group(0, self.binding, &[]);
        pass.set_viewport(0.0, 0.0, self.size[0] as f32, self.size[1] as f32, 0.0, 1.0);
        pass.set_scissor_rect(
            self.bounds.x as u32,
            self.bounds.y as u32,
            self.bounds.width as u32,
            self.bounds.height as u32,
        );
        pass
    }

    /// ends output before encoding copies or additional passes
    pub fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.pass = None;
        &mut self.encoder
    }

    /// retained snapshot view and area for the capture that most recently executed for
    /// this slot at this point in display-list order. unlike PrepareContext::recorded_snapshot
    /// this preserves the exact texture, area, and generation of that capture even if the
    /// slot was recaptured with a different extent later in the frame
    pub fn executed_snapshot(&self, slot: SnapshotSlot) -> Option<SnapshotRef<'_>> {
        let capture = self.executed.get(slot.get() as usize).copied().flatten()?;
        let record = self.captures.get(capture)?;
        Some(SnapshotRef {
            view: &record.view,
            area: record.area,
            texel_origin: record.texel_origin,
            generation: record.generation,
        })
    }
}

pub(crate) struct Call {
    pub renderer: usize,
    pub range: Range<usize>,
    pub bounds: PhysicalRect,
    pub clip: u32,
    pub reads: Option<PhysicalRect>,
    pub source: Option<usize>,
}

pub(crate) struct State<R>
where
    R: Render,
{
    pub value: R,
    pub prepared: Vec<R::Prepared>,
}

pub(crate) struct ErasedRenderer {
    pub kind: TypeId,
    pub value: NonNull<()>,
    pub finish: fn(NonNull<()>),
    pub upload: fn(NonNull<()>, &wgpu::Device, &wgpu::Queue),
    pub render: fn(NonNull<()>, Range<usize>, &mut RenderContext<'_>),
    pub prune: fn(NonNull<()>, u64, u32),
    pub release: fn(NonNull<()>),
    drop: fn(NonNull<()>),
}

impl ErasedRenderer {
    pub(crate) fn new<R>(renderer: R) -> Self
    where
        R: Render,
    {
        Self {
            kind: TypeId::of::<R>(),
            value: NonNull::from(Box::leak(Box::new(State::<R> {
                value: renderer,
                prepared: Vec::new(),
            })))
            .cast(),
            finish: |value| {
                // safety: registration pairs this callback with its typed state
                let state = unsafe { value.cast::<State<R>>().as_mut() };
                state.prepared.clear();
                state.value.finish_frame();
            },
            upload: |value, device, queue| {
                // safety: registration pairs this callback with its typed state
                unsafe { value.cast::<State<R>>().as_mut() }.value.upload(device, queue);
            },
            render: |value, range, context| {
                // safety: registration pairs this callback with its typed state
                let state = unsafe { value.cast::<State<R>>().as_mut() };
                state.value.render(&state.prepared[range], context);
            },
            prune: |value, frame, idle| {
                // safety: registration pairs this callback with its typed state
                let state = unsafe { value.cast::<State<R>>().as_mut() };
                state.value.prune(frame, idle);
            },
            release: |value| {
                // safety: registration pairs this callback with its typed state
                let state = unsafe { value.cast::<State<R>>().as_mut() };
                state.prepared.clear();
                state.value.release();
            },
            drop: |value| {
                // safety: new transfers ownership of one boxed state
                unsafe { drop(Box::from_raw(value.cast::<State<R>>().as_ptr())) };
            },
        }
    }
}

impl Drop for ErasedRenderer {
    fn drop(&mut self) {
        (self.drop)(self.value);
    }
}
fn create_present_pipeline(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    texture_layout: &wgpu::BindGroupLayout,
) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::include_wgsl!("present.wgsl"));
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("blit gpu present"),
        bind_group_layouts: &[Some(texture_layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("blit gpu present"),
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
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fragment"),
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
}

impl Renderer {
    /// returns the retained snapshot texture for a slot at the captured region extent,
    /// allocating or recreating it when the extent changed since the last capture
    pub(super) fn snapshot_texture(&mut self, slot: SnapshotSlot, size: [u32; 2]) -> &mut Snapshot {
        let index = slot.get() as usize;
        if self.snapshots.len() <= index {
            self.snapshots.resize_with(index + 1, || None);
        }
        let extent = wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        };
        let needs_texture = self
            .snapshots
            .get(index)
            .and_then(|snapshot| snapshot.as_ref())
            .is_none_or(|snapshot| snapshot.texture.size() != extent);
        if needs_texture {
            if let Some(released) = self.snapshots.get_mut(index).and_then(Option::take) {
                self.snapshot_bytes = self.snapshot_bytes.saturating_sub(released.bytes);
            }
            let bytes =
                u64::from(size[0]) * u64::from(size[1]) * u64::from(self.format.block_copy_size(None).unwrap_or(4));
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("blit gpu retained snapshot"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&Default::default());
            self.snapshot_generation = self.snapshot_generation.wrapping_add(1);
            self.snapshot_bytes = self.snapshot_bytes.saturating_add(bytes);
            self.snapshots[index] = Some(Snapshot {
                texture,
                view,
                valid_area: None,
                bytes,
                last_used: self.frame,
                generation: self.snapshot_generation,
            });
        } else if let Some(snapshot) = self.snapshots[index].as_mut() {
            snapshot.last_used = self.frame;
        }
        self.snapshots[index].as_mut().unwrap()
    }

    pub(super) fn source_texture(&mut self, size: [u32; 2]) -> usize {
        if let Some(index) = self.sources.iter().position(|source| source.size == size) {
            return index;
        }
        let extent = wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("blit gpu source"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.format,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let source = texture.create_view(&Default::default());
        self.source_generation = self.source_generation.wrapping_add(1);
        self.sources.push(EffectSource {
            texture,
            source,
            size,
            last_used: self.frame,
            generation: self.source_generation,
        });
        self.sources.len() - 1
    }

    pub(super) fn effects(&mut self, size: [u32; 2]) -> &Effects {
        let extent = wgpu::Extent3d {
            width: size[0],
            height: size[1],
            depth_or_array_layers: 1,
        };
        if self
            .effects
            .as_ref()
            .is_none_or(|cached| cached.target.size() != extent)
        {
            let pipeline = self.effects.as_ref().and_then(|cached| cached.pipeline.clone());
            let target = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("blit gpu effect target"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::COPY_SRC
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = target.create_view(&Default::default());
            self.effects = Some(Effects {
                target,
                view,
                binding: None,
                pipeline,
                last_used: self.frame,
            });
        } else if let Some(effects) = self.effects.as_mut() {
            effects.last_used = self.frame;
        }
        self.effects.as_ref().unwrap()
    }

    pub(super) fn present_resources(&mut self) {
        if self.effects.is_none() {
            return;
        }
        let layout = self.texture_bind_group_layout.clone();
        let format = self.format;
        let device = self.device.clone();
        if self.effects.as_ref().is_some_and(|effect| effect.pipeline.is_none()) {
            let pipeline = create_present_pipeline(&device, format, &layout);
            if let Some(effect) = self.effects.as_mut() {
                effect.pipeline = Some(pipeline);
            }
        }
        let effect = self.effects.as_mut().unwrap();
        if effect.binding.is_none() {
            effect.binding = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("blit gpu present"),
                layout: &layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&effect.view),
                }],
            }));
        }
    }

    pub(super) fn prune_retained(&mut self) {
        let frame = self.frame;
        let idle = u64::from(self.snapshot_idle_frames);
        for index in 0..self.snapshots.len() {
            let release = self.snapshots[index]
                .as_ref()
                .is_some_and(|snapshot| frame.saturating_sub(snapshot.last_used) > idle);
            if release && let Some(released) = self.snapshots[index].take() {
                self.snapshot_bytes = self.snapshot_bytes.saturating_sub(released.bytes);
            }
        }
        if let Some(budget) = self.snapshot_memory_bytes
            && self.snapshot_bytes > budget
        {
            let mut idle_slots = self
                .snapshots
                .iter()
                .enumerate()
                .filter_map(|(index, snapshot)| {
                    let snapshot = snapshot.as_ref()?;
                    (snapshot.last_used != frame).then_some((snapshot.last_used, index))
                })
                .collect::<Vec<_>>();
            idle_slots.sort_unstable_by_key(|&(last_used, _)| last_used);
            for (_, index) in idle_slots {
                if self.snapshot_bytes <= budget {
                    break;
                }
                if let Some(released) = self.snapshots[index].take() {
                    self.snapshot_bytes = self.snapshot_bytes.saturating_sub(released.bytes);
                }
            }
        }
        self.sources
            .retain(|source| frame.saturating_sub(source.last_used) <= idle);
        // a frame that uses many distinct read extents must not grow the pool without bound
        const SOURCE_CACHE_LIMIT: usize = 8;
        if self.sources.len() > SOURCE_CACHE_LIMIT {
            let remove_count = self.sources.len() - SOURCE_CACHE_LIMIT;
            let mut oldest = self
                .sources
                .iter()
                .enumerate()
                .map(|(index, source)| (source.last_used, index))
                .collect::<Vec<_>>();
            oldest.sort_unstable_by_key(|&(last_used, index)| (last_used, index));
            let mut remove = oldest
                .iter()
                .take(remove_count)
                .map(|&(_, index)| index)
                .collect::<Vec<_>>();
            remove.sort_unstable();
            for index in remove.into_iter().rev() {
                self.sources.remove(index);
            }
        }
        if self
            .effects
            .as_ref()
            .is_some_and(|effect| frame.saturating_sub(effect.last_used) > idle)
        {
            self.effects = None;
        }
        for renderer in &self.renderers {
            (renderer.prune)(renderer.value, frame, self.snapshot_idle_frames);
        }
    }
}

pub(crate) type Replay = fn(usize, &mut DrawContext<'_>);

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn snapshot_texture_recreates_on_resize_and_resets_validity() {
        let (_, mut renderer) = crate::test::noop_renderer();
        let snapshot = renderer.snapshot_texture(SnapshotSlot::new(3).unwrap(), [8, 8]);
        snapshot.valid_area = Some(PhysicalRect::new(0, 0, 8, 8));
        assert_eq!(snapshot.texture.size().width, 8);
        // sparse slots stay unallocated
        assert_eq!(renderer.snapshots.len(), 4);
        assert!(renderer.snapshots[1].is_none());
        let snapshot = renderer.snapshot_texture(SnapshotSlot::new(3).unwrap(), [16, 16]);
        assert_eq!(snapshot.texture.size().width, 16);
        assert_eq!(snapshot.valid_area, None);
    }

    #[test]
    fn snapshot_slot_cap_is_unrepresentable() {
        assert!(SnapshotSlot::new(MAX_SNAPSHOTS).is_none());
        assert_eq!(SnapshotSlot::new(MAX_SNAPSHOTS - 1).unwrap().get(), MAX_SNAPSHOTS - 1);
    }

    #[test]
    fn effect_resources_allocate_lazily_and_prune() {
        let (_, mut renderer) = crate::test::noop_renderer();
        assert!(renderer.effects.is_none());
        assert!(renderer.sources.is_empty());
        let first = renderer.source_texture([8, 8]);
        assert_eq!(renderer.sources[first].texture.size().width, 8);
        let generation = renderer.sources[first].generation;
        // reusing the same extent keeps the texture and generation
        assert_eq!(renderer.source_texture([8, 8]), first);
        assert_eq!(renderer.sources[first].generation, generation);
        assert!(renderer.effects.is_none());
        assert_eq!(renderer.effects([8, 8]).target.size().width, 8);
        assert!(renderer.effects.as_ref().unwrap().binding.is_none());
        assert!(renderer.effects.as_ref().unwrap().pipeline.is_none());
        renderer.present_resources();
        assert!(renderer.effects.as_ref().unwrap().binding.is_some());
        assert!(renderer.effects.as_ref().unwrap().pipeline.is_some());
        renderer.snapshot_idle_frames = 1;
        renderer.frame = 3;
        renderer.prune_retained();
        assert!(renderer.effects.is_none());
        assert!(renderer.sources.is_empty());
        // recreated after pruning gets a fresh generation
        let recreated = renderer.source_texture([8, 8]);
        assert_eq!(recreated, 0);
        assert!(renderer.sources[recreated].generation > generation);
    }

    #[test]
    fn source_cache_is_bounded() {
        let (_, mut renderer) = crate::test::noop_renderer();
        for size in 1..=12 {
            renderer.source_texture([size, 1]);
        }
        renderer.prune_retained();
        assert_eq!(renderer.sources.len(), 8);
        assert!(renderer.sources.iter().all(|source| source.size[0] > 4));
    }

    #[test]
    fn snapshot_slots_prune_idle_and_memory_budget() {
        let (_, mut renderer) = crate::test::noop_renderer();
        renderer.snapshot_idle_frames = 2;
        renderer.frame = 10;
        let slot0 = SnapshotSlot::new(0).unwrap();
        let slot1 = SnapshotSlot::new(1).unwrap();
        let first = renderer.snapshot_texture(slot0, [8, 8]);
        first.valid_area = Some(PhysicalRect::new(0, 0, 8, 8));
        let bytes = renderer.snapshot_bytes;
        assert_eq!(bytes, 8 * 8 * 4);
        let generation0 = renderer.snapshots[0].as_ref().unwrap().generation;
        let generation1 = renderer.snapshot_texture(slot1, [8, 8]).generation;
        assert_eq!(renderer.snapshot_bytes, bytes * 2);
        renderer.frame = 12;
        let _ = renderer.snapshot_texture(slot0, [8, 8]);
        assert_eq!(renderer.snapshots[0].as_ref().unwrap().generation, generation0);
        renderer.prune_retained();
        assert!(renderer.snapshots[1].as_ref().is_some());
        renderer.frame = 13;
        renderer.prune_retained();
        assert!(renderer.snapshots[1].is_none());
        assert!(renderer.snapshots[0].is_some());
        assert_eq!(renderer.snapshot_bytes, bytes);
        let regenerated = renderer.snapshot_texture(slot1, [8, 8]).generation;
        assert!(regenerated > generation1);
        assert_eq!(renderer.snapshot_bytes, bytes * 2);
        renderer.snapshot_memory_bytes = Some(bytes);
        renderer.frame = 14;
        let _ = renderer.snapshot_texture(slot1, [8, 8]);
        renderer.prune_retained();
        assert!(renderer.snapshots[0].is_none());
        assert!(renderer.snapshots[1].is_some());
        assert_eq!(renderer.snapshot_bytes, bytes);
        assert_eq!(renderer.snapshots[1].as_ref().unwrap().generation, regenerated);
    }
}
