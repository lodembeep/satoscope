//! The coin lines on the graphics card: one curve for each, from the dot that
//! made a coin to the dot that spent it.

use crate::coins::Coin;
use crate::map::Dot;

/// A coin with a dot on screen, and one that only passes through: its dots are
/// both elsewhere.
const REST: [u8; 4] = [122, 196, 242, 56];
const PASSING: [u8; 4] = [122, 196, 242, 12];
/// The same while others are lit.
const FADED: [u8; 4] = [122, 196, 242, 18];
const PASSING_FADED: [u8; 4] = [122, 196, 242, 5];
/// A line on the way of the dot pointed at.
const LIT: [u8; 4] = [235, 247, 255, 235];
/// A line of a searched address, or of the address row pointed at.
const GOLDEN: [u8; 4] = [255, 196, 92, 235];

/// As many lines on screen as show at full strength.
const CLEAR: usize = 3_000;

/// `colour` among `many` lines on screen: past [`CLEAR`] each is that much
/// fainter, so that all of them together give no more light and a busy stretch
/// does not close into a wall.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn fainter([r, g, b, alpha]: [u8; 4], many: usize) -> [u8; 4] {
    let part = CLEAR as f32 / many.max(CLEAR) as f32;

    [r, g, b, (f32::from(alpha) * part).round().max(1.0) as u8]
}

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

/// The lines of the coins, for a screen of `scale` pixels to the point.
/// `on_screen` tells which dots are. The coins that only pass through come
/// first and faint, then those with a dot on screen, then the `lit` ones,
/// bright. The others fade while there are any lit, and each is fainter the
/// more lines there are. None is left out.
#[must_use]
pub fn of(
    coins: &[Coin],
    on_screen: impl Fn(&Dot) -> bool,
    lit: &[Coin],
    gold: &[Gold],
    scale: f32,
) -> Vec<Line> {
    let line = |coin: &Coin, colour| Line {
        from: coin.from,
        to: coin.to,
        width: width(coin.amount) * scale,
        colour,
    };
    let (passing, rest) = if lit.is_empty() && gold.is_empty() {
        (PASSING, REST)
    } else {
        (PASSING_FADED, FADED)
    };
    let seen = |coin: &&Coin| on_screen(&coin.from) || on_screen(&coin.to);
    let many = coins.iter().filter(seen).count();
    let (passing, rest) = (fainter(passing, many), fainter(rest, many));

    coins
        .iter()
        .filter(|coin| !seen(coin))
        .map(|coin| line(coin, passing))
        .chain(coins.iter().filter(seen).map(|coin| line(coin, rest)))
        .chain(lit.iter().map(|coin| line(coin, LIT)))
        .chain(gold.iter().map(|gold| Line {
            from: gold.from,
            to: gold.to,
            width: gold.width * scale,
            colour: GOLDEN,
        }))
        .collect()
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

/// The corners of the strip that makes one curve: two at each end of each of
/// its 32 pieces.
const CORNERS: u32 = 2 * (32 + 1);

/// The most lines: what fits in the largest buffer every card must take,
/// 256 MiB.
pub const MOST: usize = (1 << 28) / size_of::<Line>();

/// Lines the buffer has room for when it is made.
const FIRST_ROOM: usize = 4096;

/// The pipeline and the buffer of the lines.
pub struct Lines {
    pipeline: wgpu::RenderPipeline,
    bound: wgpu::BindGroup,
    buffer: wgpu::Buffer,
    room: usize,
    /// How many lines the buffer holds.
    held: usize,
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
        let bound = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("lines view"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: view.as_entire_binding(),
            }],
        });

        Self {
            pipeline,
            bound,
            buffer: buffer(device, FIRST_ROOM),
            room: FIRST_ROOM,
            held: 0,
        }
    }

    /// Takes the lines the next draw shows, in the order they are drawn. Past
    /// [`MOST`], the rest is left out.
    pub fn take(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, lines: &[Line]) {
        let lines = &lines[..lines.len().min(MOST)];
        if lines.len() > self.room {
            self.room = lines.len().next_power_of_two().min(MOST);
            self.buffer = buffer(device, self.room);
        }
        if !lines.is_empty() {
            queue.write_buffer(&self.buffer, 0, bytemuck::cast_slice(lines));
        }
        self.held = lines.len();
    }

    /// Draws the lines into a pass whose viewport is the map.
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>) {
        let Ok(held) = u32::try_from(self.held) else {
            return;
        };
        if held == 0 {
            return;
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.bound, &[]);
        pass.set_vertex_buffer(0, self.buffer.slice(..));
        pass.draw(0..CORNERS, 0..held);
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

    /// The times at the ends of each line, and whether it is lit.
    fn ends(lines: &[Line]) -> Vec<(u32, u32, bool)> {
        lines
            .iter()
            .map(|line| (line.from.time, line.to.time, line.colour == LIT))
            .collect()
    }

    #[test]
    fn many_lines_are_each_fainter_and_all_are_drawn() {
        let coins: Vec<Coin> = (0..6_000).map(|time| coin(time, time + 1)).collect();

        let few = of(&coins[..CLEAR], |_| true, &[], &[], 1.0);
        assert_eq!(few[0].colour, REST);

        let many = of(&coins, |_| true, &coins[..1], &[], 1.0);
        assert_eq!(many.len(), coins.len() + 1);
        assert_eq!(many[0].colour[3], FADED[3] / 2);
        // A lit line stays as it is.
        assert_eq!(many[coins.len()].colour, LIT);
    }

    #[test]
    fn a_coin_that_only_passes_is_faint_and_drawn_under_the_others() {
        let coins = [coin(1, 2), coin(2, 3)];

        let lines = of(&coins, |dot| dot.time == 3, &[], &[], 1.0);

        assert_eq!(ends(&lines), [(1, 2, false), (2, 3, false)]);
        assert_eq!((lines[0].colour, lines[1].colour), (PASSING, REST));
        // The other way about, the order turns with them.
        let lines = of(&coins, |dot| dot.time == 1, &[], &[], 1.0);
        assert_eq!(ends(&lines), [(2, 3, false), (1, 2, false)]);
    }

    #[test]
    fn lit_coins_are_drawn_last_and_the_others_faded() {
        let coins = [coin(1, 2), coin(2, 3)];

        let lines = of(&coins, |dot| dot.time == 1, &[coin(7, 9)], &[], 1.0);

        assert_eq!(ends(&lines), [(2, 3, false), (1, 2, false), (7, 9, true)]);
        assert_eq!((lines[0].colour, lines[1].colour), (PASSING_FADED, FADED));
    }

    #[test]
    fn gold_lines_are_drawn_last_and_fade_the_others() {
        let gold = Gold {
            from: coin(4, 5).from,
            to: coin(4, 5).to,
            width: 2.0,
        };

        let lines = of(&[coin(1, 2)], |_| true, &[], &[gold], 2.0);

        assert_eq!(lines[0].colour, FADED);
        assert_eq!(lines[1].colour, GOLDEN);
        assert!((lines[1].width - 4.0).abs() < 1e-6);
    }

    #[test]
    fn more_money_makes_a_thicker_line_up_to_four_points() {
        assert!((width(0) - 1.0).abs() < 1e-6);
        assert!(width(100_000_000) < width(5_000_000_000));
        assert!((width(u64::MAX) - 4.0).abs() < 1e-6);
    }
}
