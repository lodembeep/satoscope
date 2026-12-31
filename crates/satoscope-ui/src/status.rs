//! What the sync in the window is doing, as the line in the bottom bar. No
//! window is needed, so all of it is tested.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use ingest::follow::Event;
use ingest::sync::{PauseReason, WritingNow};

/// The time the rate of blocks is taken over: long enough that a big block or
/// a save does not make it jump.
const PACE_WINDOW: Duration = Duration::from_secs(60);

/// What the run is at.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum State {
    #[default]
    Connecting,
    Headers,
    Syncing,
    Saving,
    /// Past the last height: the days and groups are written.
    Closing,
    UpToDate,
    Paused(PauseReason),
    Retrying(String),
    Failed(String),
    Stopping,
    Stopped,
}

/// The state of the sync, kept up to date from its events.
#[derive(Debug, Default, Clone)]
pub struct Status {
    /// The height the run stops at, if it does.
    last_height: Option<usize>,
    state: State,
    /// The last header, while those arrive.
    header: usize,
    /// The block being indexed, or the last one that was.
    block: Option<usize>,
    /// The last block there is to get.
    target: Option<usize>,
    /// Peers connected and peers wanted.
    peers: Option<(usize, usize)>,
    /// The last block saved by this run.
    saved: Option<usize>,
    /// Blocks and when each was seen, at most one a second, oldest first.
    seen: VecDeque<(Instant, usize)>,
    /// Blocks a second when the writer was last seen.
    rate: Option<f64>,
}

impl Status {
    /// A run that has not started, and stops at `last_height` if it is given.
    #[must_use]
    pub fn new(last_height: Option<usize>) -> Self {
        Self {
            last_height,
            ..Self::default()
        }
    }

    /// Takes in one event of the run, seen at `now`. A run asked to stop, or
    /// failed, stays so while its numbers still change.
    pub fn take(&mut self, event: &Event<'_>, now: Instant) {
        match event {
            Event::Opened(_) | Event::Connected { .. } => self.to(State::Connecting),
            Event::Headers { height, target } => {
                self.header = *height;
                self.target = Some(usize::try_from(*target).unwrap_or(0).max(*height));
                self.forget_pace();
                self.to(State::Headers);
            }
            Event::Fetched {
                target,
                connected_peers,
                wanted_peers,
                ..
            } => {
                self.peers = Some((*connected_peers, *wanted_peers));
                self.target = Some(*target);
                if matches!(self.state, State::Connecting | State::Headers) {
                    self.to(State::Syncing);
                }
            }
            Event::Indexing {
                now: writing,
                target,
                ..
            } => self.writing(writing, *target, now),
            Event::Committed { height, .. } => {
                self.saved = usize::try_from(height.0).ok();
            }
            Event::RolledBack { height, .. } => {
                let height = usize::try_from(*height).unwrap_or(0);
                self.block = Some(height);
                self.saved = self.saved.map(|saved| saved.min(height));
                self.forget_pace();
            }
            // A run with a last height ends after any catch-up, at that height
            // or at the tip if the tip is below it.
            Event::UpToDate { height } => {
                self.block = Some(*height);
                self.target = Some(*height);
                self.forget_pace();
                self.to(if self.last_height.is_some() {
                    State::Closing
                } else {
                    State::UpToDate
                });
            }
            Event::Retrying(error) => {
                self.peers = None;
                self.forget_pace();
                self.to(State::Retrying(error.to_string()));
            }
            Event::CoinJoinKept { .. } | Event::FewerPeers { .. } | Event::PeerReplaced(_) => {}
        }
    }

    /// The run ended with an error.
    pub fn failed(&mut self, reason: String) {
        self.state = State::Failed(reason);
    }

    /// The run was asked to stop, and saves first.
    pub fn stopping(&mut self) {
        self.to(State::Stopping);
    }

    /// The run ended without an error: one that reached its last height is up
    /// to date, any other was stopped.
    pub fn stopped(&mut self) {
        match self.state {
            State::Closing => self.state = State::UpToDate,
            State::Failed(_) => {}
            _ => self.state = State::Stopped,
        }
    }

