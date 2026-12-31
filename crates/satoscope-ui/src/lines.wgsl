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
    // The chain is drawn up to here, in Unix seconds: all of it but in a play.
    until: u32,
}

@group(0) @binding(0) var<uniform> view: View;

// How the lines of the scope show, as `Look` in `lines.rs`.
struct Look {
    passing: f32,
    rest: f32,
    // The pieces a curve is cut into.
    pieces: f32,
}

@group(0) @binding(1) var<uniform> look: Look;

// Whether a dot at `at` shows on the map, be it in part.
fn shows(at: vec2<f32>) -> bool {
    let spare = vec2<f32>(view.radius * 3.0);
    return all(at >= -spare) && all(at <= view.size + spare);
}

struct Out {
    @builtin(position) position: vec4<f32>,
    // Pixels from the middle of the line.
    @location(0) across: f32,
    @location(1) half_width: f32,
    @location(2) colour: vec4<f32>,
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

// Where a dot is, in pixels of the map.
fn place(clock: u32, order: f32) -> vec2<f32> {
    let dot = mix(
        spot(clock, order, view.column_from),
        spot(clock, order, view.column_to),
        view.done,
    );
    return vec2<f32>(
        dot.x * view.pixels_per_second,
        (dot.y - view.top) * view.pixels_per_height,
    );
}

@vertex
fn vertex(
    @builtin(vertex_index) index: u32,
    @location(0) from_clock: u32,
    @location(2) from_order: f32,
    @location(6) to_clock: u32,
    @location(8) to_order: f32,
    @location(12) width: f32,
    @location(13) colour: vec4<f32>,
) -> Out {
    var a = place(from_clock, from_order);
    var b = place(to_clock, to_order);
    // A line of the scope comes with no strength of its own.
    var solid = colour.a;
    if solid == 0.0 {
        solid = select(look.passing, look.rest, shows(a) || shows(b));
    }
    // In a play a line grows from its maker, to reach the spender at the
    // spender's time.
    let growing = view.until < to_clock;
    var drawn = 1.0;
    var tip = 0.0;
    if growing {
        let come = max(view.until, from_clock) - from_clock;
        drawn = f32(come) / f32(max(to_clock - from_clock, 1u));
        tip = mix(a.x, b.x, drawn);
    }
    // An end far off screen is brought near the edge, so that the part in
    // view stays smooth.
    a.x = max(a.x, -0.25 * view.size.x);
    b.x = min(b.x, 1.25 * view.size.x);
    // Where the far end was brought in, the tip still keeps up.
    if growing && b.x - a.x > 1.0 {
        drawn = clamp((tip - a.x) / (b.x - a.x), 0.0, 1.0);
    }
    // A curve that leaves and arrives level, as in a git graph.
    let middle = (a.x + b.x) * 0.5;
    let t = f32(index / 2u) / look.pieces * drawn;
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
    // A line whose maker has not come yet is not there.
    out.colour = vec4<f32>(colour.rgb, select(solid, 0.0, from_clock > view.until));
    return out;
}

@fragment
fn fragment(in: Out) -> @location(0) vec4<f32> {
    let cover = clamp(in.half_width + 0.5 - abs(in.across), 0.0, 1.0);
    return vec4<f32>(in.colour.rgb, in.colour.a * cover);
}
