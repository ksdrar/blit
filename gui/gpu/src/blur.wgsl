struct BlurParams {
    radius: i32,
    clip: u32,
    target_origin: vec2<i32>,
    source_origin: vec2<i32>,
    stage_origin: vec2<i32>,
    stage_size: vec2<u32>,
}

@group(1) @binding(0) var<uniform> params: BlurParams;
@group(2) @binding(0) var stage: texture_2d<f32>;
@group(2) @binding(1) var original: texture_2d<f32>;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corners = array(vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0), vec2(1.0, 1.0));
    return vec4(corners[index], 0.0, 1.0);
}

fn blur_axis(center: vec2<i32>, max_coord: vec2<i32>, horizontal: bool) -> vec4<f32> {
    let radius = params.radius;
    var sum = vec4<f32>(0.0);
    for (var d = -radius; d <= radius; d = d + 1) {
        let weight = f32(radius + 1 - abs(d));
        var offset = vec2<i32>(d, 0);
        if (!horizontal) {
            offset = vec2<i32>(0, d);
        }
        let coord = clamp(center + offset, vec2<i32>(0), max_coord);
        sum += textureLoad(stage, coord, 0) * weight;
    }
    let norm = f32((radius + 1) * (radius + 1));
    return sum / norm;
}

@fragment
fn horizontal(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let local = vec2<i32>(position.xy);
    let frame = local + params.target_origin;
    let center = frame - params.source_origin;
    let max_coord = vec2<i32>(textureDimensions(stage)) - vec2<i32>(1);
    return blur_axis(center, max_coord, true);
}

@fragment
fn vertical(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let pos = vec2<i32>(position.xy);
    let center = pos - params.stage_origin;
    let max_coord = vec2<i32>(params.stage_size) - vec2<i32>(1);
    let blurred = blur_axis(center, max_coord, false);
    let center_color = textureLoad(original, pos - params.source_origin, 0);
    let coverage = clip_coverage(position.xy, params.clip);
    return mix(center_color, blurred, coverage);
}

@fragment
fn composite(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let pos = vec2<i32>(position.xy);
    let blurred = textureLoad(stage, pos - params.stage_origin, 0);
    let center_color = textureLoad(original, pos - params.source_origin, 0);
    let coverage = clip_coverage(position.xy, params.clip);
    return mix(center_color, blurred, coverage);
}
