//! Draws one frame into a texture: the window's, or one off screen.

use egui_wgpu::{Renderer, RendererOptions, ScreenDescriptor};

use crate::dots::{Dots, View};
use crate::lines::{self, Lines, Look};
use crate::map::{Dot, MOST_BIG, RADIUS};
use crate::ui::{self, Shown};

/// Behind the map.
const BACKGROUND: wgpu::Color = wgpu::Color {
    r: 0.075,
    g: 0.08,
    b: 0.09,
    a: 1.0,
};

/// What egui laid out for one frame.
pub struct Laid {
    /// Its shapes, as triangles.
    pub shapes: Vec<egui::ClippedPrimitive>,
    /// The textures it made or dropped.
    pub textures: egui::TexturesDelta,
    /// Pixels per point of the screen.
    pub scale: f32,
    /// Where the map goes, in points.
    pub map: egui::Rect,
    /// How soon egui wants another frame, for what moves by itself.
    pub again: std::time::Duration,
}

/// Lays out one frame.
pub fn lay_out(
    context: &egui::Context,
    mut input: egui::RawInput,
    shown: &mut Shown,
) -> (Laid, egui::PlatformOutput) {
    shown.come_back(&mut input);
    let mut map = egui::Rect::NOTHING;
    let out = context.run_ui(input, |ui| map = ui::panels(ui, shown));
    let shapes = context.tessellate(out.shapes, out.pixels_per_point);
    let again = out
        .viewport_output
        .get(&egui::ViewportId::ROOT)
        .map_or(std::time::Duration::MAX, |viewport| viewport.repaint_delay);
    let laid = Laid {
        shapes,
        textures: out.textures_delta,
        scale: out.pixels_per_point,
        map,
        again,
    };

    (laid, out.platform_output)
}

/// What of the map to draw.
struct Drawn {
    /// Where, in pixels: left, top, width and height.
    viewport: [u32; 4],
    /// The dots of the scope.
    dots: std::ops::Range<usize>,
    /// The dots of a play that are not read.
    bare: [std::ops::Range<usize>; 2],
}

/// Draws frames on one device.
pub struct Painter {
    dots: Dots,
    /// The places of the dots of a play, read or not.
    bare: Dots,
    /// Which of them the card has.
    bare_id: u64,
    lines: Lines,
    egui: Renderer,
    /// The map's scope whose dots the card has.
    scope: u64,
}

impl Painter {
    /// A painter for textures of `format`.
    #[must_use]
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let dots = Dots::new(device, format);
        let lines = Lines::new(device, format, dots.view());

