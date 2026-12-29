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

// The pieces a curve is cut into, as `lines.rs` counts them.
const PIECES: f32 = 32.0;

struct Out {
    @builtin(position) position: vec4<f32>,
    // Pixels from the middle of the line.
    @location(0) across: f32,
    @location(1) half_width: f32,
    @location(2) colour: vec4<f32>,
}

// Where a dot is, in pixels of the map.
fn place(time: u32, offset: f32, height: f32) -> vec2<f32> {
    // Whole seconds are subtracted as integers: a float cannot hold them.
    let seconds = f32(bitcast<i32>(time - view.left)) + offset - view.left_rest;
    return vec2<f32>(
        seconds * view.pixels_per_second,
        (height - view.top) * view.pixels_per_height,
    );
}

@vertex
fn vertex(
    @builtin(vertex_index) index: u32,
    @location(0) from_time: u32,
    @location(1) from_offset: f32,
    @location(2) from_height: f32,
    @location(3) to_time: u32,
    @location(4) to_offset: f32,
    @location(5) to_height: f32,
    @location(6) width: f32,
    @location(7) colour: vec4<f32>,
) -> Out {
    var a = place(from_time, from_offset, from_height);
    var b = place(to_time, to_offset, to_height);
    // An end far off screen is brought near the edge, so that the part in
    // view stays smooth.
    a.x = max(a.x, -0.25 * view.size.x);
    b.x = min(b.x, 1.25 * view.size.x);
    // A curve that leaves and arrives level, as in a git graph.
    let middle = (a.x + b.x) * 0.5;
    let t = f32(index / 2u) / PIECES;
    let u = 1.0 - t;
    let point = vec2<f32>(
        u * u * u * a.x + 3.0 * u * t * middle + t * t * t * b.x,
        (u * u * u + 3.0 * u * u * t) * a.y + (3.0 * u * t * t + t * t * t) * b.y,
    );
    var along = vec2<f32>(
        3.0 * u * u * (middle - a.x) + 3.0 * t * t * (b.x - middle),
        6.0 * u * t * (b.y - a.y),
    );
    // Both ends at the same place across: straight up or down.
    if length(along) < 0.001 {
        along = vec2<f32>(0.0, select(1.0, -1.0, b.y < a.y));
    }
    along = normalize(along);
    let side = f32(index & 1u) * 2.0 - 1.0;
    let half_width = width * 0.5;
    // One pixel more on each side, for a soft edge.
    let across = side * (half_width + 1.0);
    let pixel = point + vec2<f32>(-along.y, along.x) * across;
    var out: Out;
    out.position = vec4<f32>(
        pixel.x / view.size.x * 2.0 - 1.0,
        1.0 - pixel.y / view.size.y * 2.0,
        0.0,
        1.0,
    );
    out.across = across;
    out.half_width = half_width;
    out.colour = colour;
    return out;
}

@fragment
fn fragment(in: Out) -> @location(0) vec4<f32> {
    let cover = clamp(in.half_width + 0.5 - abs(in.across), 0.0, 1.0);
    return vec4<f32>(in.colour.rgb, in.colour.a * cover);
}