    /// The line for the bottom bar.
    #[must_use]
    pub fn line(&self) -> String {
        let mut line = match &self.state {
            State::Connecting => "connecting".to_owned(),
            State::Headers => "headers".to_owned(),
            State::Syncing => "syncing".to_owned(),
            State::Saving => "saving".to_owned(),
            State::Closing => "writing days and groups".to_owned(),
            State::UpToDate => "up to date".to_owned(),
            State::Paused(reason) => format!("paused: {}", why(*reason)),
            State::Retrying(reason) => format!("retrying: {reason}"),
            State::Failed(reason) => format!("failed: {reason}"),
            State::Stopping => "stopping: saving what is indexed".to_owned(),
            State::Stopped => "stopped".to_owned(),
        };
        // Writing to a string cannot fail.
        let at = if self.state == State::Headers {
            Some(("header", self.header))
        } else {
            self.block.map(|block| ("block", block))
        };
        if let (Some((name, at)), Some(target)) = (at, self.target) {
            let _ = write!(line, " · {name} {} / {}", grouped(at), grouped(target));
        }
        let working = matches!(
            self.state,
            State::Syncing | State::Saving | State::Paused(_)
        );
        if working {
            if let Some(rate) = self.rate {
                let _ = write!(line, " · {rate:.0} blocks/s");
            }
            if let Some((connected, wanted)) = self.peers {
                let _ = write!(line, " · {connected}/{wanted} peers");
            }
        }
        if let Some(saved) = self.saved {
            let _ = write!(line, " · saved through {}", grouped(saved));
        }

        line
    }

    /// Moves to `state`, unless the run is stopping, stopped or failed.
    fn to(&mut self, state: State) {
        let over = matches!(
            self.state,
            State::Stopping | State::Stopped | State::Failed(_)
        );
        if !over {
            self.state = state;
        }
    }

    fn writing(&mut self, writing: &WritingNow, target: usize, now: Instant) {
        self.target = Some(target);
        // Nothing is indexed yet.
        if writing.height == 0 && writing.txs == 0 {
            return;
        }
        let height = usize::try_from(writing.height).unwrap_or(0);
        self.block = Some(height);
        self.saw(now, height);
        self.to(match writing.paused {
            Some(reason) => State::Paused(reason),
            None if writing.saving => State::Saving,
            None => State::Syncing,
        });
    }

    fn saw(&mut self, now: Instant, height: usize) {
        if self
            .seen
            .back()
            .is_none_or(|&(at, _)| now.duration_since(at) >= Duration::from_secs(1))
        {
            self.seen.push_back((now, height));
        }
        // The oldest kept is the last from before the window.
        while self
            .seen
            .get(1)
            .is_some_and(|&(at, _)| now.duration_since(at) >= PACE_WINDOW)
        {
            self.seen.pop_front();
        }
        self.rate = self.seen.front().and_then(|&(since, first)| {
            let seconds = now.duration_since(since).as_secs_f64();
            // A count of blocks, shown rounded.
            #[allow(clippy::cast_precision_loss)]
            let done = height.saturating_sub(first) as f64;

            (seconds >= 1.0).then_some(done / seconds)
        });
    }

    /// The rate is taken again from what comes next.
    fn forget_pace(&mut self) {
        self.seen.clear();
        self.rate = None;
    }
}

/// What the writer waits for.
fn why(reason: PauseReason) -> &'static str {
    match reason {
        PauseReason::Memory => "the memory limit is full",
        PauseReason::Save => "the disk is low, saving",
        PauseReason::Merges => "too many files are open, the merges are behind",
        PauseReason::Days => "a day is still being written",
    }
}

