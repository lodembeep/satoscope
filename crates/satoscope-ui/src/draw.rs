//! Draws one frame into a texture: the window's, or one off screen.

use egui_wgpu::{Renderer, RendererOptions, ScreenDescriptor};

/// Behind the map.
const BACKGROUND: wgpu::Color = wgpu::Color {
    r: 0.006,
    g: 0.007,
    b: 0.009,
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
}

/// Lays out one frame of `panels`.
pub fn lay_out(
    context: &egui::Context,
    input: egui::RawInput,
    panels: impl FnMut(&mut egui::Ui),
) -> (Laid, egui::PlatformOutput) {
    let out = context.run_ui(input, panels);
    let shapes = context.tessellate(out.shapes, out.pixels_per_point);
    let laid = Laid {
        shapes,
        textures: out.textures_delta,
        scale: out.pixels_per_point,
    };

    (laid, out.platform_output)
}

/// Draws frames on one device.
pub struct Painter {
    egui: Renderer,
}

impl Painter {
    /// A painter for textures of `format`.
    #[must_use]
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        Self {
            egui: Renderer::new(device, format, RendererOptions::default()),
        }
    }

    /// Draws `laid` into `view`, which is `size` pixels. Every frame laid out
    /// must come here: egui panics if its textures are dropped unused.
    pub fn draw(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        view: &wgpu::TextureView,
        size: [u32; 2],
        mut laid: Laid,
    ) {
        let screen = ScreenDescriptor {
            size_in_pixels: size,
            pixels_per_point: laid.scale,
        };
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
            self.egui.render(&mut pass, &laid.shapes, &screen);
        }
        queue.submit(before.into_iter().chain([encoder.finish()]));
        for id in &laid.textures.free {
            self.egui.free_texture(id);
        }
        laid.textures.clear();
    }
}
