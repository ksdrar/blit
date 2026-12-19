#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

use std::{sync::mpsc, time::Duration};

use blit::{HasFrameStore, LogicalRect, Paint, PhysicalRect, Rect, Size};
use blit_gui::{
    Context,
    color::Color,
    image::{Image, ImageData, ImageFormat, ImagePixels, ImageSampling, ImageTiling},
    mesh::{Mesh, MeshVertex},
    rectangle::Rectangle,
    shadow::Shadow,
    style::{Border, BorderRadius, ConicGradient, GradientStop, LinearGradient},
    text::{FontId, FrameText, TextStyle},
};
use blit_text_parley::parley::{
    FontContext, FontFamilyName,
    fontique::{Blob, Collection, CollectionOptions, SourceCache},
};
use blit_wgpu::{Capture, DrawContext, PrepareContext, Render, RenderContext, Renderer, RendererConfig, SnapshotSlot};
use bytemuck::{Pod, Zeroable};

#[test]
fn renders_primitives_and_rebuilds_frames() {
    #[cfg(target_os = "linux")]
    let backends = wgpu::Backends::VULKAN;
    #[cfg(target_os = "macos")]
    let backends = wgpu::Backends::METAL;
    #[cfg(target_os = "windows")]
    let backends = wgpu::Backends::DX12;

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())) else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();

    const WIDTH: u32 = 128;
    const HEIGHT: u32 = 128;
    const ROW_BYTES: u32 = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT * 2;
    let extent = wgpu::Extent3d {
        width: WIDTH,
        height: HEIGHT,
        depth_or_array_layers: 1,
    };
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("blit gpu native test target"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let mut fonts = FontContext {
        collection: Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        }),
        source_cache: SourceCache::default(),
    };
    let registered = fonts.collection.register_fonts(
        Blob::new(std::sync::Arc::new(include_bytes!(env!("BLIT_TEST_FONT")).as_slice())),
        None,
    );
    let name = fonts.collection.family_name(registered[0].0).unwrap().to_owned();
    let text = blit_text_parley::Backend::new(fonts)
        .cache_capacity(64)
        .font(FontId::default(), [FontFamilyName::Named(name.into())]);
    let mut renderer = Renderer::new(
        device.clone(),
        queue.clone(),
        wgpu::TextureFormat::Rgba8Unorm,
        Box::new(text),
        RendererConfig::default(),
    );
    let bounds = LogicalRect::new(0.0, 0.0, 64.0, 64.0);
    renderer.push_clip(LogicalRect::new(0.0, 0.0, 1.0, 1.0), BorderRadius::default());
    Rectangle::new()
        .background(Color::rgb(255, 255, 255))
        .paint(bounds, &mut renderer);
    renderer.reset_frame();
    renderer.set_scale(2.0);
    Rectangle::new()
        .background(Color::rgb(255, 255, 255))
        .paint(LogicalRect::new(0.5, 8.0, 0.5, 0.5), &mut renderer);
    renderer.render(&target);

    Rectangle::new()
        .background(Color::rgb(255, 0, 0))
        .radius(3.0)
        .paint(LogicalRect::new(0.0, 0.0, 7.0, 7.0), &mut renderer);
    Rectangle::new()
        .background(Color::rgba(0, 0, 255, 128))
        .paint(LogicalRect::new(2.0, 2.0, 2.0, 2.0), &mut renderer);
    let image = renderer.create_image(ImageData::new(
        ImagePixels::Static(&[255, 255, 0, 255, 0, 255, 255, 255, 255, 0, 255, 255, 255, 255, 255, 255]),
        ImageFormat::Rgba8Premultiplied,
        2,
        2,
    ));
    let nearest = Image::new(&image)
        .horizontal_tiling(ImageTiling::Repeat)
        .vertical_tiling(ImageTiling::Repeat);
    let sparse_x = u32::MAX / 3 * 2 - 1;
    let mut sparse = ImageData::new(
        ImagePixels::Static(&[255, 0, 0, 255, 0, 0, 255, 255]),
        ImageFormat::Rgba8Premultiplied,
        2,
        1,
    );
    sparse.size = Size {
        width: u32::MAX,
        height: 1,
    };
    sparse.texture_rect = Rect {
        x: sparse_x,
        y: 0,
        width: 2,
        height: 1,
    };
    let sparse = renderer.create_image(sparse);
    let mut partial = ImageData::new(
        ImagePixels::Static(&[255, 0, 0, 255]),
        ImageFormat::Rgba8Premultiplied,
        1,
        1,
    );
    partial.size.width = 3;
    partial.texture_rect.x = 1;
    let partial = renderer.create_image(partial);
    renderer.paint(
        LogicalRect::new(8.0, 0.0, 4.0, 4.0),
        &Image::new(&image).sampling(ImageSampling::Bilinear),
    );
    renderer.paint(LogicalRect::new(8.0, 5.0, 4.0, 4.0), &nearest);
    renderer.paint(LogicalRect::new(-1.0, 8.0, 1.5, 0.5), &Image::new(&sparse));
    renderer.paint(
        LogicalRect::new(-1.0, 8.5, 1.5, 0.5),
        &Image::new(&sparse).horizontal_tiling(ImageTiling::Round),
    );
    let partial_request = Image::new(&partial);
    renderer.paint(LogicalRect::new(20.0, 0.0, 3.0, 1.0), &partial_request);
    renderer.paint(
        LogicalRect::new(20.0, 1.0, 3.0, 1.0),
        &Image {
            sampling: ImageSampling::Bilinear,
            ..partial_request
        },
    );
    let shadow = Shadow::new(Color::rgb(255, 0, 0)).blur(1.0);
    renderer.paint(LogicalRect::new(14.0, 9.0, 1.0, 1.0), &shadow);
    let text = renderer.text().text_run("M", TextStyle::new());
    let colors = renderer.store_mut().slice_from(&[Color::rgb(255, 0, 0)]);
    renderer.paint(LogicalRect::new(1.0, 20.0, 12.0, 20.0), &FrameText::new(text, colors));
    Rectangle::new()
        .background(Color::rgb(0, 255, 0))
        .radius(BorderRadius {
            top_left: 40.0,
            top_right: 10.0,
            ..BorderRadius::default()
        })
        .paint(LogicalRect::new(14.0, 14.0, 50.0, 50.0), &mut renderer);
    let mesh_vertices = [
        MeshVertex::new(40.0, 40.0, Color::rgb(255, 0, 0)),
        MeshVertex::new(60.0, 40.0, Color::rgb(255, 0, 0)),
        MeshVertex::new(40.0, 60.0, Color::rgb(255, 0, 0)),
    ];
    renderer.push_clip(LogicalRect::new(40.0, 40.0, 10.0, 20.0), BorderRadius::default());
    Mesh {
        vertices: &mesh_vertices,
        indices: &[0, 1, 2],
    }
    .paint(bounds, &mut renderer);
    renderer.pop_clip();

    let stops = [
        GradientStop::new(0.0, Color::rgb(255, 0, 0)),
        GradientStop::new(1.0, Color::rgb(0, 0, 255)),
    ];
    Rectangle::new()
        .background(LinearGradient::new(&stops))
        .paint(LogicalRect::new(24.0, 1.0, 8.0, 8.0), &mut renderer);
    Rectangle::new()
        .background(LinearGradient::new(&stops))
        .border(Border::new(1.0, Color::rgba(0, 255, 0, 128)))
        .paint(LogicalRect::new(32.0, 1.0, 8.0, 8.0), &mut renderer);
    let border_stops = [
        GradientStop::new(0.0, Color::rgba(0, 255, 0, 128)),
        GradientStop::new(1.0, Color::rgba(255, 255, 255, 128)),
    ];
    Rectangle::new()
        .background(LinearGradient::new(&stops))
        .border(Border::new(1.0, LinearGradient::new(&border_stops).angle(90.0)))
        .radius(2.0)
        .paint(LogicalRect::new(40.0, 1.0, 8.0, 8.0), &mut renderer);
    let translucent_stops = [
        GradientStop::new(0.0, Color::rgba(255, 0, 0, 64)),
        GradientStop::new(0.5, Color::rgba(0, 255, 0, 128)),
        GradientStop::new(1.0, Color::rgba(0, 0, 255, 192)),
    ];
    Rectangle::new()
        .background(LinearGradient::new(&translucent_stops).angle(-45.0))
        .opacity(0.5)
        .paint(LogicalRect::new(48.0, 1.0, 8.0, 8.0), &mut renderer);
    renderer.push_clip(LogicalRect::new(58.0, 1.0, 6.0, 8.0), BorderRadius::default());
    Rectangle::new()
        .background(LinearGradient::new(&stops))
        .paint(LogicalRect::new(56.0, 1.0, 8.0, 8.0), &mut renderer);
    renderer.pop_clip();
    renderer.push_clip(LogicalRect::new(12.5, 1.0, 3.5, 4.0), BorderRadius::default());
    renderer.push_clip(LogicalRect::new(12.0, 1.5, 3.5, 3.5), BorderRadius::default());
    Rectangle::new()
        .border(Border::new(1.0, LinearGradient::new(&stops)))
        .paint(LogicalRect::new(12.0, 1.0, 4.0, 4.0), &mut renderer);
    renderer.pop_clip();
    renderer.pop_clip();
    let conic_stops = [
        GradientStop::new(0.0, Color::rgb(255, 0, 0)),
        GradientStop::new(0.25, Color::rgb(0, 255, 0)),
        GradientStop::new(0.5, Color::rgb(0, 0, 255)),
        GradientStop::new(0.75, Color::WHITE),
        GradientStop::new(1.0, Color::rgb(255, 255, 0)),
    ];
    let conic = ConicGradient::new(&conic_stops).center([0.53125, 0.53125]);
    Rectangle::new()
        .background(LinearGradient::new(&[]))
        .paint(bounds, &mut renderer);
    Rectangle::new()
        .background(conic.angle(450.0))
        .border(Border::new(1.0, conic.angle(180.0)))
        .paint(LogicalRect::new(48.0, 22.0, 8.0, 8.0), &mut renderer);
    let width = device.limits().max_texture_dimension_2d + 1;
    let pixels = vec![255; width as usize].into_boxed_slice();
    let oversized = renderer.create_image(ImageData::new(
        ImagePixels::Owned(pixels.clone()),
        ImageFormat::Alpha8(Color::WHITE),
        width,
        1,
    ));
    assert_eq!(
        oversized,
        renderer.create_image(ImageData::new(
            ImagePixels::Owned(pixels),
            ImageFormat::Alpha8(Color::WHITE),
            width,
            1
        ))
    );
    renderer.paint(bounds, &Image::new(oversized));
    renderer.render(&target);

    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("blit gpu native test readback"),
        size: u64::from(ROW_BYTES * HEIGHT),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("blit gpu native test readback"),
    });
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(ROW_BYTES),
                rows_per_image: None,
            },
        },
        extent,
    );
    let submission = queue.submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    readback.map_async(wgpu::MapMode::Read, .., move |result| {
        sender.send(result).unwrap();
    });
    device
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(Duration::from_secs(30)),
        })
        .unwrap();
    receiver.recv().unwrap().unwrap();

    let bytes = readback.get_mapped_range(..).unwrap();
    let pixel = |x: usize, y: usize| {
        let start = y * ROW_BYTES as usize + x * 4;
        <[u8; 4]>::try_from(&bytes[start..start + 4]).unwrap()
    };
    assert_eq!(pixel(0, 0), [0, 0, 0, 0]);
    assert_eq!(pixel(6, 0), [255, 0, 0, 255]);
    assert_eq!(pixel(6, 6), [127, 0, 128, 255]);
    assert_eq!(pixel(16, 0), [255, 255, 0, 255]);
    assert_eq!(pixel(18, 2), [227, 227, 60, 255]);
    assert_eq!(pixel(23, 0), [0, 255, 255, 255]);
    assert_eq!(pixel(16, 7), [255, 0, 255, 255]);
    assert_eq!(pixel(23, 7), [255, 255, 255, 255]);
    assert_eq!(pixel(16, 9), [0, 0, 0, 0]);
    assert_eq!(pixel(16, 10), [255, 255, 0, 255]);
    assert_eq!(pixel(17, 11), [255, 255, 0, 255]);
    assert_eq!(pixel(18, 10), [0, 255, 255, 255]);
    assert_eq!(pixel(16, 12), [255, 0, 255, 255]);
    assert_eq!(pixel(19, 13), [255, 255, 255, 255]);
    assert_eq!(pixel(20, 14), [255, 255, 0, 255]);
    assert_eq!(pixel(23, 17), [255, 255, 255, 255]);
    assert_eq!(pixel(0, 16), [0, 0, 255, 255]);
    assert_eq!(pixel(1, 16), [0, 0, 0, 0]);
    assert_eq!(pixel(0, 17), [0, 0, 255, 255]);
    assert_eq!(pixel(1, 17), [0, 0, 0, 0]);
    assert_eq!(pixel(40, 0), [0, 0, 0, 0]);
    assert_eq!(pixel(42, 0), [255, 0, 0, 255]);
    assert_eq!(pixel(44, 0), [0, 0, 0, 0]);
    assert_eq!(pixel(40, 2), [0, 0, 0, 0]);
    assert_eq!(pixel(45, 2), [0, 0, 0, 0]);
    let partial_blend = pixel(41, 2);
    assert!(partial_blend[0] > 0 && partial_blend[0] < 255);
    assert_eq!(partial_blend[0], partial_blend[3]);
    assert_eq!(pixel(24, 5), [0, 0, 0, 0]);
    assert_eq!(pixel(31, 5), [0, 0, 0, 0]);
    let left = pixel(25, 5);
    let right = pixel(30, 5);
    assert!(left[0] > left[2] && left[3] > 0);
    assert!(right[2] > right[0] && right[3] > 0);
    let fringe = pixel(27, 19);
    assert!(fringe[0] > 0 && fringe[3] > 0 && fringe[3] < 255);
    assert!((40..80).any(|y| (2..26).any(|x| pixel(x, y)[0] > 0)));
    assert_eq!(pixel(88, 28), [0, 0, 0, 0]);
    assert_eq!(pixel(108, 29), [0, 255, 0, 255]);
    assert_eq!(pixel(90, 90), [255, 0, 0, 255]);
    assert_eq!(pixel(108, 90), [0, 255, 0, 255]);
    assert_eq!(pixel(118, 118), [0, 255, 0, 255]);
    assert_eq!(pixel(48, 10), [247, 0, 8, 255]);
    assert_eq!(pixel(63, 10), [8, 0, 247, 255]);
    assert_eq!(pixel(64, 10), [123, 128, 4, 255]);
    assert_eq!(pixel(72, 10), [119, 0, 135, 255]);
    assert_eq!(pixel(80, 2), [0, 0, 0, 0]);
    assert_eq!(pixel(88, 10), [119, 0, 135, 255]);
    let top_border = pixel(80, 6);
    let bottom_border = pixel(80, 13);
    assert_eq!(top_border[1], 128);
    assert_eq!(bottom_border[1], 128);
    assert!(bottom_border[2] > top_border[2]);
    assert_eq!(bottom_border[3], 255);
    assert_eq!(pixel(104, 10), [0, 64, 0, 64]);
    let bottom_left = pixel(96, 17);
    let top_right = pixel(111, 2);
    assert!(bottom_left[0] > bottom_left[2]);
    assert!(top_right[2] > top_right[0]);
    assert!(top_right[3] > bottom_left[3]);
    assert_eq!(pixel(114, 10), [0, 0, 0, 0]);
    assert_eq!(pixel(116, 10), [183, 0, 71, 255]);
    assert_eq!(pixel(104, 52), [255, 0, 0, 255]);
    assert_eq!(pixel(104, 56), [255, 0, 0, 255]);
    assert_eq!(pixel(111, 52), [0, 0, 255, 255]);
    assert_eq!(pixel(108, 52), [255, 255, 255, 255]);

    renderer.push_clip(LogicalRect::default(), BorderRadius::default());
    Mesh {
        vertices: &mesh_vertices,
        indices: &[0, 1, 2],
    }
    .paint(bounds, &mut renderer);
    renderer.paint(bounds, &Image::new(&image));
    let colors = renderer.store_mut().slice_from(&[Color::WHITE]);
    renderer.paint(bounds, &FrameText::new(text, colors));
    renderer.pop_clip();
    renderer.render(&target);
    assert_eq!(renderer.batch_count(), 0);
}

