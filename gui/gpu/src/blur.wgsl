struct BlurParams {
    radius: i32,
    clip: u32,
    origin: vec2<i32>,
}

@group(1) @binding(0) var<uniform> params: BlurParams;
@group(2) @binding(0) var stage: texture_2d<f32>;
@group(2) @binding(1) var original: texture_2d<f32>;

@vertex
fn vertex(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corners = array(vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0), vec2(1.0, 1.0));
    return vec4(corners[index], 0.0, 1.0);
}

fn blur_axis(position: vec2<i32>, horizontal: bool) -> vec4<f32> {
    let radius = params.radius;
    let dims = vec2<i32>(textureDimensions(stage));
    var sum = vec4<f32>(0.0);
    for (var d = -radius; d <= radius; d = d + 1) {
        let weight = f32(radius + 1 - abs(d));
        var offset = vec2<i32>(d, 0);
        if (!horizontal) {
            offset = vec2<i32>(0, d);
        }
        let coord = clamp(position + offset, vec2<i32>(0), dims - vec2<i32>(1));
        sum += textureLoad(stage, coord, 0) * weight;
    }
    let norm = f32((radius + 1) * (radius + 1));
    return sum / norm;
}

@fragment
fn horizontal(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    return blur_axis(vec2<i32>(position.xy), true);
}

@fragment
fn vertical(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let pos = vec2<i32>(position.xy);
    let blurred = blur_axis(pos, false);
    let center = textureLoad(original, pos, 0);
    let coverage = clip_coverage(position.xy, params.clip);
    return mix(center, blurred, coverage);
}

@fragment
fn composite(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let pos = vec2<i32>(position.xy);
    let blurred = textureLoad(stage, pos - params.origin, 0);
    let center = textureLoad(original, pos, 0);
    let coverage = clip_coverage(position.xy, params.clip);
    return mix(center, blurred, coverage);
}
