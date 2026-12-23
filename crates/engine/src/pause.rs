//! Why the appends are paused, for another thread to read while they are.
//!
//! One atomic word holds it, so reading it never holds the writer.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// What the appends are paused for. [`crate::Waits`] counts the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The RAM limit is full, and what holds it has to finish first.
    Memory,
    /// The disk is low: a save is made before more is taken.
    Save,
    /// The tables have as many files as the open file limit allows, and
    /// merges have to bring them down.
    Merges,
    /// A day is still being written.
    Days,
}

/// Says whether the appends are paused, from any thread.
#[derive(Debug, Clone)]
pub struct Pause(Arc<State>);

#[derive(Debug)]
struct State {
    origin: Instant,
    /// Zero while nothing is waited for. Else the reason in the low two
    /// bits and, above them, one more than the microseconds from `origin`
    /// to when the pause began.
    now: AtomicU64,
}

impl Default for Pause {
    fn default() -> Self {
        Self(Arc::new(State {
            origin: Instant::now(),
            now: AtomicU64::new(0),
        }))
    }
}

impl Pause {
    /// What the appends are paused for and since when, or `None` if they
    /// are not.
    #[must_use]
    pub fn now(&self) -> Option<(Reason, Instant)> {
        let now = self.0.now.load(Ordering::Relaxed);
        let since = Duration::from_micros((now >> 2).checked_sub(1)?);
        let reason = match now & 3 {
            0 => Reason::Memory,
            1 => Reason::Save,
            2 => Reason::Merges,
            _ => Reason::Days,
        };

        Some((reason, self.0.origin + since))
    }

    /// Says the appends are paused until what this returns is dropped. Then
    /// what was said before counts again, for a wait within another. Only
    /// the writer calls it.
    pub(crate) fn begin(&self, reason: Reason) -> Paused {
        let from = Instant::now();
        let since = from.saturating_duration_since(self.0.origin).as_micros();
        let since = u64::try_from(since).unwrap_or(u64::MAX >> 3);
        let now = ((since + 1) << 2) | reason as u64;
        let before = self.0.now.swap(now, Ordering::Relaxed);

        Paused {
            state: Arc::clone(&self.0),
            before,
            from,
        }
    }
}

/// A pause under way. However the wait is left, dropping it ends the pause.
pub(crate) struct Paused {
    state: Arc<State>,
    before: u64,
    pub(crate) from: Instant,
}

impl Drop for Paused {
    fn drop(&mut self) {
        self.state.now.store(self.before, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pause_is_told_until_the_wait_is_left() {
        let pause = Pause::default();
        let other = pause.clone();
        assert_eq!(other.now(), None);

        for reason in [Reason::Memory, Reason::Save, Reason::Merges, Reason::Days] {
            let before = Instant::now();
            // An error leaves the wait early.
            let failed: Result<(), ()> = (|| {
                let paused = pause.begin(reason);
                let (told, since) = other.now().ok_or(())?;
                assert_eq!(told, reason);
                assert!(since <= paused.from);
                assert!(since + Duration::from_micros(1) > before);
                Err(())
            })();
            assert!(failed.is_err());
            assert_eq!(other.now(), None);
        }

        let outer = pause.begin(Reason::Save);
        drop(pause.begin(Reason::Memory));
        assert_eq!(other.now().map(|(reason, _)| reason), Some(Reason::Save));
        drop(outer);
        assert_eq!(other.now(), None);
    }
}
