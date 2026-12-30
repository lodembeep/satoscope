//! Draws the map of a made-up chain off screen, into a picture: a way to look
//! at the drawing with no window and no index.
//!
//! `cargo run -p satoscope-ui --example picture -- map.ppm [zoom] [x y]`
//!
//! `x` and `y` are where the mouse points, in the window.

use std::sync::mpsc;

use anyhow::Context;
use satoscope_ui::draw::{Painter, lay_out};
use satoscope_ui::load::{Block, Coin, Update};
use satoscope_ui::ui::Shown;

const WIDTH: u32 = 1280;
const HEIGHT: u32 = 720;

/// 100,000 blocks over about two years, with few transactions at first. All but
/// the first of a block spend the first of an earlier block, mostly a near one.
fn made_up() -> Vec<Block> {
    let mut time = 1_231_006_505;
    let mut seed = 1_u64;
    (0..100_000)
        .map(|height| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let gap = if height == 0 {
                0
            } else {
                60 + u32::try_from(seed >> 54).unwrap_or(0)
            };
            time += gap;
            let busy = u32::try_from((seed >> 20) % 8).unwrap_or(0);
            let txs = 1 + if height > 60_000 {
                busy
            } else {
                u32::from(busy == 0)
            };
            Block {
                height,
                time,
                clock: time,
                gap,
                txs,
                out: u64::from(txs) * 5_000_000_000,
                coins: (1..txs)
                    .map(|tx| {
                        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                        let far = if (seed >> 60) == 0 { 16_384 } else { 16 };
                        let back = 1 + u32::try_from((seed >> 30) % far).unwrap_or(0);
                        Coin {
                            tx,
                            maker: (height.saturating_sub(back), 0),
                            amount: 1_000_000 + (seed >> 8) % 5_000_000_000,
                        }
                    })
                    .collect(),
            }
        })
        .collect()
}

/// Answers what the last frame asked for, as the loader would.
fn answer(shown: &mut Shown, blocks: &[Block]) {
    if let Some(asked) = shown.ask.take() {
        let coins = blocks[asked.start as usize..asked.end as usize]
            .iter()
            .map(|block| block.coins.clone())
            .collect();
        // What each pays: what it spends, and the mined coins.
        let outs = blocks[asked.start as usize..asked.end as usize]
            .iter()
            .map(|block| {
                let spent = |tx| block.coins.iter().filter(move |coin| coin.tx == tx);
                (0..block.txs)
                    .map(|tx| match tx {
                        0 => 5_000_000_000,
                        _ => spent(tx).map(|coin| coin.amount).sum(),
                    })
                    .collect()
            })
            .collect();
        shown.take(Update::Scope {
            blocks: asked,
            coins,
            outs,
        });
    }
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = args.next().context("give the picture's path")?;
    let zoom: f64 = args.next().map_or(Ok(1.0), |zoom| zoom.parse())?;
    let mouse = match (args.next(), args.next()) {
        (Some(x), Some(y)) => Some(egui::pos2(x.parse()?, y.parse()?)),
        _ => None,
    };

    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let adapter =
        pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions::default()))
            .context("no graphics card")?;
    eprintln!("Drawing on {}", adapter.get_info().name);
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))?;
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: WIDTH,
            height: HEIGHT,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let mut painter = Painter::new(&device, format);
    let context = egui::Context::default();
    context.set_visuals(egui::Visuals::dark());
    let mut shown = Shown::new(u64::MAX);
    let blocks = made_up();
    shown.take(Update::Blocks(blocks.clone()));
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1280.0, 720.0),
        )),
        ..Default::default()
    };
    // egui sizes its panels in the first frame and is right in the second.
    for frame in 0..2 {
        let (laid, _) = lay_out(&context, input.clone(), &mut shown);
        if frame == 1
            && let Some(camera) = &mut shown.camera
        {
            let size = satoscope_ui::camera::Size {
                width: 1280.0,
                height: 660.0,
            };
            camera.zoom(zoom, 1.0, 900.0, 330.0, size);
        }
        painter.draw(&device, &queue, &view, [WIDTH, HEIGHT], laid, &shown);
        answer(&mut shown, &blocks);
    }
    let mut pointed = input.clone();
    pointed.events.extend(mouse.map(egui::Event::PointerMoved));
    // The tooltip of what is pointed at shows from the frame after.
    let (laid, _) = lay_out(&context, pointed, &mut shown);
    painter.draw(&device, &queue, &view, [WIDTH, HEIGHT], laid, &shown);
    answer(&mut shown, &blocks);
    let (laid, _) = lay_out(&context, input, &mut shown);
    painter.draw(&device, &queue, &view, [WIDTH, HEIGHT], laid, &shown);

    let row = WIDTH * 4;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(row) * u64::from(HEIGHT),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row),
                rows_per_image: None,
            },
        },
        texture.size(),
    );
    queue.submit([encoder.finish()]);
    let (send, mapped) = mpsc::channel();
    buffer.map_async(wgpu::MapMode::Read, .., move |result| {
        let _ = send.send(result);
    });
    device.poll(wgpu::PollType::wait_indefinitely())?;
    mapped.recv()??;
    let mut picture = format!("P6\n{WIDTH} {HEIGHT}\n255\n").into_bytes();
    for pixel in buffer.get_mapped_range(..)?.as_chunks::<4>().0 {
        picture.extend_from_slice(&pixel[..3]);
    }
    std::fs::write(path, picture)?;

    Ok(())
}
