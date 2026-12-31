//! The coin lines on the graphics card: one curve for each, from the dot that
//! made a coin to the dot that spent it.

use crate::coins::Coin;
use crate::map::Dot;

/// The colour of a line of the scope: the card picks how solid it is.
const COIN: [u8; 4] = [122, 196, 242, 0];
/// How solid the line of a coin with a dot on screen is, and of one that only
/// passes through: its dots are both elsewhere.
const REST: u8 = 56;
const PASSING: u8 = 12;
/// The same while others are lit.
const FADED: u8 = 18;
const PASSING_FADED: u8 = 5;
/// A line on the way of the dot pointed at.
const LIT: [u8; 4] = [235, 247, 255, 235];
/// A line of a searched address, or of the address row pointed at.
const GOLDEN: [u8; 4] = [255, 196, 92, 235];

/// As many lines on screen as show at full strength.
const CLEAR: usize = 3_000;

/// A line drawn in gold, between two dots.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gold {
    pub from: Dot,
    pub to: Dot,
    /// In points.
    pub width: f32,
}

/// How thick the line of `amount` satoshis is, in points: a point, and more
/// with each ten times the money, up to four.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
pub fn width(amount: u64) -> f32 {
    (1.0 + 0.75 * (amount as f64 / 1e8).ln_1p() / std::f64::consts::LN_10).min(4.0) as f32
}

/// The line of a coin of the scope, for a screen of `scale` pixels to the
/// point. Its strength is the card's to pick: see [`Look`].
#[must_use]
pub fn line(coin: &Coin, scale: f32) -> Line {
    Line {
        from: coin.from,
        to: coin.to,
        width: width(coin.amount) * scale,
        colour: COIN,
    }
}

/// The `lit` lines and the `gold` ones, drawn over those of the scope.
#[must_use]
pub fn over(lit: &[Coin], gold: &[Gold], scale: f32) -> Vec<Line> {
    lit.iter()
        .map(|coin| Line {
            colour: LIT,
            ..line(coin, scale)
        })
        .chain(gold.iter().map(|gold| Line {
            from: gold.from,
            to: gold.to,
            width: gold.width * scale,
            colour: GOLDEN,
        }))
        .collect()
}

/// The most coins looked at to tell how many lines are on screen.
const COUNTED: usize = 20_000;

/// How the lines of the scope show.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Look {
    /// How solid a line is that only passes through, both its dots elsewhere.
    passing: f32,
    /// How solid one with a dot on screen is.
    rest: f32,
    /// The pieces a curve is cut into: fewer, the more lines there are.
    pieces: f32,
    spare: f32,
}

impl Look {
    /// For the `coins` of a scope, of which `on_screen` tells which dots
    /// show. The others fade while any are `over` them, and each is fainter
    /// the more lines are on screen. None is left out. Of very many coins,
    /// only every so many is looked at.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn of(coins: &[Coin], on_screen: impl Fn(&Dot) -> bool, over: bool) -> Self {
        let every = coins.len().div_ceil(COUNTED).max(1);
        let seen = coins
            .iter()
            .step_by(every)
            .filter(|coin| on_screen(&coin.from) || on_screen(&coin.to))
            .count();
        let (passing, rest) = if over {
            (PASSING_FADED, FADED)
        } else {
            (PASSING, REST)
        };
        let fainter = CLEAR as f32 / (seen * every).max(CLEAR) as f32;
        let solid = |alpha: u8| (f32::from(alpha) / 255.0 * fainter).max(1.0 / 255.0);

        Self {
            passing: solid(passing),
            rest: solid(rest),
            pieces: pieces(coins.len()) as f32,
            spare: 0.0,
        }
    }
}

/// The pieces each of `lines` curves is cut into.
fn pieces(lines: usize) -> u32 {
    match lines {
        0..=100_000 => 32,
        100_001..=400_000 => 16,
        _ => 8,
    }
}

/// One line, as `lines.wgsl` reads it.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Line {
    /// The dot it leaves.
    pub from: Dot,
    /// The dot it arrives at.
    pub to: Dot,
    /// How thick it is, in pixels.
    pub width: f32,
    /// Its colour and how solid it is.
    pub colour: [u8; 4],
}

/// The most lines: what fits in the largest buffer every card must take,
/// 256 MiB.
pub const MOST: usize = (1 << 28) / size_of::<Line>();

/// Lines the buffer has room for when it is made.
const FIRST_ROOM: usize = 4096;

/// The pipeline and the buffer of the lines.
pub struct Lines {
    pipeline: wgpu::RenderPipeline,
    bound: wgpu::BindGroup,
    /// The lines of the scope, which stay on the card while it lasts.
    scope: Held,
    /// Those drawn over them, sent anew each time.
    over: Held,
    look: wgpu::Buffer,
    /// The pieces of a curve, as `look` has them.
    pieces: u32,
    /// The scope and the scale of the lines the card has.
    of: (u64, u32),
}

/// Lines on the card.
struct Held {
    buffer: wgpu::Buffer,
    room: usize,
    /// How many lines the buffer holds.
    count: usize,
}

impl Held {
    fn new(device: &wgpu::Device) -> Self {
        Self {
            buffer: buffer(device, FIRST_ROOM),
            room: FIRST_ROOM,
            count: 0,
        }
    }

    /// Makes room for `count` lines. True if the lines it held are gone.
    fn fit(&mut self, device: &wgpu::Device, count: usize) -> bool {
        if count <= self.room {
            return false;
        }
        self.room = count.next_power_of_two().min(MOST);
        self.buffer = buffer(device, self.room);
        self.count = 0;

        true
    }

