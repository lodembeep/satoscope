//! The progress display of `index_chain`: one for its LMDB index and its
//! engine, so that they cannot drift apart.

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::time::{Duration, Instant};

use indicatif::{FormattedDuration, ProgressBar, ProgressDrawTarget, ProgressStyle};
use ingest::follow::Event;
use ingest::multi_fetch::Replaced;
use ingest::sync::{PauseReason, WritingNow};

/// Time between two progress lines, when there is no progress bar.
const LINE_INTERVAL: Duration = Duration::from_secs(5);

/// Time the rate of blocks and headers is taken over: long enough that a big
/// block or a save does not make it jump.
const PACE_WINDOW: Duration = Duration::from_secs(60);

/// The heights of the last [`PACE_WINDOW`], for the rate they came at.
#[derive(Default)]
pub struct Pace {
    /// Heights and when each was seen, at most one a second, oldest first.
    seen: VecDeque<(Instant, usize)>,

    /// The last height seen.
    height: usize,
}

impl Pace {
    pub fn saw(&mut self, now: Instant, height: usize) {
        self.height = height;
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
    }

    /// Heights a second over the window up to `now`, which falls while no
    /// height arrives.
    pub fn per_second(&self, now: Instant) -> f64 {
        let before = |&&(at, _): &&(Instant, usize)| now.duration_since(at) >= PACE_WINDOW;
        let Some(&(since, first)) = self.seen.iter().rev().find(before).or(self.seen.front())
        else {
            return 0.0;
        };
        #[expect(clippy::cast_precision_loss, reason = "shown rounded")]
        let done = self.height.saturating_sub(first) as f64;

        done / now.duration_since(since).as_secs_f64().max(0.001)
    }
}

/// Printed for a chain too short to group.
pub fn clusters_too_short() -> String {
    "Clusters: the chain is too short to group".to_string()
}

/// Printed when the groups keep another `CoinJoin` limit than the one asked
/// for.
pub fn coinjoin_kept(asked: u32, stored: u32) -> String {
    format!(
        "Clusters: the config file asks for a CoinJoin limit of {asked}, the groups were made \
         with {stored} and are kept. Run `index_chain regroup` to make them again."
    )
}

/// Printed when the groups already go through block `through`.
pub fn clusters_unchanged(through: u32) -> String {
    format!("Clusters: already grouped up to block {through}")
}

/// Printed for groups made now.
pub fn clusters_grouped(through: u32, coinjoins: u64, coinjoin_min: u32) -> String {
    format!(
        "Clusters: grouped up to block {through}, {coinjoins} likely CoinJoins left out \
         (at least {coinjoin_min} input addresses and outputs of one value)"
    )
}

/// Shows progress bars on a terminal, and plain lines anywhere else.
pub struct Display {
    /// Whether the run indexes into the engine's folder, which saves in
    /// other parts than LMDB.
    engine: bool,

    has_bars: bool,

    /// Where the plain lines go.
    print: Box<dyn FnMut(&str) + Send>,

    /// What the writer was last seen waiting for.
    paused: Option<PauseReason>,

    /// The bar on screen, for headers or for blocks.
    bar: Option<ProgressBar>,

    /// The heights of the current stage.
    pace: Pace,

    last_line: Option<Instant>,

    /// What the writer does, shown under the bar.
    indexing: String,

    /// The download speed last told, as the block bar and lines show it.
    speed: String,

    /// The peers, as the block bar and lines show them.
    peers: String,

    /// Where the count of the bar or line ends.
    target: usize,

    /// What the bar or line counts.
    name: &'static str,

    /// When the writer was last shown as a plain line.
    last_indexing_line: Option<Instant>,
}

impl Display {
    /// A display on standard error, for the engine's run or the LMDB one.
    pub fn new(engine: bool) -> Self {
        // `| tee` only takes stdout, but the user then wants a clean log.
        let has_bars = std::io::stdout().is_terminal() && !ProgressDrawTarget::stderr().is_hidden();
        Self::printing(engine, has_bars, |line| eprintln!("{line}"))
    }