        Self {
            dots,
            bare: Dots::new(device, format),
            bare_id: 0,
            lines,
            scope: 0,
            egui: Renderer::new(device, format, RendererOptions::default()),
        }
    }

    /// Forgets the dots sent to the card.
    pub fn forget(&mut self) {
        self.dots.forget();
        self.bare.forget();
        self.lines.forget();
    }

    /// Sets the card up to draw the map of `shown` where `laid` has it.
    /// Returns the map's viewport and the dots to draw, if there are any.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )]
    fn map(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        size: [u32; 2],
        laid: &Laid,
        shown: &Shown,
    ) -> Option<Drawn> {
        let camera = shown.camera.as_ref()?;
        let pixel = |points: f32, most: u32| (points * laid.scale).round().clamp(0.0, most as f32);
        let x = pixel(laid.map.min.x, size[0]) as u32;
        let y = pixel(laid.map.min.y, size[1]) as u32;
        let width = pixel(laid.map.max.x, size[0]) as u32 - x;
        let height = pixel(laid.map.max.y, size[1]) as u32 - y;
        if width == 0 || height == 0 {
            return None;
        }
        let (left, span) = camera.times();
        let (top, part) = camera.heights();
        let left = left.max(0.0);
        if shown.map.scope_id() != self.scope {
            self.scope = shown.map.scope_id();
            self.dots.forget();
        }
        self.dots.take(device, queue, shown.map.dots());
        let seen = View {
            left: left as u32,
            left_rest: left.fract() as f32,
            pixels_per_second: (f64::from(width) / span) as f32,
            top: top as f32,
            pixels_per_height: (f64::from(height) / part) as f32,
            radius: RADIUS * laid.scale,
            size: [width as f32, height as f32],
            column_from: shown.lay.from.column(),
            column_to: shown.lay.to.column(),
            done: shown.lay.done,
            // All of it, outside a play.
            until: shown.until() as u32,
            flat: u32::from(!shown.settings.sizes),
            pad: 0,
        };
        self.dots.look(queue, &seen);
        // A dot just outside still shows in part.
        let spare = span / f64::from(width) * f64::from(RADIUS * MOST_BIG * laid.scale);
        // A column may hold a dot far from its own time.
        let near = spare + shown.lay.reach();
        // Folded into rings, no transaction shows by itself.
        let folded = shown.fold_level(f64::from(laid.map.width())).is_some();
        let range = if folded || !shown.settings.dots {
            0..0
        } else {
            shown.map.visible(left - near, left + span + near)
        };
        // The places of the dots not read show too.
        let bare = if shown.settings.dots && shown.shows_bare() {
            if shown.bare.id != self.bare_id {
                self.bare_id = shown.bare.id;
                self.bare.forget();
            }
            self.bare.take(device, queue, &shown.bare.dots);
            self.bare.look(queue, &seen);
            let need = shown.map.blocks_in(left - near, left + span + near);
            shown.bare.around(&shown.map, need, shown.map.held())
        } else {
            [0..0, 0..0]
        };
        // The coins of the transactions that show by themselves, and the lit
        // ones, which stay when the view is folded or far from their dots.
        // A scope takes in whole blocks: not all their dots are on screen.
        let tall = part / f64::from(height) * f64::from(RADIUS * MOST_BIG * laid.scale);
        let on_screen = |dot: &Dot| {
            let (time, height) = shown.lay.spot(*dot);
            (left - spare..=left + span + spare).contains(&time)
                && (top - tall..=top + part + tall).contains(&f64::from(height))
        };
        // Those of the scope, or the biggest of a busy view. Without them, a
        // followed thread still shows.
        let (id, coins) = shown.map.drawn_coins();
        let coins = if shown.settings.lines { coins } else { &[] };
        let over = !shown.lit.is_empty() || !shown.gold.is_empty();
        self.lines.take(
            device,
            queue,
            id,
            coins,
            &lines::over(&shown.lit, &shown.gold, laid.scale),
            Look::of(coins, on_screen, over),
            laid.scale,
        );

        Some(Drawn {
            viewport: [x, y, width, height],
            dots: range,
            bare,
        })
    }

    /// Draws `laid` and the map into `view`, which is `size` pixels. Every frame laid out
    /// must come here: egui panics if its textures are dropped unused.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )]
    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        view: &wgpu::TextureView,
        size: [u32; 2],
        mut laid: Laid,
        shown: &Shown,
    ) {
        let screen = ScreenDescriptor {
            size_in_pixels: size,
            pixels_per_point: laid.scale,
        };
        let map = self.map(device, queue, size, &laid, shown);
        for (id, deltas) in &laid.textures.set {
            for delta in deltas {
                self.egui.update_texture(device, queue, *id, delta);
            }
        }
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let before = self
            .egui
            .update_buffers(device, queue, &mut encoder, &laid.shapes, &screen);
        {
            let mut pass = encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(BACKGROUND),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                })
                .forget_lifetime();
            if let Some(Drawn {
                viewport: [x, y, width, height],
                dots,
                bare,
            }) = map
            {
                let [x, y, w, h] = [x, y, width, height].map(|side| side as f32);
                pass.set_viewport(x, y, w, h, 0.0, 1.0);
                pass.set_scissor_rect(x as u32, y as u32, width, height);
                self.lines.draw(&mut pass);
                for range in bare {
                    self.bare.draw(&mut pass, range);
                }
                self.dots.draw(&mut pass, dots);
                pass.set_viewport(0.0, 0.0, size[0] as f32, size[1] as f32, 0.0, 1.0);
                pass.set_scissor_rect(0, 0, size[0], size[1]);
            }
            self.egui.render(&mut pass, &laid.shapes, &screen);
        }
        queue.submit(before.into_iter().chain([encoder.finish()]));
        for id in &laid.textures.free {
            self.egui.free_texture(id);
        }
        laid.textures.clear();
    }
}
