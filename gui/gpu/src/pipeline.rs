use blit::PhysicalRect;
use blit_gui::{
    color::Color,
    image::{ImageHandle, ImageId, ImageTiling},
    style::BorderRadius,
};
use bytemuck::{Pod, Zeroable};

use crate::{Renderer, render::SnapshotSlot};

pub const INITIAL_INSTANCES: u64 = 256;
pub const INITIAL_GLYPHS: u64 = 256;
pub const INITIAL_DRAWS: u64 = 256;
pub const INITIAL_MESH_DATA: u64 = 256;
pub const INITIAL_CLIPS: u64 = 64;
pub const INITIAL_STOPS: u64 = 64;
pub const FIXED_SHIFT: u32 = 16;
pub const OUTSET_SHADOW: u32 = 1;
pub const INSET_SHADOW: u32 = 2;
pub const DRAW_TEXT: u32 = 1 << 31;
pub const DRAW_MESH: u32 = 1 << 30;

impl Renderer {
    pub(super) fn push_instances(&mut self, start: u32, pipeline: Pipeline) {
        let end = self.instances.len() as u32;
        if start == end {
            return;
        }
        if matches!(pipeline, Pipeline::Content(_)) {
            for index in start..end {
                push_draw(&mut self.draws, &mut self.batches, pipeline, index);
            }
        } else if let Some(Batch::Draw {
            pipeline: previous,
            end: last,
            ..
        }) = self.batches.last_mut()
            && *previous == pipeline
        {
            *last = end;
        } else {
            self.batches.push(Batch::Draw { pipeline, start, end });
        }
    }

    pub(super) fn push_mesh_primitive(&mut self, vertices: [u32; 4]) {
        assert!(self.mesh_data.len() < DRAW_MESH as usize, "too much GPU mesh data");
        let index = self.mesh_data.len() as u32;
        self.mesh_data.push(MeshData(vertices));
        push_draw(
            &mut self.draws,
            &mut self.batches,
            Pipeline::Content(None),
            DRAW_MESH | index,
        );
    }
}

pub fn push_draw(draws: &mut Vec<u32>, batches: &mut Vec<Batch>, pipeline: Pipeline, draw: u32) {
    let start = draws.len() as u32;
    draws.push(draw);
    let end = draws.len() as u32;
    if let Some(Batch::Draw {
        pipeline: previous,
        end: last,
        ..
    }) = batches.last_mut()
        && let (Pipeline::Content(current), Pipeline::Content(texture)) = (previous, pipeline)
        && (current.is_none() || texture.is_none() || *current == texture)
    {
        if current.is_none() {
            *current = texture;
        }
        *last = end;
        return;
    }
    batches.push(Batch::Draw { pipeline, start, end });
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct Frame {
    pub transform: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct Instance {
    pub shape: [f32; 4],
    pub draw: [f32; 4],
    pub radii: [f32; 4],
    pub inner_color: [f32; 4],
    pub border_color: [f32; 4],
    pub params: [f32; 4],
    pub data: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct GlyphInstance {
    pub draw: [f32; 4],
    pub atlas: [u32; 2],
    pub color: u32,
    pub clip: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct MeshData(pub [u32; 4]);

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct Clip {
    pub rect: [f32; 4],
    pub radii: [f32; 4],
    pub data: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct GradientStop {
    pub color: [f32; 4],
    pub position: f32,
    // linear step or conic center
    pub x: f32,
    pub y: f32,
    pub end: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pipeline {
    Clear,
    Content(Option<usize>),
    Image(ImageId),
}

pub struct Effects {
    pub target: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub binding: Option<wgpu::BindGroup>,
    pub pipeline: Option<wgpu::RenderPipeline>,
    pub last_used: u64,
}

pub struct EffectSource {
    pub texture: wgpu::Texture,
    pub source: wgpu::TextureView,
    pub size: [u32; 2],
    pub last_used: u64,
    pub generation: u64,
}

pub enum Batch {
    Draw {
        pipeline: Pipeline,
        start: u32,
        end: u32,
    },
    Custom(usize),
    /// copies a framebuffer region into a retained snapshot slot at this display-list position
    Capture {
        slot: SnapshotSlot,
        area: crate::PhysicalRect,
        capture: usize,
    },
}

/// a retained framebuffer snapshot: area-sized texture in the output format plus the
/// region captured into it during the current frame (reset each frame)
pub struct Snapshot {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub valid_area: Option<crate::PhysicalRect>,
    pub bytes: u64,
    pub last_used: u64,
    pub generation: u64,
}

/// stable per-capture snapshot handle for the execution pass, preserving the exact
/// texture and region from a capture even if its slot is recaptured later in the frame
pub struct CaptureRecord {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub area: crate::PhysicalRect,
    pub texel_origin: [u32; 2],
    pub generation: u64,
}

pub struct StoredImage {
    pub handle: ImageHandle,
    pub filter_bind_group: wgpu::BindGroup,
    pub mask_color: Option<Color>,
    pub luma: bool,
    pub format: wgpu::TextureFormat,
    pub texture_origin: [u32; 2],
}

pub fn image_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    view: &wgpu::TextureView,
    samplers: &[wgpu::Sampler; 4],
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("blit gpu image"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&samplers[0]),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(&samplers[1]),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::Sampler(&samplers[2]),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::Sampler(&samplers[3]),
            },
        ],
    })
}

pub(crate) const SHRINK_IDLE_FRAMES: u32 = 60;

fn buffer_limit(device: &wgpu::Device, usage: wgpu::BufferUsages) -> u64 {
    let limits = device.limits();
    if usage.contains(wgpu::BufferUsages::STORAGE) {
        limits.max_buffer_size.min(limits.max_storage_buffer_binding_size)
    } else {
        limits.max_buffer_size
    }
}

pub fn grow_buffer<T>(device: &wgpu::Device, buffer: &mut wgpu::Buffer, items: &[T], label: &str) {
    let item_size = size_of::<T>() as u64;
    let required_size = (items.len() as u64)
        .checked_mul(item_size)
        .expect("GPU frame data is too large");
    if required_size <= buffer.size() {
        return;
    }
    let usage = buffer.usage();
    let limit = buffer_limit(device, usage);
    assert!(required_size <= limit, "GPU frame data exceeds device limits");
    let size = (items.len() as u64)
        .next_power_of_two()
        .saturating_mul(item_size)
        .min(limit);
    *buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage,
        mapped_at_creation: false,
    });
}