    /// As [`Display::new`], with the plain lines given to `print`.
    pub fn printing(
        engine: bool,
        has_bars: bool,
        print: impl FnMut(&str) + Send + 'static,
    ) -> Self {
        Self {
            engine,
            has_bars,
            print: Box::new(print),
            paused: None,
            bar: None,
            pace: Pace::default(),
            last_line: None,
            indexing: String::new(),
            speed: speed_text(0),
            peers: String::new(),
            target: 0,
            name: "",
            last_indexing_line: None,
        }
    }

    /// What the bar says beside its count, if there is a bar.
    #[cfg_attr(not(test), expect(dead_code, reason = "for the tests of the lines"))]
    pub fn bar_message(&self) -> Option<String> {
        self.bar.as_ref().map(ProgressBar::message)
    }

    /// Shows one event of a run.
    pub fn show(&mut self, event: &Event<'_>) {
        match event {
            Event::Connected { user_agent, height } => {
                self.finish_bar();
                self.line(&format!(
                    "Connected to {user_agent}, its tip is at height {height}"
                ));
            }
            Event::Headers { height, target } => {
                let target = usize::try_from(*target).unwrap_or(0).max(*height);
                self.progress("Headers", *height, target, "");
                if *height == target {
                    self.finish_bar();
                }
            }
            Event::Fetched {
                height,
                target,
                connected_peers,
                wanted_peers,
                ..
            } => {
                let peers = format!("{connected_peers}/{wanted_peers} peers, ");
                self.progress("Blocks", *height, *target, &peers);
            }
            Event::RolledBack { height, blocks } => {
                self.finish_bar();
                self.line(&format!(
                    "Reorg: rolled back {blocks} block(s), now at height {height}"
                ));
            }
            Event::PeerReplaced(Replaced { peer, reason }) => {
                self.line(&format!("Peer {peer} replaced: {reason}"));
            }
            Event::Indexing {
                now,
                target,
                download,
            } => {
                self.speed = speed_text(*download);
                self.indexing(now, *target);
                self.redraw();
            }
            Event::Committed {
                height,
                hits,
                misses,
                took,
            } => {
                let rate = (hits * 100).checked_div(hits + misses).unwrap_or(0);
                let s = |part: Duration| part.as_secs_f64();
                // The engine has one commit for everything.
                let parts = if self.engine {
                    format!(
                        "history and addresses {:.1}, coins {:.1}, commit {:.1}",
                        s(took.threads),
                        s(took.coins),
                        s(took.index_commit)
                    )
                } else {
                    format!(
                        "threads {:.1}, coins {:.1}, index commit {:.1}, coin commit {:.1}",
                        s(took.threads),
                        s(took.coins),
                        s(took.index_commit),
                        s(took.coin_commit)
                    )
                };
                self.line(&format!(
                    "Indexed up to height {}, saved in {:.1} s ({parts}), UTXO cache hit rate {rate}% ({hits} hits, {misses} misses)",
                    height.0,
                    s(took.total())
                ));
            }
            Event::Opened(memory) => self.line(&memory.to_string()),
            Event::CoinJoinKept { asked, stored } => self.line(&coinjoin_kept(*asked, *stored)),
            Event::FewerPeers { fit, wanted } => self.line(&format!(
                "Memory: the limit holds {fit} downloads of large blocks at once, fewer than the {wanted} peers asked for. The others wait when blocks are large."
            )),
            Event::UpToDate { height } => {
                self.finish_bar();
                self.line(&format!("Up to date at height {height}"));
            }
            Event::Retrying(error) => {
                self.finish_bar();
                self.line(&format!("{error}, retrying"));
            }
        }
    }