#[test]
fn profiles_gpu_pass_timestamps() {
    #[cfg(target_os = "linux")]
    let backends = wgpu::Backends::VULKAN;
    #[cfg(target_os = "macos")]
    let backends = wgpu::Backends::METAL;
    #[cfg(target_os = "windows")]
    let backends = wgpu::Backends::DX12;

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())) else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    if !adapter.features().contains(wgpu::Features::TIMESTAMP_QUERY) {
        eprintln!("skipping GPU timestamp test because adapter lacks TIMESTAMP_QUERY");
        return;
    }
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: wgpu::Features::TIMESTAMP_QUERY,
        ..Default::default()
    }))
    .unwrap();
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("blit gpu timestamp test target"),
        size: wgpu::Extent3d {
            width: 64,
            height: 64,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let text = Box::new(blit_text_parley::Backend::default());
    let mut renderer = Renderer::new(
        device.clone(),
        queue,
        wgpu::TextureFormat::Rgba8Unorm,
        text,
        RendererConfig::default(),
    );
    let mut profiler = blit_profile::FrameProfiler::new(8);
    profiler.set_refresh_interval(Duration::ZERO);
    let gpu = profiler.register("gpu");
    profiler.set_enabled(true);

    for step in 0..3 {
        profiler.begin_frame(Duration::from_millis(step * 16));
        Rectangle::new()
            .background(Color::WHITE)
            .paint(LogicalRect::new(0.0, 0.0, 64.0, 64.0), &mut renderer);
        renderer.render_profiled(&target, &mut profiler, gpu);
        profiler.finish_frame();
        device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(Duration::from_secs(5)),
            })
            .unwrap();
    }
    assert!(profiler.stages()[0].stats.latest.is_some());
}

