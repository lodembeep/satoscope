//! Indexes the whole chain from public peers, then follows it and indexes
//! new blocks as they come.
//!
//! Ctrl+C commits what is done and exits. Running it again resumes.
//!
//! Usage: `cargo run -p ingest --example index_chain -- [addr] [window] [main-db-dir] [utxo-db-dir] [network] [last-height] [memory-gb] [batch-txs]`
//! With `seeds` as the address, it downloads from many public mainnet peers,
//! found through the DNS seeds of Bitcoin Core. Any other address is a single
//! peer, and the window is how many blocks to request from it at once.
//!
//! Defaults to `seeds`, window 16, `./satoscope-db`, `./satoscope-utxo-db`,
//! `bitcoin`. With a last height, it stops there instead of following the
//! chain. The memory, in GB, is a target for the whole sync, not a hard
//! limit: the address cache is sized from it, and what the sync does not
//! use is left to the system to cache the database files. Without it, the
//! address cache takes about 1.2 GB. The batch is how many transactions
//! are saved at once: by default 200,000, or fewer if the memory is too
//! small for them. A batch entered with a memory that cannot hold it is
//! refused, naming the largest that fits.

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use bitcoin::Network;
use indicatif::{FormattedDuration, ProgressBar, ProgressDrawTarget, ProgressStyle};
use ingest::clusters::Regrouped;
use ingest::follow::{Config, Event, follow};
use ingest::memory::{self, Memory};
use ingest::multi_fetch::Replaced;
use ingest::sync::WritingNow;

/// Time between two progress lines, when there is no progress bar.
const LINE_INTERVAL: Duration = Duration::from_secs(5);

/// Groups the clusters once a run has reached its last height, after the
/// sync has freed its caches. A run stopped before keeps the old ones.
fn group_clusters(main: &heed::Env, last: usize, target: u64) -> anyhow::Result<()> {
    let tip = {
        let blocks = index::blocks::BlocksDb::open(main)?;
        let rtxn = main.read_txn()?;
        blocks.last(&rtxn)?.map(|(key, _)| key.height.0)
    };
    if tip.is_none_or(|tip| (tip as usize) < last) {
        return Ok(());
    }
    let coinjoin_min = ingest::clusters::current_coinjoin_min(main)?;
    match ingest::clusters::regroup(main, target, coinjoin_min).context("grouping the clusters")? {
        Regrouped::TooShort => println!("Clusters: the chain is too short to group"),
        Regrouped::Unchanged(state) => {
            println!("Clusters: already grouped up to block {}", state.through.0);
        }
        Regrouped::New(state, skipped) => println!(
            "Clusters: grouped up to block {}, {skipped} likely CoinJoins left out \
             (at least {} input addresses and outputs of one value)",
            state.through.0, state.coinjoin_min
        ),
    }
    Ok(())
}

