//! The window: winit's events, and the surface drawn into.

use std::sync::Arc;

use anyhow::Context;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop, OwnedDisplayHandle};
use winit::window::{Window, WindowId};

use crate::draw::{Painter, lay_out};
use crate::ui::{self, Shown};

/// The window and what draws into it.
struct Open {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    queue: wgpu::Queue,
    painter: Painter,
    input: egui_winit::State,
}

impl Open {
    fn new(
        event_loop: &ActiveEventLoop,
        display: OwnedDisplayHandle,
        context: &egui::Context,
    ) -> anyhow::Result<Self> {
        let window = Window::default_attributes()
            .with_title("Satoscope")
            .with_inner_size(LogicalSize::new(1280.0, 720.0));
        let window = Arc::new(event_loop.create_window(window)?);

        let instance = wgpu::Instance::new(
            wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(display)),
        );
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            compatible_surface: Some(&surface),
            ..Default::default()
        }))
        .context("no graphics card can draw into the window")?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))?;
        let size = window.inner_size();
        let config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .context("the graphics card cannot draw into the window")?;
        surface.configure(&device, &config);

        let painter = Painter::new(&device, config.format);
        let input = egui_winit::State::new(
            context.clone(),
            egui::ViewportId::ROOT,
            &window,
            None,
            None,
            Some(device.limits().max_texture_dimension_2d as usize),
        );

        Ok(Self {
            window,
            surface,
            config,
            device,
            queue,
            painter,
            input,
        })
    }

    /// Takes the window's new size. A minimised window has none.
    fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    fn draw(&mut self, context: &egui::Context, shown: &Shown) {
        let size = self.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) => frame,
            wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                // The surface cannot be set up again while a frame is held.
                drop(frame);
                self.surface.configure(&self.device, &self.config);
                self.window.request_redraw();
                return;
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                self.window.request_redraw();
                return;
            }
            _ => return,
        };
        let input = self.input.take_egui_input(&self.window);
        let (laid, output) = lay_out(context, input, |ui| ui::panels(ui, shown));
        self.input.handle_platform_output(&self.window, output);
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.painter.draw(
            &self.device,
            &self.queue,
            &view,
            [self.config.width, self.config.height],
            laid,
        );
        self.window.pre_present_notify();
        self.queue.present(frame);
    }
}

struct App {
    display: OwnedDisplayHandle,
    context: egui::Context,
    shown: Shown,
    open: Option<Open>,
    failed: Option<anyhow::Error>,
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.open.is_some() {
            return;
        }
        match Open::new(event_loop, self.display.clone(), &self.context) {
            Ok(open) => {
                open.window.request_redraw();
                self.open = Some(open);
            }
            Err(error) => {
                self.failed = Some(error);
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(open) = &mut self.open else {
            return;
        };
        // egui sees every event first.
        if open.input.on_window_event(&open.window, &event).repaint {
            open.window.request_redraw();
        }
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                open.resize(size.width, size.height);
                open.window.request_redraw();
            }
            WindowEvent::RedrawRequested => open.draw(&self.context, &self.shown),
            _ => {}
        }
    }
}

/// Opens the window and runs until it is closed.
///
/// # Errors
///
/// Returns an error if there is no screen or no graphics card to draw on.
pub fn run() -> anyhow::Result<()> {
    let event_loop = EventLoop::new().context("no screen to open a window on")?;
    let mut app = App {
        display: event_loop.owned_display_handle(),
        context: egui::Context::default(),
        shown: Shown {
            status: "No index is read yet.".to_string(),
        },
        open: None,
        failed: None,
    };
    event_loop.run_app(&mut app)?;

    app.failed.map_or(Ok(()), Err)
}