fn native_renderer() -> Option<(wgpu::Device, wgpu::Queue, Renderer)> {
    native_renderer_with(RendererConfig::default())
}

fn native_renderer_with(config: RendererConfig) -> Option<(wgpu::Device, wgpu::Queue, Renderer)> {
    #[cfg(target_os = "linux")]
    let backends = wgpu::Backends::VULKAN;
    #[cfg(target_os = "macos")]
    let backends = wgpu::Backends::METAL;
    #[cfg(target_os = "windows")]
    let backends = wgpu::Backends::DX12;
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default())).ok()?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default())).unwrap();
    let text = blit_text_parley::Backend::new(blit_text_parley::parley::FontContext {
        collection: Collection::new(CollectionOptions {
            shared: false,
            system_fonts: false,
        }),
        source_cache: Default::default(),
    });
    let renderer = Renderer::new(
        device.clone(),
        queue.clone(),
        wgpu::TextureFormat::Rgba8Unorm,
        Box::new(text),
        config,
    );
    Some((device, queue, renderer))
}

fn native_target(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("blit gpu snapshot test target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

fn readback_pixels(device: &wgpu::Device, queue: &wgpu::Queue, target: &wgpu::Texture) -> (Vec<u8>, usize) {
    let row_bytes = (target.width() * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("blit gpu snapshot test readback"),
        size: u64::from(row_bytes * target.height()),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row_bytes),
                rows_per_image: None,
            },
        },
        target.size(),
    );
    let submission = queue.submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    buffer.map_async(wgpu::MapMode::Read, .., move |result| {
        sender.send(result).unwrap();
    });
    device
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(Duration::from_secs(30)),
        })
        .unwrap();
    receiver.recv().unwrap().unwrap();
    let bytes = buffer.get_mapped_range(..).unwrap().to_vec();
    (bytes, row_bytes as usize)
}

