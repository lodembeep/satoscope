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
    // The seconds of a column on the way from and to, and the part done.
    column_from: u32,
    column_to: u32,
    done: f32,
    // The chain is drawn up to here, in Unix seconds: all of it but in a warp.
    until: u32,
    // Not 0: all dots are one size.
    flat: u32,
}

@group(0) @binding(0) var<uniform> view: View;

struct Out {
    @builtin(position) position: vec4<f32>,
    @location(0) from_middle: vec2<f32>,
    @location(1) @interpolate(flat) mined: u32,
}

// Where a dot stands with columns of `column` seconds: seconds from the left
// edge, and the height. As `Axes::spot` in `axes.rs`.
fn spot(clock: u32, order: f32, column: u32) -> vec2<f32> {
    var start = clock;
    var within = 0.0;
    var rise = max(order, 0.0);
    if column > 0u {
        let into = clock % column;
        start = clock - into;
        let spread = select(order, 0.5, order < 0.0);
        within = f32(column) * (0.5 + 0.8 * (spread - 0.5));
        rise = f32(into) / f32(column);
    }
    // Whole seconds are subtracted as integers: a float cannot hold them.
    let seconds = f32(bitcast<i32>(start - view.left)) + within - view.left_rest;
    return vec2<f32>(seconds, 0.95 - 0.9 * rise);
}

@vertex
fn vertex(
    @builtin(vertex_index) corner: u32,
    @location(0) clock: u32,
    @location(2) order: f32,
    @location(4) big: f32,
    @location(5) mined: u32,
) -> Out {
    let dot = mix(
        spot(clock, order, view.column_from),
        spot(clock, order, view.column_to),
        view.done,
    );
    let middle = vec2<f32>(
        dot.x * view.pixels_per_second,
        (dot.y - view.top) * view.pixels_per_height,
    );
    let from_middle = vec2<f32>(f32(corner & 1u), f32(corner >> 1u)) * 2.0 - 1.0;
    // A transaction not come yet in a warp has no size.
    let sized = select(big, 1.0, view.flat != 0u);
    let radius = select(view.radius * sized, 0.0, clock > view.until);
    let pixel = middle + from_middle * radius;
    var out: Out;
    out.position = vec4<f32>(
        pixel.x / view.size.x * 2.0 - 1.0,
        1.0 - pixel.y / view.size.y * 2.0,
        0.0,
        1.0,
    );
    out.from_middle = from_middle;
    out.mined = mined;
    return out;
}

@fragment
fn fragment(in: Out) -> @location(0) vec4<f32> {
    let cover = 1.0 - smoothstep(0.6, 1.0, length(in.from_middle));
    // Newly mined coins are green, as `MINED` in `address.rs`.
    let colour = select(vec3<f32>(0.48, 0.77, 0.95), vec3<f32>(0.55, 0.84, 0.59), in.mined != 0u);
    return vec4<f32>(colour, cover * 0.85);
}
