struct ComputeParams {
    radius: u32,
    length: u32,
    vertical: u32,
    forward: u32,
    origin: i32,
    line_offset: i32,
    clamp_start: i32,
    clamp_end: i32,
    source_origin: vec2<i32>,
    padding: vec2<u32>,
}

@group(0) @binding(0) var<uniform> params: ComputeParams;
@group(0) @binding(1) var source: texture_2d<f32>;
@group(0) @binding(2) var destination: texture_storage_2d<rgba16float, write>;

var<workgroup> scan: array<vec4<f32>, 256>;

fn line_coord(along: i32, perpendicular: i32) -> vec2<i32> {
    if params.vertical != 0u {
        return vec2<i32>(perpendicular, along);
    }
    return vec2<i32>(along, perpendicular);
}

fn backward_sample(along: i32, line: i32) -> vec4<f32> {
    let clamped = clamp(along, params.clamp_start, params.clamp_end);
    return textureLoad(source, line_coord(clamped, line + params.line_offset) - params.source_origin, 0);
}

fn forward_sample(along: i32, line: i32) -> vec4<f32> {
    return textureLoad(source, line_coord(along, line) - params.source_origin, 0);
}

fn store(along: u32, line: u32, value: vec4<f32>) {
    textureStore(destination, line_coord(i32(along), i32(line)), value);
}

@compute @workgroup_size(256)
fn main(@builtin(local_invocation_index) tid: u32, @builtin(workgroup_id) group: vec3<u32>) {
    let line = group.x;
    let radius = i32(params.radius);
    let inverse = 1.0 / f32(params.radius + 1u);

    var partial = vec4<f32>(0.0);
    if tid <= params.radius {
        let offset = i32(tid);
        if params.forward != 0u {
            partial = forward_sample(offset, i32(line));
        } else {
            partial = backward_sample(params.origin - offset, i32(line));
        }
    }
    scan[tid] = partial;
    workgroupBarrier();
    var stride = 128u;
    loop {
        if stride == 0u {
            break;
        }
        if tid < stride {
            scan[tid] = scan[tid] + scan[tid + stride];
        }
        workgroupBarrier();
        stride = stride >> 1u;
    }
    var base = scan[0];
    if params.forward == 0u {
        base = base * inverse;
    }
    workgroupBarrier();

    let chunks = (params.length + 255u) / 256u;
    var carry = vec4<f32>(0.0);
    for (var chunk = 0u; chunk < chunks; chunk = chunk + 1u) {
        let index = chunk * 256u + tid;
        var value = vec4<f32>(0.0);
        if index < params.length {
            if index == 0u {
                value = base;
            } else {
                let position = i32(index);
                if params.forward != 0u {
                    let high = forward_sample(position + radius, i32(line));
                    let low = forward_sample(position - 1, i32(line));
                    value = high - low;
                } else {
                    let high = backward_sample(params.origin + position, i32(line));
                    let low = backward_sample(params.origin + position - radius - 1, i32(line));
                    value = (high - low) * inverse;
                }
            }
        }
        scan[tid] = value;
        workgroupBarrier();
        var offset = 1u;
        loop {
            if offset >= 256u {
                break;
            }
            var add = vec4<f32>(0.0);
            if tid >= offset {
                add = scan[tid - offset];
            }
            workgroupBarrier();
            if tid >= offset {
                scan[tid] = scan[tid] + add;
            }
            workgroupBarrier();
            offset = offset << 1u;
        }
        let last = scan[255u];
        let result = scan[tid] + carry;
        if index < params.length {
            if params.forward != 0u {
                store(index, line, result * inverse);
            } else {
                store(index, line, result);
            }
        }
        carry = carry + last;
        workgroupBarrier();
    }
}