fn pixel_at(bytes: &[u8], row_bytes: usize, x: usize, y: usize) -> [u8; 4] {
    let start = y * row_bytes + x * 4;
    <[u8; 4]>::try_from(&bytes[start..start + 4]).unwrap()
}

/// mode 0 captures the framebuffer into slot 0 without drawing; mode 1 composites half of
/// the captured backdrop over the current framebuffer (premultiplied source-over)
struct Fade(u32);

impl Paint<Fade> for Renderer {
    fn paint(&mut self, bounds: LogicalRect, fade: &Fade) {
        self.record(bounds).push(fade.0, draw_fade);
    }
}

fn draw_fade(mode: &u32, cx: &mut DrawContext<'_>) {
    cx.render::<FadeRenderer>(mode);
}

struct FadeRenderer {
    pipeline: wgpu::RenderPipeline,
}

struct FadePrepared {
    group: wgpu::BindGroup,
    mode: u32,
}

impl Render for FadeRenderer {
    type Input = u32;
    type Prepared = FadePrepared;

    fn new(cx: &PrepareContext<'_>) -> Self {
        let device = cx.device();
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("fade test shader"),
            source: wgpu::ShaderSource::Wgsl(
                [
                    blit_wgpu::SHADER,
                    "@group(1) @binding(0) var snapshot: texture_2d<f32>;
                     @vertex fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                         let corners = array(vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0), vec2(1.0, 1.0));
                         return vec4(corners[index], 0.0, 1.0);
                     }
                     @fragment fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                         let backdrop = textureLoad(snapshot, vec2<i32>(position.xy), 0);
                         return vec4(backdrop.rgb * 0.5, 0.5);
                     }",
                ]
                .concat()
                .into(),
            ),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("fade test pipeline"),
            bind_group_layouts: &[Some(cx.layout()), Some(cx.texture_layout())],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("fade test pipeline"),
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
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: cx.format(),
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        Self { pipeline }
    }

    fn prepare(&mut self, mode: &u32, cx: &mut PrepareContext<'_>) -> Option<FadePrepared> {
        if *mode == 0 {
            return None;
        }
        let snapshot = cx.recorded_snapshot(SnapshotSlot::new(0).unwrap())?;
        let (view, area) = (snapshot.view, snapshot.area);
        if *mode == 1 {
            assert_eq!(area, PhysicalRect::new(0, 0, cx.size[0] as i32, cx.size[1] as i32));
        }
        Some(FadePrepared {
            group: cx.texture_bind_group(view),
            mode: *mode,
        })
    }

    fn render(&mut self, prepared: &[FadePrepared], cx: &mut RenderContext<'_>) {
        // the executed area must reflect captures that have run so far in this frame,
        // not the frame's final record-time validity
        let executed = cx
            .executed_snapshot(SnapshotSlot::new(0).unwrap())
            .map(|snapshot| snapshot.area);
        let size = cx.size;
        let pass = cx.pass();
        pass.set_pipeline(&self.pipeline);
        for prepared in prepared {
            match prepared.mode {
                1 => assert_eq!(executed, Some(PhysicalRect::new(0, 0, size[0] as i32, size[1] as i32))),
                2 => assert_eq!(executed, Some(PhysicalRect::new(0, 0, 64, 64))),
                _ => unreachable!(),
            }
            pass.set_bind_group(1, &prepared.group, &[]);
            pass.draw(0..4, 0..1);
        }
    }

    fn capture(&self, mode: &u32, bounds: PhysicalRect) -> Option<Capture> {
        (*mode == 0).then(|| Capture::new(bounds, SnapshotSlot::new(0).unwrap()))
    }
}

