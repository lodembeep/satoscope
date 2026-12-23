//! The progress display of the sync examples: one for `index_chain` and
//! `engine_sync`, so that they cannot drift apart.

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use indicatif::{FormattedDuration, ProgressBar, ProgressDrawTarget, ProgressStyle};
use ingest::follow::Event;
use ingest::multi_fetch::Replaced;
use ingest::sync::{PauseReason, WritingNow};

/// Time between two progress lines, when there is no progress bar.
const LINE_INTERVAL: Duration = Duration::from_secs(5);

/// Printed for a chain too short to group.
pub fn clusters_too_short() -> String {
    "Clusters: the chain is too short to group".to_string()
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

    /// Height and time at which the current stage began.
    start: Option<(usize, Instant)>,

    last_line: Option<Instant>,

    /// What the writer does, shown under the bar.
    indexing: String,

    /// The bar's own details, shown above what the writer does.
    details: String,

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
            start: None,
            last_line: None,
            indexing: String::new(),
            details: String::new(),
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
                bytes,
                elapsed,
                ..
            } => {
                let kb_per_second = *bytes as u128 / elapsed.as_millis().max(1);
                let speed = format!(
                    "{}.{} MB/s, {connected_peers}/{wanted_peers} peers, ",
                    kb_per_second / 1000,
                    kb_per_second % 1000 / 100
                );
                self.progress("Blocks", *height, *target, &speed);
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
            Event::Indexing { now, target } => self.indexing(now, *target),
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

    fn progress(&mut self, name: &'static str, height: usize, target: usize, speed: &str) {
        // Counted from where this run began, so that a resumed sync does not
        // count the blocks it already had.
        let (first, since) = *self.start.get_or_insert_with(|| (height, Instant::now()));
        let millis = since.elapsed().as_millis().max(1);
        let done = (height - first) as u128;
        let rate = done * 1000 / millis;
        let left = ((target - height) as u128 * millis)
            .checked_div(done)
            .and_then(|millis| u64::try_from(millis).ok())
            .map_or("?".to_string(), |millis| {
                FormattedDuration(Duration::from_millis(millis)).to_string()
            });
        let details = format!("{rate}/s {speed}{left} left");

        if self.has_bars {
            let bar = self.bar.get_or_insert_with(|| new_bar(name, target));
            if self.indexing.is_empty() || name != "Blocks" {
                bar.set_message(details.clone());
            } else {
                bar.set_message(format!("{details}\n{}", self.indexing));
            }
            self.details = details;
            bar.set_position(height as u64);
        } else if height == target
            || self
                .last_line
                .is_none_or(|last| last.elapsed() >= LINE_INTERVAL)
        {
            self.last_line = Some(Instant::now());
            (self.print)(&format!("{name}: {height} of {target}, {details}"));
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

        if let Some(bar) = &self.bar {
            bar.set_message(format!("{}\n{}", self.details, self.indexing));
        } else if !self.has_bars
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
        self.start = None;
        if let Some(bar) = self.bar.take() {
            bar.finish_and_clear();
        }
    }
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
