//! The dots on the graphics card: one square per transaction, cut round.

use crate::map::Dot;

/// The part of the map on screen, as `dots.wgsl` reads it.
#[repr(C)]
#[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct View {
    /// The left edge: whole Unix seconds.
    pub left: u32,
    /// The rest of the left edge, in seconds.
    pub left_rest: f32,
    /// Pixels a second takes across.
    pub pixels_per_second: f32,
    /// The height at the top edge.
    pub top: f32,
    /// Pixels the whole height takes.
    pub pixels_per_height: f32,
    /// Half a dot, in pixels.
    pub radius: f32,
    /// The map's size in pixels.
    pub size: [f32; 2],
    /// The seconds of a column on the way from and on the way to, and how much
    /// of the way is done: see [`crate::axes::Lay`].
    pub column_from: u32,
    pub column_to: u32,
    pub done: f32,
    /// The chain is drawn up to here, in Unix seconds.
    pub until: u32,
    /// Not 0: all dots are one size.
    pub flat: u32,
    /// The size of the whole is a multiple of 8 bytes, as the shader has it.
    pub pad: u32,
}

/// The most dots: what fits in the largest buffer every card must take,
/// 256 MiB.
pub const MOST: usize = (1 << 28) / size_of::<Dot>();

/// Dots the buffer has room for when it is made.
const FIRST_ROOM: usize = 4096;

/// The pipeline and the buffer of the dots.
pub struct Dots {
    pipeline: wgpu::RenderPipeline,
    view: wgpu::Buffer,
    bound: wgpu::BindGroup,
    buffer: wgpu::Buffer,
    room: usize,
    /// How many dots the buffer holds.
    held: usize,
}

fn buffer(device: &wgpu::Device, room: usize) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("dots"),
        size: (room * size_of::<Dot>()) as u64,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

impl Dots {
    /// The dots for textures of `format`.
    #[must_use]
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("dots.wgsl"));
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("dots"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: size_of::<Dot>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Uint32, 1 => Float32, 2 => Float32, 3 => Uint32,
                        4 => Float32, 5 => Uint32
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
        let view = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("view"),
            size: size_of::<View>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bound = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("view"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: view.as_entire_binding(),
            }],
        });

        Self {
            pipeline,
            view,
            bound,
            buffer: buffer(device, FIRST_ROOM),
            room: FIRST_ROOM,
            held: 0,
        }
    }

    /// The part of the map on screen as the card has it, for what is drawn
    /// with the same view.
    #[must_use]
    pub fn view(&self) -> &wgpu::Buffer {
        &self.view
    }

    /// Forgets the dots sent, so that the next [`Dots::take`] sends all.
    pub fn forget(&mut self) {
        self.held = 0;
    }

    /// Sends the dots it does not hold yet: `dots` only grows, except after
    /// [`Dots::forget`].
    pub fn take(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, dots: &[Dot]) {
        if dots.len() > self.room {
            self.room = dots.len().next_power_of_two().min(MOST).max(dots.len());
            self.buffer = buffer(device, self.room);
            self.held = 0;
        }
        if let Some(new) = dots.get(self.held..).filter(|new| !new.is_empty()) {
            let start = (self.held * size_of::<Dot>()) as u64;
            queue.write_buffer(&self.buffer, start, bytemuck::cast_slice(new));
        }
        self.held = dots.len();
    }

    /// Sets the part of the map the next draw shows.
    pub fn look(&self, queue: &wgpu::Queue, view: &View) {
        queue.write_buffer(&self.view, 0, bytemuck::bytes_of(view));
    }

    /// Draws the dots of `range` into a pass whose viewport is the map.
    pub fn draw(&self, pass: &mut wgpu::RenderPass<'_>, range: std::ops::Range<usize>) {
        let end = u32::try_from(range.end.min(self.held)).unwrap_or(u32::MAX);
        let start = u32::try_from(range.start).unwrap_or(u32::MAX).min(end);
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.bound, &[]);
        pass.set_vertex_buffer(0, self.buffer.slice(..));
        pass.draw(0..4, start..end);
    }
}