    /// Sends `lines` to go after those held.
    fn add(&mut self, queue: &wgpu::Queue, lines: &[Line]) {
        if lines.is_empty() {
            return;
        }
        let at = (self.count * size_of::<Line>()) as u64;
        queue.write_buffer(&self.buffer, at, bytemuck::cast_slice(lines));
        self.count += lines.len();
    }
}

fn buffer(device: &wgpu::Device, room: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("lines"),
        size: (room * size_of::<Line>()) as u64,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

impl Lines {
    /// The lines for textures of `format`, seen through the same `view` as the
    /// dots.
    #[must_use]
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat, view: &wgpu::Buffer) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("lines.wgsl"));
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("lines"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: size_of::<Line>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Uint32, 1 => Float32, 2 => Float32, 3 => Uint32,
                        4 => Float32, 5 => Uint32, 6 => Uint32, 7 => Float32,
                        8 => Float32, 9 => Uint32, 10 => Float32, 11 => Uint32,
                        12 => Float32, 13 => Unorm8x4
                    ],
                })],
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
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let look = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("lines look"),
            size: size_of::<Look>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bound = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lines view"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: view.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: look.as_entire_binding(),
                },
            ],
        });

        Self {
            pipeline,
            bound,
            scope: Held::new(device),
            over: Held::new(device),
            look,
            pieces: 32,
            of: (0, 0),
        }
    }

    /// Takes the coins of the scope `scope`, which are only ever added to,
    /// and the lines that go over them. Only those the card does not have are
    /// sent. Past [`MOST`], the rest is left out.
    #[allow(clippy::too_many_arguments)]
    pub fn take(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scope: u64,
        coins: &[Coin],
        over: &[Line],
        look: Look,
        scale: f32,
    ) {
        let coins = &coins[..coins.len().min(MOST)];
        let of = (scope, scale.to_bits());
        if of != self.of || coins.len() < self.scope.count {
            self.of = of;
            self.scope.count = 0;
        }
        self.scope.fit(device, coins.len());
        let new: Vec<Line> = coins[self.scope.count..]
            .iter()
            .map(|coin| line(coin, scale))
            .collect();
        self.scope.add(queue, &new);

        let over = &over[..over.len().min(MOST)];
        self.over.count = 0;
        self.over.fit(device, over.len());
        self.over.add(queue, over);

        self.pieces = pieces(coins.len());
        queue.write_buffer(&self.look, 0, bytemuck::bytes_of(&look));
    }

    /// Forgets the lines sent to the card.
    pub fn forget(&mut self) {
        self.scope.count = 0;
        self.over.count = 0;
    }

    /// Draws the lines into a pass whose viewport is the map.
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>) {
        for lines in [&self.scope, &self.over] {
            let Ok(count) = u32::try_from(lines.count) else {
                continue;
            };
            if count == 0 {
                continue;
            }
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bound, &[]);
            pass.set_vertex_buffer(0, lines.buffer.slice(..));
            // The corners of the strip that makes one curve: two at each end
            // of each of its pieces.
            pass.draw(0..2 * (self.pieces + 1), 0..count);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coin(from: u32, to: u32) -> Coin {
        let dot = |time| Dot {
            clock: time,
            time,
            offset: 0.0,
            order: 0.0,
            big: 1.0,
            mined: 0,
        };

        Coin {
            maker: (from, 0),
            spender: (to, 0),
            from: dot(from),
            to: dot(to),
            amount: 100_000_000,
        }
    }

    fn solid(alpha: u8) -> f32 {
        f32::from(alpha) / 255.0
    }

    #[test]
    fn many_lines_are_each_fainter() {
        let coins: Vec<Coin> = (0..6_000).map(|time| coin(time, time + 1)).collect();

        let few = Look::of(&coins[..CLEAR], |_| true, false);
        assert!((few.rest - solid(REST)).abs() < 1e-6);

        let many = Look::of(&coins, |_| true, true);
        assert!((many.rest - solid(FADED) / 2.0).abs() < 1e-6);
        // Those off screen do not count.
        let off = Look::of(&coins, |_| false, false);
        assert!((off.passing - solid(PASSING)).abs() < 1e-6);
    }

    #[test]
    fn of_very_many_coins_a_part_tells_how_many_show() {
        let coins: Vec<Coin> = (0..60_000).map(|time| coin(time, time + 1)).collect();

        let look = Look::of(&coins, |dot| dot.time < 30_000, false);

        assert!((look.rest - solid(REST) / 10.0).abs() < 1e-4);
    }

    #[test]
    fn lit_lines_and_then_the_gold_go_over_the_others() {
        let gold = Gold {
            from: coin(4, 5).from,
            to: coin(4, 5).to,
            width: 2.0,
        };

        let lines = over(&[coin(7, 9)], &[gold], 2.0);

        assert_eq!(lines[0].colour, LIT);
        assert_eq!(lines[1].colour, GOLDEN);
        assert!((lines[1].width - 4.0).abs() < 1e-6);
        assert_eq!(line(&coin(1, 2), 1.0).colour, COIN);
    }

    #[test]
    fn more_money_makes_a_thicker_line_up_to_four_points() {
        assert!((width(0) - 1.0).abs() < 1e-6);
        assert!(width(100_000_000) < width(5_000_000_000));
        assert!((width(u64::MAX) - 4.0).abs() < 1e-6);
    }
}
