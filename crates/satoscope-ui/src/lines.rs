//! The coin lines on the graphics card: one curve for each, from the dot that
//! made a coin to the dot that spent it.

use std::ops::Range;

use crate::coins::Coin;
use crate::map::{Dot, Map};

/// A coin's line, and one that is faded while others are lit.
const REST: [u8; 4] = [122, 196, 242, 48];
const FADED: [u8; 4] = [122, 196, 242, 16];
/// A line on the way of the dot pointed at.
const LIT: [u8; 4] = [235, 247, 255, 235];

/// How thick the line of `amount` satoshis is, in points: a point, and more
/// with each ten times the money, up to four.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
pub fn width(amount: u64) -> f32 {
    (1.0 + 0.75 * (amount as f64 / 1e8).ln_1p() / std::f64::consts::LN_10).min(4.0) as f32
}

/// A coin on a lit way. It holds its own ends, so that it can be drawn when
/// its dots are not at hand.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lit {
    /// The dot it leaves.
    pub from: Dot,
    /// The dot it arrives at.
    pub to: Dot,
    /// Its value, in satoshis.
    pub amount: u64,
}

/// The coins at the places of `path` in [`Map::coins`], as [`Map::path`] tells
/// them.
#[must_use]
pub fn lit(map: &Map, path: &[u32]) -> Vec<Lit> {
    let dots = map.dots();

    path.iter()
        .filter_map(|&at| {
            let coin = map.coins().get(at as usize)?;

            Some(Lit {
                from: *dots.get(coin.from as usize)?,
                to: *dots.get(coin.to as usize)?,
                amount: coin.amount,
            })
        })
        .collect()
}

/// The lines of the coins with a dot on screen at either end, for a screen of
/// `scale` pixels to the point. `shown` holds every dot that may be on screen,
/// and `on_screen` tells which are. The `lit` coins come last and bright,
/// wherever their ends are, and all others fade while there are any.
#[must_use]
pub fn of(
    map: &Map,
    shown: Range<usize>,
    on_screen: impl Fn(&Dot) -> bool,
    lit: &[Lit],
    scale: f32,
) -> Vec<Line> {
    let coins = map.coins();
    let dots = map.dots();
    let line = |coin: &Coin, colour| {
        Some(Line {
            from: *dots.get(coin.from as usize)?,
            to: *dots.get(coin.to as usize)?,
            width: width(coin.amount) * scale,
            colour,
        })
    };
    let seen = |line: &Line| on_screen(&line.from) || on_screen(&line.to);
    let rest = if lit.is_empty() { REST } else { FADED };

    // Those spent by a dot of `shown`, which `coins` holds side by side.
    let first = coins.partition_point(|coin| (coin.to as usize) < shown.start);
    let end = coins.partition_point(|coin| (coin.to as usize) < shown.end);
    let mut lines: Vec<Line> = coins[first..end]
        .iter()
        .filter_map(|coin| line(coin, rest))
        .filter(seen)
        .collect();
    // Those made by one and spent after them all.
    for dot in shown.clone() {
        let Ok(dot) = u32::try_from(dot) else { break };
        lines.extend(
            map.spent_from(dot)
                .filter(|coin| coin.to as usize >= shown.end)
                .filter_map(|coin| line(coin, rest))
                .filter(seen),
        );
    }
    lines.extend(lit.iter().map(|coin| Line {
        from: coin.from,
        to: coin.to,
        width: width(coin.amount) * scale,
        colour: LIT,
    }));

    lines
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
                        0 => Uint32, 1 => Float32, 2 => Float32,
                        3 => Uint32, 4 => Float32, 5 => Float32,
                        6 => Float32, 7 => Unorm8x4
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
    use crate::load::Block;

    /// Four blocks of one transaction each: the second spends the first's
    /// coin, the third the second's, and the fourth one more of the first's.
    fn map() -> Map {
        let spends = [None, Some(0), Some(1), Some(0)];
        let blocks: Vec<Block> = (0..)
            .zip(spends)
            .map(|(height, maker): (u32, Option<u32>)| Block {
                height,
                time: 1_000 + height * 600,
                gap: if height == 0 { 0 } else { 600 },
                txs: 1,
                out: 0,
                coins: maker
                    .into_iter()
                    .map(|maker| crate::load::Coin {
                        tx: 0,
                        maker: (maker, 0),
                        amount: 100_000_000,
                    })
                    .collect(),
            })
            .collect();
        let mut map = Map::new(100);
        map.add(&blocks);

        map
    }

    /// The times at the ends of each line, and whether it is lit.
    fn ends(lines: &[Line]) -> Vec<(u32, u32, bool)> {
        lines
            .iter()
            .map(|line| (line.from.time, line.to.time, line.colour == LIT))
            .collect()
    }

    #[test]
    fn a_coin_with_an_end_in_view_has_a_line() {
        let map = map();

        // Only the second is in view: what it spends, and what spends it.
        assert_eq!(
            ends(&of(&map, 1..2, |dot| dot.time == 1_600, &[], 1.0)),
            [(1_000, 1_600, false), (1_600, 2_200, false)]
        );
        // The third: the coin of the first passes over it and is left out.
        let third = of(&map, 2..3, |dot| dot.time == 2_200, &[], 1.0);
        assert_eq!(ends(&third), [(1_600, 2_200, false)]);
        assert_eq!(of(&map, 0..0, |_| true, &[], 1.0), []);
    }

    #[test]
    fn a_dot_off_screen_brings_no_line() {
        let map = map();

        // All four are of blocks in view, but none or one is on screen.
        assert_eq!(of(&map, 0..4, |_| false, &[], 1.0), []);
        assert_eq!(
            ends(&of(&map, 0..4, |dot| dot.time == 2_800, &[], 1.0)),
            [(1_000, 2_800, false)]
        );
        // A lit way is drawn whole all the same.
        let path = lit(&map, &map.path(2, 500));
        assert_eq!(of(&map, 0..4, |_| false, &path, 1.0).len(), 2);
    }

    #[test]
    fn the_coins_on_a_path_are_lit_and_the_others_faded() {
        let map = map();
        let path = lit(&map, &map.path(2, 500));

        let lines = of(&map, 0..4, |_| true, &path, 1.0);

        let bright: Vec<_> = ends(&lines).into_iter().filter(|line| line.2).collect();
        assert_eq!(bright, [(1_600, 2_200, true), (1_000, 1_600, true)]);
        assert!(lines[..3].iter().all(|line| line.colour == FADED));
    }

    #[test]
    fn more_money_makes_a_thicker_line_up_to_four_points() {
        assert!((width(0) - 1.0).abs() < 1e-6);
        assert!(width(100_000_000) < width(5_000_000_000));
        assert!((width(u64::MAX) - 4.0).abs() < 1e-6);
    }
}