/// keeps a frame buffer near its large historical size for a while before shrinking back down
#[derive(Default)]
pub(crate) struct BufferShrink {
    idle: u32,
}

impl BufferShrink {
    /// grows when needed and shrinks after sustained low utilization; returns true if replaced
    pub(crate) fn update<T>(
        &mut self,
        device: &wgpu::Device,
        buffer: &mut wgpu::Buffer,
        items: &[T],
        min_items: u64,
        label: &str,
    ) -> bool {
        let item_size = size_of::<T>() as u64;
        let required_size = (items.len() as u64)
            .checked_mul(item_size)
            .expect("GPU frame data is too large");
        let capacity = buffer.size();
        if required_size > capacity {
            grow_buffer(device, buffer, items, label);
            self.idle = 0;
            return true;
        }
        if required_size <= capacity / 4 {
            self.idle = self.idle.saturating_add(1);
        } else {
            self.idle = 0;
        }
        if self.idle < SHRINK_IDLE_FRAMES {
            return false;
        }
        let min_size = min_items.saturating_mul(item_size);
        let target_items = (items.len() as u64).max(1).next_power_of_two().max(min_items);
        let target_size = target_items.saturating_mul(item_size).min(capacity).max(min_size);
        let limit = buffer_limit(device, buffer.usage());
        if target_size >= capacity || target_size.saturating_mul(2) > capacity || target_size > limit {
            self.idle = 0;
            return false;
        }
        *buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size: target_size,
            usage: buffer.usage(),
            mapped_at_creation: false,
        });
        self.idle = 0;
        true
    }
}

pub fn data_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    frame: &wgpu::Buffer,
    instances: &wgpu::Buffer,
    clips: &wgpu::Buffer,
    stops: &wgpu::Buffer,
    glyphs: &wgpu::Buffer,
    mesh: &wgpu::Buffer,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("blit gpu data"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: frame.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: instances.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: clips.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: stops.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: glyphs.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 5,
                resource: mesh.as_entire_binding(),
            },
        ],
    })
}

pub fn physical_rect(rect: PhysicalRect) -> [f32; 4] {
    [rect.x as f32, rect.y as f32, rect.width as f32, rect.height as f32]
}