#[test]
fn retained_snapshot_survives_sibling_reads() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    for (width, height) in [(128, 128), (64, 64)] {
        let target = native_target(&device, width, height);
        let full = LogicalRect::new(0.0, 0.0, width as f32, height as f32);
        // quadrant backdrop: distinct colours catch transposed/offset copies and channel swaps
        let half_w = width as f32 / 2.0;
        let half_h = height as f32 / 2.0;
        for (x, y, color) in [
            (0.0, 0.0, Color::rgb(255, 0, 0)),
            (half_w, 0.0, Color::rgb(0, 255, 0)),
            (0.0, half_h, Color::rgb(0, 0, 255)),
            (half_w, half_h, Color::WHITE),
        ] {
            Rectangle::new()
                .background(color)
                .paint(LogicalRect::new(x, y, half_w, half_h), &mut renderer);
        }
        renderer.paint(full, &Fade(0));
        // sibling content drawn over the whole backdrop after the capture
        Rectangle::new()
            .background(Color::rgb(128, 128, 128))
            .paint(full, &mut renderer);
        // an ephemeral reads() over the left half overwrites the shared snapshot there;
        // the retained slot must still hold the quadrant colours
        renderer.paint(
            LogicalRect::new(0.0, 0.0, width as f32 / 2.0, height as f32),
            &blit_gui::blur::BackdropBlur::new(2.0),
        );
        renderer.paint(full, &Fade(1));
        if width == 128 {
            // mid-frame recapture of a sub-rectangle, then a consumer of it: its render
            // must observe the sub-rectangle as the executed area, after the mode-1
            // consumer above observed the full frame
            let sub = LogicalRect::new(0.0, 0.0, 64.0, 64.0);
            renderer.paint(sub, &Fade(0));
            renderer.paint(sub, &Fade(2));
        }
        renderer.render(&target);
        let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
        let pixel = |x: usize, y: usize| {
            let start = y * row_bytes + x * 4;
            <[u8; 4]>::try_from(&bytes[start..start + 4]).unwrap()
        };
        // each quadrant composited at half strength over gray: dominant channel ~192,
        // others ~64. a shared-snapshot implementation would composite gray on the left.
        let (qx, qy) = (width as usize / 4, height as usize / 4);
        let (qx3, qy3) = (width as usize * 3 / 4, height as usize * 3 / 4);
        let top_left = pixel(qx, qy);
        assert!(
            top_left[0] > 160 && top_left[1] < 100 && top_left[2] < 100,
            "TL {top_left:?}"
        );
        let top_right = pixel(qx3, qy);
        assert!(
            top_right[1] > 160 && top_right[0] < 100 && top_right[2] < 100,
            "TR {top_right:?}"
        );
        let bottom_left = pixel(qx, qy3);
        assert!(
            bottom_left[2] > 160 && bottom_left[0] < 100 && bottom_left[1] < 100,
            "BL {bottom_left:?}"
        );
        let bottom_right = pixel(qx3, qy3);
        assert!(
            bottom_right[0] > 160 && bottom_right[1] > 160 && bottom_right[2] > 160,
            "BR {bottom_right:?}"
        );
    }
    // a consumer painted before any capture in the frame draws nothing, even though the
    // slot texture still holds its previous contents
    let target = native_target(&device, 64, 64);
    let full = LogicalRect::new(0.0, 0.0, 64.0, 64.0);
    Rectangle::new()
        .background(Color::rgb(0, 0, 255))
        .paint(full, &mut renderer);
    renderer.paint(full, &Fade(2));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    let start = 32 * row_bytes + 32 * 4;
    assert_eq!(
        <[u8; 4]>::try_from(&bytes[start..start + 4]).unwrap(),
        [0, 0, 255, 255],
        "pre-capture consumer must not draw stale snapshot contents"
    );
}

struct Sample(u32);

impl Paint<Sample> for Renderer {
    fn paint(&mut self, bounds: LogicalRect, sample: &Sample) {
        self.record(bounds).push(sample.0, draw_sample);
    }
}

fn draw_sample(mode: &u32, cx: &mut DrawContext<'_>) {
    cx.render::<SampleRenderer>(mode);
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct SampleParams {
    origin: [i32; 2],
    texel_origin: [u32; 2],
}

struct SampleRenderer {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
}

struct SamplePrepared {
    group: wgpu::BindGroup,
    area: PhysicalRect,
    generation: u64,
}

impl Render for SampleRenderer {
    type Input = u32;
    type Prepared = SamplePrepared;

    fn new(cx: &PrepareContext<'_>) -> Self {
        let device = cx.device();
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("sample test layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("sample test shader"),
            source: wgpu::ShaderSource::Wgsl(
                [
                    blit_wgpu::SHADER,
                    "struct SampleParams {
                         origin: vec2<i32>,
                         texel_origin: vec2<u32>,
                     }
                     @group(1) @binding(0) var snapshot: texture_2d<f32>;
                     @group(1) @binding(1) var<uniform> params: SampleParams;
                     @vertex fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
                         let corners = array(vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0), vec2(1.0, 1.0));
                         return vec4(corners[index], 0.0, 1.0);
                     }
                     @fragment fn fragment(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
                         let local = vec2<i32>(position.xy) - params.origin + vec2<i32>(params.texel_origin);
                         return textureLoad(snapshot, local, 0);
                     }",
                ]
                .concat()
                .into(),
            ),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("sample test pipeline"),
            bind_group_layouts: &[Some(cx.layout()), Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("sample test pipeline"),
            layout: Some(&pipeline_layout),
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
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: cx.format(),
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        Self { pipeline, layout }
    }

    fn prepare(&mut self, mode: &u32, cx: &mut PrepareContext<'_>) -> Option<SamplePrepared> {
        if *mode == 0 {
            return None;
        }
        let snapshot = cx.recorded_snapshot(SnapshotSlot::new(0).unwrap())?;
        let buffer = cx.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("sample test parameters"),
            size: size_of::<SampleParams>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        cx.queue().write_buffer(
            &buffer,
            0,
            bytemuck::bytes_of(&SampleParams {
                origin: [snapshot.area.x, snapshot.area.y],
                texel_origin: snapshot.texel_origin,
            }),
        );
        let group = cx.device().create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("sample test snapshot"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(snapshot.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: buffer.as_entire_binding(),
                },
            ],
        });
        Some(SamplePrepared {
            group,
            area: snapshot.area,
            generation: snapshot.generation,
        })
    }

    fn render(&mut self, prepared: &[SamplePrepared], cx: &mut RenderContext<'_>) {
        for prepared in prepared {
            let executed = cx.executed_snapshot(SnapshotSlot::new(0).unwrap()).unwrap();
            assert_eq!(executed.area, prepared.area);
            assert_eq!(executed.generation, prepared.generation);
            let pass = cx.pass();
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(1, &prepared.group, &[]);
            pass.draw(0..4, 0..1);
        }
    }

    fn capture(&self, mode: &u32, bounds: PhysicalRect) -> Option<Capture> {
        (*mode == 0).then(|| Capture::new(bounds, SnapshotSlot::new(0).unwrap()))
    }
}

