//! The window: winit's events, and the surface drawn into.

use bitcoin::Network;
use ingest::single_fetch::PeerBlocks;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use ingest::follow;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{
    ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy, OwnedDisplayHandle,
};
use winit::window::{Window, WindowId};

use crate::draw::{Painter, lay_out};
use crate::load::{Loader, Update};
use crate::machine;
use crate::status::Status;
use crate::syncer::{Plan, Syncer};
use crate::texts::Texts;
use crate::ui::Shown;

/// The window and what draws into it.
struct Open {
    /// The kind of graphics card that draws.
    card: wgpu::DeviceType,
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
            card: adapter.get_info().device_type,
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
    /// What fetches the written addresses, on mainnet.
    texts: Option<Texts>,
    /// What reads the index, if there is one.
    loader: Option<Loader>,
    display: OwnedDisplayHandle,
    context: egui::Context,
    shown: Shown,
    updates: Receiver<Update>,
    proxy: EventLoopProxy<Wake>,
    /// The sync to start once there is a window.
    plan: Option<Plan>,
    sync: Option<Syncer>,
    /// Whether the window is to close once the sync has saved.
    closing: bool,
    open: Option<Open>,
    failed: Option<anyhow::Error>,
    /// The memory entered in GB, and whether the index is on a disk that
    /// turns, where it can be told.
    entered: Option<(u64, Option<bool>)>,
}

impl App {
    /// Closes the window, once the sync has saved what it has.
    fn close(&mut self, event_loop: &ActiveEventLoop) {
        self.closing = true;
        match &mut self.sync {
            Some(sync) if !sync.ended() => {
                sync.stop();
                // Shown now: the sync may send nothing while it saves.
                self.take();
                if let Some(open) = &self.open {
                    open.window.request_redraw();
                }
            }
            _ => event_loop.exit(),
        }
    }

    /// Takes in what the loader and the sync have to say.
    fn take(&mut self) {
        if let Some(status) = &self.shown.sync_status {
            let line = status.lock().unwrap_or_else(PoisonError::into_inner).line();
            self.shown.sync = line;
        }
        while let Ok(update) = self.updates.try_recv() {
            if self.shown.take(update)
                && let Some(open) = &mut self.open
            {
                open.painter.forget();
            }
        }
        if let (Some(bytes), Some(loader)) = (self.shown.save.take(), &self.loader) {
            loader.save(bytes);
        }
    }
}

/// Something to look at from another thread.
#[derive(Debug)]
enum Wake {
    /// The loader or the sync has something new.
    New,
    /// Ctrl+C was pressed, or the program was asked to end.
    Stop,
}

impl ApplicationHandler<Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.open.is_some() {
            return;
        }
        match Open::new(event_loop, self.display.clone(), &self.context) {
            Ok(open) => {
                open.window.request_redraw();
                if let Some((memory_gb, turns)) = self.entered {
                    self.shown.machine = machine::warning(memory_gb, open.card, turns);
                }
                self.open = Some(open);
                // Only now: with no window there is nothing to watch it in.
                if let (Some(plan), Some(status)) = (self.plan.take(), &self.shown.sync_status) {
                    let proxy = self.proxy.clone();
                    let wake = move || {
                        // It fails once the window is closed.
                        let _ = proxy.send_event(Wake::New);
                    };
                    self.sync = Some(Syncer::spawn(plan, status.clone(), wake));
                }
            }
            Err(error) => {
                self.failed = Some(error);
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, wake: Wake) {
        self.take();
        match wake {
            Wake::Stop => self.close(event_loop),
            Wake::New => {
                if self.closing && self.sync.as_ref().is_none_or(Syncer::ended) {
                    event_loop.exit();
                }
            }
        }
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
            WindowEvent::CloseRequested => self.close(event_loop),
            WindowEvent::Resized(size) => {
                open.resize(size.width, size.height);
                open.window.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                open.draw(&self.context, &mut self.shown);
                // What the frame found it has no dots for.
                if let Some(loader) = &self.loader {
                    if let Some(blocks) = self.shown.ask.take() {
                        loader.ask(blocks);
                    }
                    if let Some((blocks, most)) = self.shown.ask_busy.take() {
                        loader.ask_busy(blocks, most);
                    }
                    if let Some(at) = self.shown.ask_path.take() {
                        loader.ask_path(at);
                    }
                    if let Some(at) = self.shown.ask_card.take() {
                        loader.ask_card(at);
                    }
                    if let Some(at) = self.shown.ask_tree.take() {
                        loader.ask_tree(at);
                    }
                    if let Some(text) = self.shown.ask_search.take() {
                        loader.ask_search(text);
                    }
                    if let Some((text, after)) = self.shown.ask_newer.take() {
                        loader.ask_newer(text, after);
                    }
                    if let Some(blocks) = self.shown.ask_flows.take() {
                        loader.ask_flows(blocks);
                    }
                    if let Some(ids) = self.shown.ask_history.take() {
                        loader.ask_history(ids);
                    }
                }
                if let (Some(ids), Some(texts)) = (self.shown.ask_texts.take(), &self.texts) {
                    texts.ask(ids);
                }
                if let (Some(at), Some(texts)) = (self.shown.ask_txid.take(), &self.texts) {
                    texts.ask_txid(at);
                }
            }
            _ => {}
        }
    }
}

