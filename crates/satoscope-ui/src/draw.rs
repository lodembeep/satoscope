//! Draws one frame into a texture: the window's, or one off screen.

use egui_wgpu::{Renderer, RendererOptions, ScreenDescriptor};

use crate::dots::{Dots, View};
use crate::lines::{self, Lines};
use crate::map::{Dot, MOST_BIG};
use crate::ui::{self, Mode, Shown};

/// Half a dot, in points.
const RADIUS: f32 = 2.0;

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
    input: egui::RawInput,
    shown: &mut Shown,
) -> (Laid, egui::PlatformOutput) {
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

/// Draws frames on one device.
pub struct Painter {
    dots: Dots,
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
            lines,
            scope: 0,
            egui: Renderer::new(device, format, RendererOptions::default()),
        }
    }

    /// Forgets the dots sent to the card.
    pub fn forget(&mut self) {
        self.dots.forget();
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
    ) -> Option<([u32; 4], std::ops::Range<usize>)> {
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
        self.dots.look(
            queue,
            &View {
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
                unused: 0.0,
            },
        );
        // A dot just outside still shows in part.
        let spare = span / f64::from(width) * f64::from(RADIUS * MOST_BIG * laid.scale);
        // A column may hold a dot far from its own time.
        let near = spare + shown.lay.reach();
        // Folded into rings, no transaction shows by itself.
        let range = if shown.fold_level(f64::from(laid.map.width())).is_some() {
            0..0
        } else {
            shown.map.visible(left - near, left + span + near)
        };
        // The coins of the transactions that show by themselves, and the lit
        // ones, which stay when the view is folded or far from their dots. A
        // followed path is drawn over the map, apart from the dots.
        let followed = shown.pin.is_some() && shown.mode == Mode::Transactions;
        let lit = if followed { &[] } else { &shown.lit[..] };
        let coins = {
            // A scope takes in whole blocks: not all their dots are on screen.
            let tall = part / f64::from(height) * f64::from(RADIUS * MOST_BIG * laid.scale);
            let on_screen = |dot: &Dot| {
                let (time, height) = shown.lay.spot(*dot);
                (left - spare..=left + span + spare).contains(&time)
                    && (top - tall..=top + part + tall).contains(&f64::from(height))
            };
            lines::of(
                shown.map.coins(),
                on_screen,
                lit,
                &shown.gold,
                followed,
                laid.scale,
            )
        };
        self.lines.take(device, queue, &coins);

        Some(([x, y, width, height], range))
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
            if let Some(([x, y, width, height], range)) = map {
                let [x, y, w, h] = [x, y, width, height].map(|side| side as f32);
                pass.set_viewport(x, y, w, h, 0.0, 1.0);
                pass.set_scissor_rect(x as u32, y as u32, width, height);
                self.lines.draw(&mut pass);
                self.dots.draw(&mut pass, range);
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