#[test]
fn area_sized_snapshots_preserve_recapture_history() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let target = native_target(&device, 128, 128);
    let full = LogicalRect::new(0.0, 0.0, 128.0, 128.0);
    let first_area = LogicalRect::new(32.0, 32.0, 64.0, 64.0);
    let second_area = LogicalRect::new(0.0, 0.0, 32.0, 32.0);
    Rectangle::new()
        .background(Color::rgb(0, 0, 255))
        .paint(full, &mut renderer);
    Rectangle::new()
        .background(Color::rgb(255, 0, 0))
        .paint(first_area, &mut renderer);
    renderer.paint(first_area, &Sample(0));
    Rectangle::new()
        .background(Color::rgb(0, 255, 0))
        .paint(first_area, &mut renderer);
    renderer.paint(first_area, &Sample(1));
    Rectangle::new()
        .background(Color::rgb(255, 255, 0))
        .paint(second_area, &mut renderer);
    renderer.paint(second_area, &Sample(0));
    renderer.paint(second_area, &Sample(1));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert_eq!(pixel_at(&bytes, row_bytes, 48, 48), [255, 0, 0, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 16, 16), [255, 255, 0, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 100, 100), [0, 0, 255, 255]);
}

#[test]
fn backdrop_blur_gpu_matches_triangular_kernel() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let full = LogicalRect::new(0.0, 0.0, 128.0, 128.0);
    let target = native_target(&device, 128, 128);
    Rectangle::new()
        .background(Color::rgb(0, 0, 0))
        .paint(LogicalRect::new(0.0, 0.0, 64.0, 128.0), &mut renderer);
    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(64.0, 0.0, 64.0, 128.0), &mut renderer);
    renderer.paint(full, &blit_gui::blur::BackdropBlur::new(2.0));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    let pixel = |x: usize, y: usize| pixel_at(&bytes, row_bytes, x, y);
    // triangular kernel [1, 2, 3, 2, 1] / 9 across the black/white seam at x=64
    let near = |actual: u8, expected: i32| (i32::from(actual) - expected).abs() <= 3;
    assert!(near(pixel(63, 64)[0], 85), "got {:?}", pixel(63, 64));
    assert!(near(pixel(64, 64)[0], 170), "got {:?}", pixel(64, 64));
    assert_eq!(pixel(0, 64), [0, 0, 0, 255]);
    assert_eq!(pixel(127, 64), [255, 255, 255, 255]);

    // a uniform semi-transparent backdrop is unchanged by the blur (replace, not source-over)
    Rectangle::new()
        .background(Color::rgba(255, 0, 0, 128))
        .paint(full, &mut renderer);
    renderer.paint(full, &blit_gui::blur::BackdropBlur::new(2.0));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    let semi = pixel_at(&bytes, row_bytes, 64, 64);
    assert!(
        (125..=131).contains(&semi[0]) && semi[1] <= 3 && semi[2] <= 3 && (125..=131).contains(&semi[3]),
        "semi-transparent backdrop changed by blur: {semi:?}"
    );
}

#[test]
fn backdrop_blur_gpu_vertical_axis_clip_coverage_and_scale() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let near = |actual: u8, expected: i32| (i32::from(actual) - expected).abs() <= 3;
    let full = LogicalRect::new(0.0, 0.0, 128.0, 128.0);
    let target = native_target(&device, 128, 128);

    // horizontal seam: exercises the vertical pass, which the x-seam test cannot catch
    Rectangle::new()
        .background(Color::rgb(0, 0, 0))
        .paint(LogicalRect::new(0.0, 0.0, 128.0, 64.0), &mut renderer);
    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(0.0, 64.0, 128.0, 64.0), &mut renderer);
    renderer.paint(full, &blit_gui::blur::BackdropBlur::new(2.0));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert!(
        near(pixel_at(&bytes, row_bytes, 64, 63)[0], 85),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 63)
    );
    assert!(
        near(pixel_at(&bytes, row_bytes, 64, 64)[0], 170),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 64)
    );
    assert_eq!(pixel_at(&bytes, row_bytes, 64, 0), [0, 0, 0, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 64, 127), [255, 255, 255, 255]);

    // rounded clip over the seam: x 40..128, y 32..120, radius 44.
    // (63, 37) has ~0.88 coverage: mix 0 with 85 -> ~75.
    // (64, 36) has ~0.45 coverage: mix 255 with 170 -> ~217.
    // (64, 32) lies outside the rounded corner: original white stays unchanged.
    Rectangle::new()
        .background(Color::rgb(0, 0, 0))
        .paint(LogicalRect::new(0.0, 0.0, 64.0, 128.0), &mut renderer);
    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(64.0, 0.0, 64.0, 128.0), &mut renderer);
    renderer.push_clip(LogicalRect::new(40.0, 32.0, 88.0, 88.0), BorderRadius::all(44.0));
    renderer.paint(full, &blit_gui::blur::BackdropBlur::new(2.0));
    renderer.pop_clip();
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    let left_mix = pixel_at(&bytes, row_bytes, 63, 37);
    let right_mix = pixel_at(&bytes, row_bytes, 64, 36);
    assert!(
        left_mix[..3].iter().all(|&channel| near(channel, 75)),
        "partial rounded-clip mix: {left_mix:?}"
    );
    assert!(
        right_mix[..3].iter().all(|&channel| near(channel, 217)),
        "partial rounded-clip mix: {right_mix:?}"
    );
    assert_eq!(
        pixel_at(&bytes, row_bytes, 64, 32),
        [255, 255, 255, 255],
        "outside rounded corner must stay unchanged"
    );

    // replay scale 2 doubles the physical radius: logical 2 -> physical 4,
    // kernel [1, 2, 3, 4, 5, 4, 3, 2, 1] / 25 across the physical seam at x=128
    renderer.set_scale(2.0);
    let target = native_target(&device, 256, 256);
    let full = LogicalRect::new(0.0, 0.0, 128.0, 128.0);
    Rectangle::new()
        .background(Color::rgb(0, 0, 0))
        .paint(LogicalRect::new(0.0, 0.0, 64.0, 128.0), &mut renderer);
    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(64.0, 0.0, 64.0, 128.0), &mut renderer);
    renderer.paint(full, &blit_gui::blur::BackdropBlur::new(2.0));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert!(
        near(pixel_at(&bytes, row_bytes, 127, 128)[0], 102),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 127, 128)
    );
    assert!(
        near(pixel_at(&bytes, row_bytes, 128, 128)[0], 153),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 128, 128)
    );
}