    fn progress(&mut self, name: &'static str, height: usize, target: usize, peers: &str) {
        // Counted from what this stage saw, so that a resumed sync does not
        // count the blocks it already had.
        if name != self.name {
            self.pace = Pace::default();
        }
        self.pace.saw(Instant::now(), height);
        self.name = name;
        self.peers = peers.to_string();
        self.target = target;

        if self.has_bars {
            let bar = self.bar.get_or_insert_with(|| new_bar(name, target));
            bar.set_position(height as u64);
            self.redraw();
        } else if height == target
            || self
                .last_line
                .is_none_or(|last| last.elapsed() >= LINE_INTERVAL)
        {
            self.last_line = Some(Instant::now());
            let details = self.details();
            (self.print)(&format!("{name}: {height} of {target}, {details}"));
        }
    }

    /// What is said beside the count: its recent rate, for blocks the
    /// download speed and the peers, and the time left at that rate.
    fn details(&self) -> String {
        let rate = self.pace.per_second(Instant::now());
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a count of blocks, shown rounded"
        )]
        let left = (rate > 0.0)
            .then(|| self.target.saturating_sub(self.pace.height) as f64 / rate)
            .map_or("?".to_string(), |seconds| {
                FormattedDuration(Duration::from_secs(seconds as u64)).to_string()
            });
        let speed = if self.name == "Blocks" {
            self.speed.as_str()
        } else {
            ""
        };
        format!("{rate:.0}/s {speed}{}{left} left", self.peers)
    }

    /// Writes the bar's message again, with what is new.
    fn redraw(&self) {
        let Some(bar) = &self.bar else {
            return;
        };
        if self.indexing.is_empty() || self.name != "Blocks" {
            bar.set_message(self.details());
        } else {
            bar.set_message(format!("{}\n{}", self.details(), self.indexing));
        }
    }

    /// Shows which block the writer is on, under the bar or as a line
    /// every few seconds.
    fn indexing(&mut self, now: &WritingNow, target: usize) {
        // Said once, when the wait starts.
        if now.paused != self.paused {
            self.paused = now.paused;
            if let Some(reason) = now.paused {
                let why = match reason {
                    PauseReason::Memory => "the memory limit is full",
                    PauseReason::Save => "the disk is low, saving",
                    PauseReason::Merges => "too many files are open, the merges are behind",
                    PauseReason::Days => "a day is still being written",
                };
                let height = grouped(u64::from(now.height));
                self.line(&format!("Waiting at block {height}: {why}"));
            }
        }
        if now.height == 0 && now.txs == 0 {
            return;
        }
        #[expect(clippy::cast_precision_loss, reason = "shown rounded")]
        let percent = f64::from(now.height) * 100.0 / target.max(1) as f64;
        let block = format!(
            "{}/{} ({percent:.2}%)",
            grouped(u64::from(now.height)),
            grouped(target as u64)
        );
        self.indexing = if now.saving {
            format!("Saving the blocks up to {block}...")
        } else {
            format!(
                "Indexing block {block}: {}/{} txs",
                grouped(u64::from(now.done)),
                grouped(u64::from(now.txs))
            )
        };

        if !self.has_bars
            && self
                .last_indexing_line
                .is_none_or(|last| last.elapsed() >= LINE_INTERVAL)
        {
            self.last_indexing_line = Some(Instant::now());
            (self.print)(&self.indexing);
        }
    }

    /// Prints a line, above the bar if there is one.
    fn line(&mut self, line: &str) {
        let print = &mut self.print;
        match &self.bar {
            Some(bar) => bar.suspend(|| print(line)),
            None => print(line),
        }
    }

    fn finish_bar(&mut self) {
        self.last_line = None;
        self.pace = Pace::default();
        if let Some(bar) = self.bar.take() {
            bar.finish_and_clear();
        }
    }
}

/// `bytes` a second, in MB.
fn speed_text(bytes: u64) -> String {
    let kb = bytes / 1000;
    format!("{}.{} MB/s, ", kb / 1000, kb % 1000 / 100)
}

/// `n` with a comma between each group of three digits.
fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn new_bar(name: &'static str, target: usize) -> ProgressBar {
    let style = ProgressStyle::with_template("{prefix} [{bar:40}] {human_pos}/{human_len} {msg}")
        .expect("the template is valid")
        .progress_chars("=> ");

    ProgressBar::new(target as u64)
        .with_style(style)
        .with_prefix(name)
}