/// The public peers to fetch addresses from: `None` if no seed answered.
fn seeds() -> Option<PeerBlocks> {
    let peers = ingest::peers::from_dns_seeds();

    (!peers.is_empty()).then(|| PeerBlocks::new(peers, Network::Bitcoin.magic()))
}

/// What to show: an index, or why none can be.
pub enum Source {
    /// The index folder, and the memory the window may use.
    Index {
        folder: PathBuf,
        ram_bytes: u64,
        /// The memory entered, in GB: for the window and the sync.
        memory_gb: u64,
        /// The sync to run, or why there is none.
        sync: Result<Box<Plan>, String>,
    },
    /// What is wrong with the settings.
    Missing(String),
}

/// Listens for Ctrl+C, and `SIGTERM` on Linux, for as long as the program
/// runs: not on the sync's runtime, which ends with the sync.
fn listen(proxy: EventLoopProxy<Wake>) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    thread::Builder::new()
        .name("signals".to_owned())
        .spawn(move || {
            runtime.block_on(async {
                loop {
                    follow::asked_to_stop().await;
                    if proxy.send_event(Wake::Stop).is_err() {
                        break;
                    }
                }
            });
        })?;

    Ok(())
}

/// Opens the window and runs until it is closed. What is switched in it is
/// kept in the file `settings`, if there is a place for one.
///
/// # Errors
///
/// Returns an error if there is no screen or no graphics card to draw on.
pub fn run(source: Source, settings: Option<PathBuf>) -> anyhow::Result<()> {
    let event_loop = EventLoop::<Wake>::with_user_event()
        .build()
        .context("no screen to open a window on")?;
    let (send, updates) = mpsc::channel();
    let (mut shown, mut loader, mut plan) = (Shown::new(0), None, None);
    let mut texts = None;
    // The memory entered, and whether the index is on a disk that turns.
    let mut entered = None;
    match source {
        Source::Missing(why) => shown.waiting = Some(why),
        Source::Index {
            folder,
            ram_bytes,
            memory_gb,
            sync,
        } => {
            // A sixteenth for the blocks the written addresses are read in,
            // an eighth for what the loader keeps of the blocks it read, and
            // the rest in the reader of the index, which serves both, and
            // the map.
            let for_texts = ram_bytes / 16;
            let half = ram_bytes / 2 - for_texts - ram_bytes / 8;
            shown = Shown::new(half);
            shown.screensaver = true;
            entered = Some((memory_gb, machine::turns(&folder)));
            let wake = event_loop.create_proxy();
            let started = Loader::spawn(folder, ram_bytes / 2, send.clone(), move || {
                // It fails once the window is closed.
                let _ = wake.send_event(Wake::New);
            });
            // Only mainnet has seeds to ask.
            let mainnet = sync
                .as_ref()
                .map_or(true, |plan| plan.args.network == Network::Bitcoin);
            if mainnet {
                let wake = event_loop.create_proxy();
                let wake = move || {
                    let _ = wake.send_event(Wake::New);
                };
                texts = Some(Texts::spawn(started.reader(), for_texts, seeds, send, wake));
            } else {
                shown.addresses.trouble = Some("no peers on this network");
            }
            loader = Some(started);
            match sync {
                Ok(sync) => {
                    let status = Status::new(sync.args.last_height);
                    shown.sync_status = Some(Arc::new(Mutex::new(status)));
                    plan = Some(*sync);
                }
                Err(why) => shown.sync = why,
            }
        }
    }
    if let Some(path) = settings {
        shown.keep_settings_in(path);
    }
    let mut app = App {
        display: event_loop.owned_display_handle(),
        context: egui::Context::default(),
        shown,
        updates,
        proxy: event_loop.create_proxy(),
        plan,
        loader,
        texts,
        sync: None,
        closing: false,
        open: None,
        failed: None,
        entered,
    };
    app.context.set_visuals(egui::Visuals::dark());
    listen(event_loop.create_proxy())?;
    event_loop.run_app(&mut app)?;
    // Waits for the sync to save, if it still runs.
    drop(app.sync.take());
    drop(app.loader.take());

    app.failed.map_or(Ok(()), Err)
}