pub fn physical_radii(radius: BorderRadius, scale: f32, width: i32, height: i32) -> [f32; 4] {
    let mut radii = [
        (radius.top_left * scale).round().max(0.0) as i32 as f32,
        (radius.top_right * scale).round().max(0.0) as i32 as f32,
        (radius.bottom_right * scale).round().max(0.0) as i32 as f32,
        (radius.bottom_left * scale).round().max(0.0) as i32 as f32,
    ];
    let factor = 1.0f32
        .min(width as f32 / (radii[0] + radii[1]).max(1.0))
        .min(width as f32 / (radii[3] + radii[2]).max(1.0))
        .min(height as f32 / (radii[0] + radii[3]).max(1.0))
        .min(height as f32 / (radii[1] + radii[2]).max(1.0));
    for radius in &mut radii {
        *radius = (*radius * factor).round();
    }
    radii
}

pub fn image_axis(
    source: u32,
    target: i32,
    tiling: ImageTiling,
    scale_factor: f32,
    offset: u64,
) -> (u64, u64, f32, f32, bool) {
    let (fixed, step, wrap) = match tiling {
        ImageTiling::None => (
            ((source as u64) << FIXED_SHIFT) / target as u64,
            source as f32 / target as f32,
            false,
        ),
        ImageTiling::Repeat => {
            let tile = (f64::from(source) * f64::from(scale_factor)).round().max(1.0) as u64;
            (
                ((source as u64) << FIXED_SHIFT) / tile,
                source as f32 / tile as f32,
                true,
            )
        }
        ImageTiling::Round => {
            let native = (f64::from(source) * f64::from(scale_factor)).max(1.0);
            let count = (f64::from(target) / native).round().max(1.0) as u64;
            (
                u64::try_from(((source as u128 * u128::from(count)) << FIXED_SHIFT) / target as u128)
                    .expect("image scale is too large"),
                source as f32 * count as f32 / target as f32,
                true,
            )
        }
    };
    let period = (source as u64) << FIXED_SHIFT;
    let fixed = if wrap { fixed % period } else { fixed };
    let phase = if wrap {
        (u128::from(offset) * u128::from(fixed) % u128::from(period)) as u64
    } else {
        offset.checked_mul(fixed).expect("image coordinate is too large")
    };
    let bilinear = (offset as f64 + 0.5) * step as f64 - 0.5;
    let bilinear = if wrap {
        bilinear.rem_euclid(source as f64)
    } else {
        bilinear
    } as f32;
    (fixed, phase, step, bilinear, wrap)
}

pub fn premultiplied(color: Color, opacity: f32) -> [f32; 4] {
    let alpha = color.alpha as f32 / 255.0 * opacity;
    [
        color.red as f32 / 255.0 * alpha,
        color.green as f32 / 255.0 * alpha,
        color.blue as f32 / 255.0 * alpha,
        alpha,
    ]
}

pub mod image_flag {
    pub const WRAP_X: u32 = 1;
    pub const WRAP_Y: u32 = 2;
    pub const BILINEAR: u32 = 4;
    pub const MASK: u32 = 8;
    pub const COLORIZE: u32 = 16;
    pub const LUMA: u32 = 32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_shrink_requires_sustained_low_utilization() {
        let (device, _) = crate::test::noop_renderer();
        let mut shrink = BufferShrink::default();
        let mut buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test shrink buffer"),
            size: 16 * 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let heavy = vec![0u32; 100];
        let light = [7u32];
        assert!(shrink.update(&device, &mut buffer, &heavy, 16, "test"));
        assert_eq!(buffer.size(), 128 * 4);
        for _ in 0..SHRINK_IDLE_FRAMES - 1 {
            assert!(!shrink.update(&device, &mut buffer, &light, 16, "test"));
        }
        assert!(shrink.update(&device, &mut buffer, &light, 16, "test"));
        assert_eq!(buffer.size(), 16 * 4);
    }

    #[test]
    fn buffer_shrink_does_not_thrash_on_alternating_frames() {
        let (device, _) = crate::test::noop_renderer();
        let mut shrink = BufferShrink::default();
        let mut buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test shrink buffer"),
            size: 16 * 4,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let heavy = vec![0u32; 100];
        let light = [7u32];
        assert!(shrink.update(&device, &mut buffer, &heavy, 16, "test"));
        for _ in 0..SHRINK_IDLE_FRAMES * 2 {
            assert!(!shrink.update(&device, &mut buffer, &heavy, 16, "test"));
            assert!(!shrink.update(&device, &mut buffer, &light, 16, "test"));
        }
        assert_eq!(buffer.size(), 128 * 4);
    }
}
