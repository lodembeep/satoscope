//! The sync, on a thread and a runtime of its own beside the window. The
//! window never calls into it: it asks it to stop and reads its status, and
//! the sync only ever writes that status, so neither waits for the other.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ingest::command::EngineArgs;
use ingest::follow::{self, Config, SettingsError, follow_engine};
use tokio::sync::oneshot;

use crate::status::Status;

/// Under the window, a save starts at least this often while blocks come in,
/// so that the map grows steadily.
pub const SAVE_EVERY: Duration = Duration::from_secs(5);

/// What the sync is started with.
#[derive(Debug)]
pub struct Plan {
    /// The settings of `sync`.
    pub args: EngineArgs,
    /// The part of the memory entered that is the sync's, in GB.
    pub memory_gb: u64,
}

/// The status as the sync last wrote it.
pub type Shared = Arc<Mutex<Status>>;

/// Says that the sync has ended and calls `wake`, when dropped: however the
/// thread ends.
struct Ending<W: Fn()> {
    status: Shared,
    ended: Arc<AtomicBool>,
    wake: W,
}

impl<W: Fn()> Drop for Ending<W> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.status
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .failed("the sync stopped on a panic".to_owned());
        }
        // Set before the wake: the thread is still running as it wakes.
        self.ended.store(true, Ordering::Release);
        (self.wake)();
    }
}

/// A sync that runs. Dropping it asks it to stop and waits until it has
/// saved.
#[derive(Debug)]
pub struct Syncer {
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    ended: Arc<AtomicBool>,
    status: Shared,
}

impl Syncer {
    /// Starts to sync as `plan` says. `wake` is called after each change of
    /// `status`, and once more when the thread ends.
    ///
    /// # Panics
    ///
    /// Panics if the system cannot start a thread.
    pub fn spawn(plan: Plan, status: Shared, wake: impl Fn() + Clone + Send + 'static) -> Self {
        let (stop, stopped) = oneshot::channel();
        let shared = status.clone();
        let ended = Arc::new(AtomicBool::new(false));
        let ending = ended.clone();
        let thread = thread::Builder::new()
            .name("sync".to_owned())
            .spawn(move || {
                let _ending = Ending {
                    status: shared.clone(),
                    ended: ending,
                    wake: wake.clone(),
                };
                let result = run(&plan, shared.clone(), stopped, wake);
                let mut status = shared.lock().unwrap_or_else(PoisonError::into_inner);
                match result {
                    Ok(()) => status.stopped(),
                    Err(why) => status.failed(why),
                }
            })
            .expect("a thread for the sync");

        Self {
            stop: Some(stop),
            thread: Some(thread),
            ended,
            status,
        }
    }

    /// Asks the sync to save what it has indexed and end.
    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            self.status
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .stopping();
            // It fails if the sync has already ended.
            let _ = stop.send(());
        }
    }

    /// Whether the thread has ended.
    #[must_use]
    pub fn ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }
}

impl Drop for Syncer {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("The sync stopped on a panic.");
        }
    }
}

/// Syncs until it is done, fails or is asked to stop. What went wrong comes
/// back as the text to show.
fn run(
    plan: &Plan,
    status: Shared,
    stopped: oneshot::Receiver<()>,
    wake: impl Fn() + Send + 'static,
) -> Result<(), String> {
    let config = Config::from_args(&plan.args, plan.memory_gb, Some(SAVE_EVERY)).map_err(
        |error| match error {
            SettingsError::Memory(_) => format!(
                "{error} (the sync has {} GB of the memory entered, the window the rest)",
                plan.memory_gb
            ),
            _ => error.to_string(),
        },
    )?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let stop = async move {
        // An error means the window is gone, which stops the sync too.
        let _ = stopped.await;
    };
    let show = move |event: follow::Event<'_>| {
        status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(&event, Instant::now());
        wake();
    };
    runtime
        .block_on(follow_engine(
            config,
            &plan.args.folder,
            plan.args.coinjoin_min,
            stop,
            show,
        ))
        .map(|_| ())
        .map_err(|error| chain(&error))
}

/// An error and what caused it, on one line.
fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        // Many errors already say what caused them.
        let said = next.to_string();
        if !text.contains(&said) {
            text.push_str(": ");
            text.push_str(&said);
        }
        cause = next.source();
    }

    text
}
