struct View {
    // The left edge of the map, in Unix seconds: the whole part and the rest.
    left: u32,
    left_rest: f32,
    pixels_per_second: f32,
    // The top edge, as a height from 0 to 1.
    top: f32,
    pixels_per_height: f32,
    radius: f32,
    size: vec2<f32>,
}

@group(0) @binding(0) var<uniform> view: View;

struct Out {
    @builtin(position) position: vec4<f32>,
    @location(0) from_middle: vec2<f32>,
}

@vertex
fn vertex(
    @builtin(vertex_index) corner: u32,
    @location(0) time: u32,
    @location(1) offset: f32,
    @location(2) height: f32,
) -> Out {
    // Whole seconds are subtracted as integers: a float cannot hold them.
    let seconds = f32(bitcast<i32>(time - view.left)) + offset - view.left_rest;
    let middle = vec2<f32>(
        seconds * view.pixels_per_second,
        (height - view.top) * view.pixels_per_height,
    );
    let from_middle = vec2<f32>(f32(corner & 1u), f32(corner >> 1u)) * 2.0 - 1.0;
    let pixel = middle + from_middle * view.radius;
    var out: Out;
    out.position = vec4<f32>(
        pixel.x / view.size.x * 2.0 - 1.0,
        1.0 - pixel.y / view.size.y * 2.0,
        0.0,
        1.0,
    );
    out.from_middle = from_middle;
    return out;
}

@fragment
fn fragment(in: Out) -> @location(0) vec4<f32> {
    let cover = 1.0 - smoothstep(0.6, 1.0, length(in.from_middle));
    return vec4<f32>(0.48, 0.77, 0.95, cover * 0.85);
}