/// `n` with a comma between each group of three digits.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (place, digit) in digits.chars().enumerate() {
        if place > 0 && (digits.len() - place).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use codec::primitives::Height;
    use ingest::follow::FollowError;
    use ingest::sync::SaveTimes;

    use super::*;

    fn indexing(
        height: u32,
        saving: bool,
        paused: Option<PauseReason>,
        target: usize,
    ) -> Event<'static> {
        Event::Indexing {
            now: WritingNow {
                height,
                txs: 1,
                done: 0,
                saving,
                last_save: SaveTimes::default(),
                paused,
            },
            target,
            download: 0,
        }
    }

    fn fetched(target: usize) -> Event<'static> {
        Event::Fetched {
            height: 500,
            target,
            connected_peers: 16,
            wanted_peers: 100,
            blocks: 500,
            bytes: 1,
            elapsed: Duration::from_secs(1),
        }
    }

    fn committed(height: u32) -> Event<'static> {
        Event::Committed {
            height: Height(height),
            hits: 0,
            misses: 0,
            took: SaveTimes::default(),
        }
    }

    #[test]
    fn a_run_is_followed_from_connecting_to_its_last_height() {
        let mut status = Status::new(Some(100_000));
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        assert_eq!(status.line(), "connecting");

        let headers = Event::Headers {
            height: 2_000,
            target: 300_000,
        };
        status.take(&headers, at(0));
        assert_eq!(status.line(), "headers · header 2,000 / 300,000");

        status.take(&fetched(100_000), at(1));
        assert_eq!(status.line(), "syncing · 16/100 peers");

        status.take(&indexing(1_000, false, None, 100_000), at(2));
        status.take(&indexing(3_000, false, None, 100_000), at(12));
        assert_eq!(
            status.line(),
            "syncing · block 3,000 / 100,000 · 200 blocks/s · 16/100 peers"
        );

        status.take(&committed(2_500), at(12));
        status.take(&indexing(3_000, true, None, 100_000), at(22));
        assert_eq!(
            status.line(),
            "saving · block 3,000 / 100,000 · 100 blocks/s · 16/100 peers · saved through 2,500"
        );

        let full = Some(PauseReason::Memory);
        status.take(&indexing(3_000, false, full, 100_000), at(22));
        assert!(
            status
                .line()
                .starts_with("paused: the memory limit is full · block")
        );

        status.take(&committed(100_000), at(30));
        status.take(&Event::UpToDate { height: 100_000 }, at(30));
        assert_eq!(
            status.line(),
            "writing days and groups · block 100,000 / 100,000 · saved through 100,000"
        );
        status.stopped();
        assert_eq!(
            status.line(),
            "up to date · block 100,000 / 100,000 · saved through 100,000"
        );
    }

    #[test]
    fn a_last_height_above_the_tip_still_ends_the_run() {
        let mut status = Status::new(Some(100));
        status.take(&Event::UpToDate { height: 5 }, Instant::now());
        assert_eq!(status.line(), "writing days and groups · block 5 / 5");

        status.stopped();

        assert_eq!(status.line(), "up to date · block 5 / 5");
    }

    #[test]
    fn a_run_with_no_last_height_is_up_to_date_and_goes_on() {
        let mut status = Status::new(None);
        let now = Instant::now();
        status.take(&Event::UpToDate { height: 5 }, now);
        assert_eq!(status.line(), "up to date · block 5 / 5");
        let connected = Event::Connected {
            user_agent: "peer",
            height: 6,
        };
        status.take(&connected, now);
        assert!(status.line().starts_with("connecting"));
    }

    #[test]
    fn a_retry_and_a_reorg_are_told() {
        let mut status = Status::new(None);
        let now = Instant::now();
        status.take(&committed(900), now);
        status.take(&Event::Retrying(&FollowError::LessWork), now);
        assert_eq!(
            status.line(),
            "retrying: the peer is on a chain with less work than ours · saved through 900"
        );
        let rolled = Event::RolledBack {
            height: 898,
            blocks: 2,
        };
        status.take(&rolled, now);
        assert!(status.line().ends_with("saved through 898"));
    }

    #[test]
    fn headers_are_not_told_as_blocks() {
        let mut status = Status::new(None);
        let headers = Event::Headers {
            height: 499,
            target: 499,
        };
        status.take(&headers, Instant::now());
        assert_eq!(status.line(), "headers · header 499 / 499");
        status.stopping();
        status.stopped();
        assert_eq!(status.line(), "stopped");
    }

    #[test]
    fn a_stop_stays_while_the_last_save_is_made() {
        let mut status = Status::new(None);
        let now = Instant::now();
        status.stopping();
        status.take(&indexing(10, true, None, 20), now);
        status.take(&committed(10), now);
        assert_eq!(
            status.line(),
            "stopping: saving what is indexed · block 10 / 20 · saved through 10"
        );
        status.stopped();
        assert!(status.line().starts_with("stopped · "));
        status.take(&indexing(11, false, None, 20), now);
        assert!(status.line().starts_with("stopped · "));
    }

    #[test]
    fn a_failure_stays() {
        let mut status = Status::new(Some(10));
        status.failed("no DNS seed answered".to_owned());
        status.stopping();
        status.stopped();
        status.take(&fetched(10), Instant::now());
        assert!(status.line().starts_with("failed: no DNS seed answered"));
    }
}