#[test]
fn backdrop_blur_gpu_compute_path_matches_triangular_kernel() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let near = |actual: u8, expected: i32| (i32::from(actual) - expected).abs() <= 3;
    let full = LogicalRect::new(0.0, 0.0, 128.0, 128.0);
    let target = native_target(&device, 128, 128);
    // radius 20 uses the compute prefix-sum path: weights 21..1 over norm 21^2 = 441.
    Rectangle::new()
        .background(Color::rgb(0, 0, 0))
        .paint(LogicalRect::new(0.0, 0.0, 64.0, 128.0), &mut renderer);
    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(64.0, 0.0, 64.0, 128.0), &mut renderer);
    renderer.paint(full, &blit_gui::blur::BackdropBlur::new(20.0));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert!(
        near(pixel_at(&bytes, row_bytes, 63, 64)[0], 121),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 63, 64)
    );
    assert!(
        near(pixel_at(&bytes, row_bytes, 64, 64)[0], 134),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 64)
    );

    // vertical seam exercises the vertical compute passes
    Rectangle::new()
        .background(Color::rgb(0, 0, 0))
        .paint(LogicalRect::new(0.0, 0.0, 128.0, 64.0), &mut renderer);
    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(0.0, 64.0, 128.0, 64.0), &mut renderer);
    renderer.paint(full, &blit_gui::blur::BackdropBlur::new(20.0));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert!(
        near(pixel_at(&bytes, row_bytes, 64, 63)[0], 121),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 63)
    );
    assert!(
        near(pixel_at(&bytes, row_bytes, 64, 64)[0], 134),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 64)
    );

    // offset sub-rectangle exercises origin and clipped expanded bounds
    Rectangle::new()
        .background(Color::rgb(0, 0, 0))
        .paint(LogicalRect::new(0.0, 0.0, 64.0, 128.0), &mut renderer);
    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(64.0, 0.0, 64.0, 128.0), &mut renderer);
    let sub = LogicalRect::new(40.0, 40.0, 48.0, 48.0);
    renderer.paint(sub, &blit_gui::blur::BackdropBlur::new(20.0));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert!(
        near(pixel_at(&bytes, row_bytes, 63, 64)[0], 121),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 63, 64)
    );
    assert!(
        near(pixel_at(&bytes, row_bytes, 64, 64)[0], 134),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 64)
    );
    assert_eq!(pixel_at(&bytes, row_bytes, 39, 64), [0, 0, 0, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 88, 64), [255, 255, 255, 255]);
}

#[test]
fn gpu_effects_present_fallbacks_validate() {
    let Some((device, _queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    // COPY_DST without COPY_SRC exercises the copy-present path;
    // RENDER_ATTACHMENT alone exercises the shader present fallback.
    for usage in [
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST,
        wgpu::TextureUsages::RENDER_ATTACHMENT,
    ] {
        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("blit gpu present path test target"),
            size: wgpu::Extent3d {
                width: 128,
                height: 128,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let full = LogicalRect::new(0.0, 0.0, 128.0, 128.0);
        Rectangle::new()
            .background(Color::rgb(0, 0, 0))
            .paint(LogicalRect::new(0.0, 0.0, 64.0, 128.0), &mut renderer);
        Rectangle::new()
            .background(Color::WHITE)
            .paint(LogicalRect::new(64.0, 0.0, 64.0, 128.0), &mut renderer);
        renderer.paint(full, &blit_gui::blur::BackdropBlur::new(2.0));
        let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
        renderer.render(&target);
        let error = pollster::block_on(scope.pop());
        assert!(error.is_none(), "present fallback validation error: {error:?}");
    }
}

#[test]
fn luma8_uses_r8_texture_and_formats_correctly() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let target = native_target(&device, 16, 16);
    let background = LogicalRect::new(0.0, 0.0, 16.0, 16.0);
    let luma = renderer.create_image(ImageData::new(
        ImagePixels::Static(&[0, 64, 128, 255]),
        ImageFormat::Luma8,
        2,
        2,
    ));
    assert_eq!(renderer.image_format(&luma), Some(wgpu::TextureFormat::R8Unorm));
    Rectangle::new()
        .background(Color::rgb(20, 30, 40))
        .paint(background, &mut renderer);
    renderer.paint(LogicalRect::new(0.0, 0.0, 2.0, 2.0), &Image::new(&luma));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert_eq!(pixel_at(&bytes, row_bytes, 0, 0), [0, 0, 0, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 1, 0), [64, 64, 64, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 0, 1), [128, 128, 128, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 1, 1), [255, 255, 255, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 3, 3), [20, 30, 40, 255]);

    // bilinear fast path must apply the same luma formatting
    let uniform = renderer.create_image(ImageData::new(ImagePixels::Static(&[128; 4]), ImageFormat::Luma8, 2, 2));
    Rectangle::new()
        .background(Color::BLACK)
        .paint(background, &mut renderer);
    renderer.paint(
        LogicalRect::new(0.0, 0.0, 4.0, 4.0),
        &Image::new(&uniform).sampling(ImageSampling::Bilinear),
    );
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    let center = pixel_at(&bytes, row_bytes, 2, 2);
    assert!(
        center[0].abs_diff(128) <= 2 && center[0] == center[1] && center[1] == center[2] && center[3] == 255,
        "got {center:?}"
    );
}

#[test]
fn blur_source_cache_reclaims_and_redraws_after_idle_prune() {
    let Some((device, queue, mut renderer)) = native_renderer_with(RendererConfig {
        snapshot_idle_frames: 1,
        ..RendererConfig::default()
    }) else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let target = native_target(&device, 32, 32);
    let full = LogicalRect::new(0.0, 0.0, 32.0, 32.0);
    Rectangle::new()
        .background(Color::rgb(255, 0, 0))
        .paint(full, &mut renderer);
    renderer.paint(full, &blit_gui::blur::BackdropBlur::new(2.0));
    renderer.render(&target);
    let _ = readback_pixels(&device, &queue, &target);

    // idle release clears both the source texture and blur cache
    renderer.advance_idle();
    renderer.advance_idle();

    Rectangle::new()
        .background(Color::rgb(0, 0, 255))
        .paint(full, &mut renderer);
    renderer.paint(full, &blit_gui::blur::BackdropBlur::new(2.0));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    let center = pixel_at(&bytes, row_bytes, 16, 16);
    assert!(
        center[2] > 240 && center[0] < 10 && center[3] == 255,
        "stale source after idle prune: {center:?}"
    );
}

#[test]
fn luma8_partial_image_and_padded_stride() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let target = native_target(&device, 16, 16);
    let background = LogicalRect::new(0.0, 0.0, 16.0, 16.0);
    let mut partial = ImageData::new(ImagePixels::Static(&[200]), ImageFormat::Luma8, 1, 1);
    partial.size.width = 3;
    partial.texture_rect = Rect {
        x: 1,
        y: 0,
        width: 1,
        height: 1,
    };
    let partial = renderer.create_image(partial);
    Rectangle::new()
        .background(Color::rgb(20, 30, 40))
        .paint(background, &mut renderer);
    renderer.paint(LogicalRect::new(0.0, 8.0, 3.0, 1.0), &Image::new(&partial));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert_eq!(pixel_at(&bytes, row_bytes, 0, 8), [20, 30, 40, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 1, 8), [200, 200, 200, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 2, 8), [20, 30, 40, 255]);

    let mut padded = ImageData::new(
        ImagePixels::Static(&[10, 20, 99, 99, 30, 40, 99, 99]),
        ImageFormat::Luma8,
        2,
        2,
    );
    padded.stride_bytes = 4;
    let padded = renderer.create_image(padded);
    Rectangle::new()
        .background(Color::BLACK)
        .paint(background, &mut renderer);
    renderer.paint(LogicalRect::new(4.0, 8.0, 2.0, 2.0), &Image::new(&padded));
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert_eq!(pixel_at(&bytes, row_bytes, 4, 8), [10, 10, 10, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 5, 8), [20, 20, 20, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 4, 9), [30, 30, 30, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 5, 9), [40, 40, 40, 255]);
}

#[test]
fn backdrop_blur_shader_subrect_and_release_retained() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let target = native_target(&device, 128, 128);
    let draw = |renderer: &mut Renderer| {
        Rectangle::new()
            .background(Color::rgb(0, 0, 0))
            .paint(LogicalRect::new(0.0, 0.0, 64.0, 128.0), renderer);
        Rectangle::new()
            .background(Color::WHITE)
            .paint(LogicalRect::new(64.0, 0.0, 64.0, 128.0), renderer);
        renderer.paint(
            LogicalRect::new(32.0, 32.0, 64.0, 64.0),
            &blit_gui::blur::BackdropBlur::new(2.0),
        );
    };
    draw(&mut renderer);
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    let near = |actual: u8, expected: i32| (i32::from(actual) - expected).abs() <= 3;
    assert!(
        near(pixel_at(&bytes, row_bytes, 63, 64)[0], 85),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 63, 64)
    );
    assert!(
        near(pixel_at(&bytes, row_bytes, 64, 64)[0], 170),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 64)
    );
    assert_eq!(pixel_at(&bytes, row_bytes, 16, 16), [0, 0, 0, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 108, 108), [255, 255, 255, 255]);

    renderer.release_retained();
    draw(&mut renderer);
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert!(
        near(pixel_at(&bytes, row_bytes, 64, 64)[0], 170),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 64)
    );
    assert_eq!(pixel_at(&bytes, row_bytes, 16, 16), [0, 0, 0, 255]);
}