/// The memory target and the transactions per save, from their arguments.
fn memory_and_batch(
    memory_arg: Option<String>,
    batch_arg: Option<String>,
) -> anyhow::Result<(Memory, usize)> {
    let entered_batch: Option<u64> = batch_arg
        .map(|arg| {
            arg.parse()
                .with_context(|| format!("invalid batch size: {arg}"))
        })
        .transpose()?;
    ensure!(
        entered_batch != Some(0),
        "the batch must hold at least one transaction"
    );

    let memory = if let Some(arg) = memory_arg {
        let gb = arg
            .parse()
            .with_context(|| format!("invalid memory in GB: {arg}"))?;
        let memory = Memory::new(gb, memory::machine(), entered_batch)?;
        eprintln!(
            "Memory: {gb} GB in all, as a target, not a hard limit. {memory}. What a save does not use is left to the system's file cache."
        );
        memory
    } else {
        let memory = Memory::default();
        eprintln!("Memory: no target given, {memory}.");
        memory
    };

    // Without a memory target, an entered batch is used as it is.
    let batch_txs = usize::try_from(entered_batch.unwrap_or(memory.save_txs()))
        .context("the batch does not fit in this machine's addresses")?;
    Ok((memory, batch_txs))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);

    let addr = args.next().unwrap_or_else(|| "seeds".to_string());

    let window: usize = args
        .next()
        .map(|arg| {
            arg.parse()
                .with_context(|| format!("invalid window: {arg}"))
        })
        .transpose()?
        .unwrap_or(16);

    let main_dir = args.next().unwrap_or_else(|| "./satoscope-db".to_string());
    let utxo_dir = args
        .next()
        .unwrap_or_else(|| "./satoscope-utxo-db".to_string());

    let network = args.next().unwrap_or_else(|| "bitcoin".to_string());
    let network: Network = network
        .parse()
        .with_context(|| format!("invalid network: {network}"))?;

    let last_height = args
        .next()
        .map(|arg| {
            arg.parse()
                .with_context(|| format!("invalid last height: {arg}"))
        })
        .transpose()?;

    let memory_arg = args.next();
    let (memory, batch_txs) = memory_and_batch(memory_arg, args.next())?;
    eprintln!("Saving every {batch_txs} transactions.");

    std::fs::create_dir_all(&main_dir).with_context(|| format!("creating {main_dir}"))?;
    std::fs::create_dir_all(&utxo_dir).with_context(|| format!("creating {utxo_dir}"))?;

    let peers = if addr == "seeds" {
        ensure!(
            network == Network::Bitcoin,
            "`seeds` only works on the `bitcoin` network"
        );
        ingest::peers::from_dns_seeds()
    } else {
        vec![
            addr.parse()
                .with_context(|| format!("invalid address: {addr}"))?,
        ]
    };
    ensure!(!peers.is_empty(), "no DNS seed answered");
    eprintln!("Connecting, {} known peer(s)...", peers.len());

    let magic = network.magic();
    let genesis = bitcoin::constants::genesis_block(network).block_hash();

    let main_env = index::open_env(&main_dir).context("opening the main LMDB env")?;

    let utxo_env = index::utxo::open_env(&utxo_dir).context("opening the UTXO env")?;

    let config = Config {
        peers,
        magic,
        genesis,
        window,
        batch_txs,
        last_height,
        memory,
    };
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            // Without a handler, Ctrl+C simply ends the process.
            std::future::pending::<()>().await;
        }
    };

    let mut display = Display::new();
    let main = main_env.clone();
    let target = config.memory.target_bytes();
    follow(config, main_env, utxo_env, ctrl_c, move |event| {
        display.show(&event);
    })
    .await
    .context("following the chain")?;

    if let Some(last) = last_height {
        group_clusters(&main, last, target)?;
    }

    println!("Main env at {main_dir}");
    println!("UTXO env at {utxo_dir}");

    Ok(())
}

/// Shows progress bars on a terminal, and plain lines anywhere else.
struct Display {
    has_bars: bool,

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
    fn new() -> Self {
        Self {
            // `| tee` only takes stdout, but the user then wants a clean log.
            has_bars: std::io::stdout().is_terminal() && !ProgressDrawTarget::stderr().is_hidden(),
            bar: None,
            start: None,
            last_line: None,
            indexing: String::new(),
            details: String::new(),
            last_indexing_line: None,
        }
    }

    fn show(&mut self, event: &Event<'_>) {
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
                self.line(&format!(
                    "Indexed up to height {}, saved in {:.1} s (threads {:.1}, coins {:.1}, index commit {:.1}, coin commit {:.1}), UTXO cache hit rate {rate}% ({hits} hits, {misses} misses)",
                    height.0,
                    s(took.total()),
                    s(took.threads),
                    s(took.coins),
                    s(took.index_commit),
                    s(took.coin_commit)
                ));
            }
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
            eprintln!("{name}: {height} of {target}, {details}");
        }
    }

    /// Shows which block the writer is on, under the bar or as a line
    /// every few seconds.
    fn indexing(&mut self, now: &WritingNow, target: usize) {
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
            eprintln!("{}", self.indexing);
        }
    }

    /// Prints a line, above the bar if there is one.
    fn line(&self, line: &str) {
        match &self.bar {
            Some(bar) => bar.suspend(|| eprintln!("{line}")),
            None => eprintln!("{line}"),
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
