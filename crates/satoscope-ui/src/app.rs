//! The window: winit's events, and the surface drawn into.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::Context;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, OwnedDisplayHandle};
use winit::window::{Window, WindowId};

use crate::draw::{Painter, lay_out};
use crate::load::{Loader, Update};
use crate::map::DOT_BYTES;
use crate::ui::Shown;

/// The window and what draws into it.
struct Open {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    queue: wgpu::Queue,
    painter: Painter,
    input: egui_winit::State,
    /// When egui wants the next frame, if nothing happens before.
    again: Option<Instant>,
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
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .context("the graphics card cannot draw into the window")?;
        // The colours are given as the screen shows them: a surface that
        // converts them again would wash them out.
        let formats = surface.get_capabilities(&adapter).formats;
        if let Some(plain) = formats.into_iter().find(|format| !format.is_srgb()) {
            config.format = plain;
        }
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
            again: None,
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

    fn draw(&mut self, context: &egui::Context, shown: &mut Shown) {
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
        let (laid, output) = lay_out(context, input, shown);
        self.input.handle_platform_output(&self.window, output);
        // Too far ahead to add to the clock means never.
        self.again = Instant::now().checked_add(laid.again);
        if laid.again == Duration::ZERO {
            self.again = None;
            self.window.request_redraw();
        }
        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        self.painter.draw(
            &self.device,
            &self.queue,
            &view,
            [self.config.width, self.config.height],
            laid,
            shown,
        );
        self.window.pre_present_notify();
        self.queue.present(frame);
    }
}

struct App {
    display: OwnedDisplayHandle,
    context: egui::Context,
    shown: Shown,
    updates: Receiver<Update>,
    open: Option<Open>,
    failed: Option<anyhow::Error>,
}

impl App {
    /// Takes in what the loader has sent.
    fn take(&mut self) {
        while let Ok(update) = self.updates.try_recv() {
            if self.shown.take(update)
                && let Some(open) = &mut self.open
            {
                open.painter.forget();
            }
        }
    }
}

/// The loader sent something.
#[derive(Debug)]
struct Sent;

impl ApplicationHandler<Sent> for App {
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

    fn user_event(&mut self, _: &ActiveEventLoop, _: Sent) {
        self.take();
        if let Some(open) = &self.open {
            open.window.request_redraw();
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(open) = &mut self.open else {
            return;
        };
        if open.again.is_some_and(|again| again <= Instant::now()) {
            open.again = None;
            open.window.request_redraw();
        }
        event_loop.set_control_flow(open.again.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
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
            WindowEvent::RedrawRequested => open.draw(&self.context, &mut self.shown),
            _ => {}
        }
    }
}

/// What to show: an index, or why none can be.
pub enum Source {
    /// The index folder, and the memory the window may use.
    Index { folder: PathBuf, ram_bytes: u64 },
    /// What is wrong with the settings.
    Missing(String),
}

/// Opens the window and runs until it is closed.
///
/// # Errors
///
/// Returns an error if there is no screen or no graphics card to draw on.
pub fn run(source: Source) -> anyhow::Result<()> {
    let event_loop = EventLoop::<Sent>::with_user_event()
        .build()
        .context("no screen to open a window on")?;
    let (send, updates) = mpsc::channel();
    let (mut shown, mut loader) = (Shown::new(0), None);
    match source {
        Source::Missing(why) => shown.waiting = Some(why),
        Source::Index { folder, ram_bytes } => {
            // Half for the reader of the index, half for the dots.
            let most = usize::try_from(ram_bytes / 2 / DOT_BYTES).unwrap_or(usize::MAX);
            shown = Shown::new(most.min(crate::dots::MOST));
            let wake = event_loop.create_proxy();
            loader = Some(Loader::spawn(folder, ram_bytes / 2, send, move || {
                // It fails once the window is closed.
                let _ = wake.send_event(Sent);
            }));
        }
    }
    let mut app = App {
        display: event_loop.owned_display_handle(),
        context: egui::Context::default(),
        shown,
        updates,
        open: None,
        failed: None,
    };
    app.context.set_visuals(egui::Visuals::dark());
    event_loop.run_app(&mut app)?;
    drop(loader);

    app.failed.map_or(Ok(()), Err)
}