#[test]
fn frame_buffers_shrink_after_idle_and_reset_on_release() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let baseline = renderer.frame_buffer_sizes();
    let target = native_target(&device, 32, 32);
    let heavy = |renderer: &mut Renderer| {
        for index in 0..300 {
            Rectangle::new()
                .background(Color::rgb((index % 255) as u8, 80, 160))
                .paint(
                    LogicalRect::new((index % 10) as f32, (index / 10) as f32, 0.5, 0.5),
                    renderer,
                );
        }
    };
    heavy(&mut renderer);
    renderer.render(&target);
    assert!(
        renderer.frame_buffer_sizes()[3] > baseline[3],
        "mesh buffer did not grow"
    );
    for _ in 0..60 {
        renderer.advance_idle();
    }
    assert_eq!(renderer.frame_buffer_sizes(), baseline);

    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(0.0, 0.0, 4.0, 4.0), &mut renderer);
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert_eq!(pixel_at(&bytes, row_bytes, 1, 1), [255, 255, 255, 255]);

    heavy(&mut renderer);
    renderer.render(&target);
    assert!(renderer.frame_buffer_sizes()[3] > baseline[3]);
    renderer.release_retained();
    assert_eq!(renderer.frame_buffer_sizes(), baseline);
    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(0.0, 0.0, 4.0, 4.0), &mut renderer);
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    assert_eq!(pixel_at(&bytes, row_bytes, 1, 1), [255, 255, 255, 255]);
}

#[test]
fn backdrop_blur_mixed_regions_and_paths_in_one_frame() {
    let Some((device, queue, mut renderer)) = native_renderer() else {
        eprintln!("skipping native GPU test because no adapter is available");
        return;
    };
    let target = native_target(&device, 128, 128);
    Rectangle::new()
        .background(Color::rgb(0, 0, 0))
        .paint(LogicalRect::new(0.0, 0.0, 64.0, 128.0), &mut renderer);
    Rectangle::new()
        .background(Color::WHITE)
        .paint(LogicalRect::new(64.0, 0.0, 64.0, 128.0), &mut renderer);
    // shader path with a small read region, then compute path with a larger one
    renderer.paint(
        LogicalRect::new(48.0, 16.0, 32.0, 32.0),
        &blit_gui::blur::BackdropBlur::new(2.0),
    );
    renderer.paint(
        LogicalRect::new(48.0, 64.0, 32.0, 32.0),
        &blit_gui::blur::BackdropBlur::new(18.0),
    );
    renderer.render(&target);
    let (bytes, row_bytes) = readback_pixels(&device, &queue, &target);
    let near = |actual: u8, expected: i32| (i32::from(actual) - expected).abs() <= 4;
    assert!(
        near(pixel_at(&bytes, row_bytes, 63, 32)[0], 85),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 63, 32)
    );
    assert!(
        near(pixel_at(&bytes, row_bytes, 64, 32)[0], 170),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 32)
    );
    assert!(
        (90..=165).contains(&pixel_at(&bytes, row_bytes, 64, 80)[0]),
        "got {:?}",
        pixel_at(&bytes, row_bytes, 64, 80)
    );
    assert_eq!(pixel_at(&bytes, row_bytes, 8, 8), [0, 0, 0, 255]);
    assert_eq!(pixel_at(&bytes, row_bytes, 120, 8), [255, 255, 255, 255]);
}
