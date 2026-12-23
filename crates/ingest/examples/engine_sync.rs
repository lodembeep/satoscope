//! Indexes mainnet from public peers into the engine's folder, up to a last
//! height.
//!
//! Usage: `cargo run --release -p ingest --example engine_sync -- <folder> <last-height> <memory-gb>`
//! Blocks come from many peers found through the DNS seeds of Bitcoin Core.
//! The folder is the engine's own: a new one, or one an earlier run of this
//! made, which is then continued. The memory, in GB, is the limit the engine
//! shares out. The engine needs 4096 open files: `ulimit -n 4096` first.
//!
//! Ctrl+C saves what is done and exits. A run that reaches its last height
//! also writes the days that have closed and groups the addresses.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use bitcoin::Network;
use ingest::follow::{Config, Event, follow_engine};
use ingest::memory::{self, Memory, SAVE_TXS};
use ingest::multi_fetch::Replaced;
use ingest::sync::{PauseReason, WritingNow};

/// Time between two progress lines of a kind.
const LINE_INTERVAL: Duration = Duration::from_secs(5);

const USAGE: &str = "usage: engine_sync <folder> <last-height> <memory-gb>";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().context(USAGE)?);
    let last_height = args.next().context(USAGE)?;
    let last_height: usize = last_height
        .parse()
        .with_context(|| format!("invalid last height: {last_height}"))?;
    let gb = args.next().context(USAGE)?;
    let gb = gb
        .parse()
        .with_context(|| format!("invalid memory in GB: {gb}"))?;
    let memory = Memory::new(gb, memory::machine(), None)?;

    let peers = ingest::peers::from_dns_seeds();
    ensure!(!peers.is_empty(), "no DNS seed answered");
    eprintln!(
        "Connecting, {} known peer(s), {gb} GB of memory...",
        peers.len()
    );

    let network = Network::Bitcoin;
    let config = Config {
        peers,
        magic: network.magic(),
        genesis: bitcoin::constants::genesis_block(network).block_hash(),
        window: 16,
        batch_txs: usize::try_from(SAVE_TXS)?,
        last_height: Some(last_height),
        memory,
    };
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            // Without a handler, Ctrl+C simply ends the process.
            std::future::pending::<()>().await;
        }
    };

    let start = Instant::now();
    let mut lines = Lines::default();
    follow_engine(config, &dir, ctrl_c, move |event| lines.show(&event))
        .await
        .context("following the chain")?;

    println!(
        "Done in {:.1} s, the index is in {}",
        start.elapsed().as_secs_f64(),
        dir.display()
    );

    Ok(())
}

/// Prints events as plain lines.
#[derive(Default)]
struct Lines {
    /// When the last line of the download and of the writer was printed.
    download: Option<Instant>,
    writer: Option<Instant>,
    /// What the writer was last seen waiting for.
    paused: Option<PauseReason>,
}

/// Whether a line is due, `last` being when one was last printed.
fn due(last: &mut Option<Instant>) -> bool {
    let due = last.is_none_or(|last| last.elapsed() >= LINE_INTERVAL);
    if due {
        *last = Some(Instant::now());
    }
    due
}

impl Lines {
    fn show(&mut self, event: &Event<'_>) {
        match event {
            Event::Connected { user_agent, height } => {
                eprintln!("Connected to {user_agent}, its tip is at height {height}");
            }
            Event::Headers { height, target } => {
                if due(&mut self.download) {
                    eprintln!("Headers: {height} of {target}");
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
                if due(&mut self.download) {
                    let kb_per_second = *bytes as u128 / elapsed.as_millis().max(1);
                    eprintln!(
                        "Blocks: {height} of {target}, {}.{} MB/s, {connected_peers}/{wanted_peers} peers",
                        kb_per_second / 1000,
                        kb_per_second % 1000 / 100
                    );
                }
            }
            Event::Indexing { now, target } => self.indexing(now, *target),
            Event::Committed { height, took, .. } => {
                let s = |part: Duration| part.as_secs_f64();
                eprintln!(
                    "Saved up to height {} in {:.1} s (history and addresses {:.1}, coins {:.1}, commit {:.1})",
                    height.0,
                    s(took.total()),
                    s(took.threads),
                    s(took.coins),
                    s(took.index_commit)
                );
            }
            Event::RolledBack { height, blocks } => {
                eprintln!("Reorg: rolled back {blocks} block(s), now at height {height}");
            }
            Event::PeerReplaced(Replaced { peer, reason }) => {
                eprintln!("Peer {peer} replaced: {reason}");
            }
            Event::UpToDate { height } => eprintln!("Up to date at height {height}"),
            Event::Retrying(error) => eprintln!("{error}, retrying"),
        }
    }

    /// Says when the writer starts to wait and why, and every few seconds
    /// which block it is on.
    fn indexing(&mut self, now: &WritingNow, target: usize) {
        if now.paused != self.paused {
            self.paused = now.paused;
            if let Some(reason) = now.paused {
                let why = match reason {
                    PauseReason::Memory => "the memory limit is full",
                    PauseReason::Save => "the disk is low, saving",
                    PauseReason::Merges => "the merges are behind",
                    PauseReason::Days => "a day is still being written",
                };
                eprintln!("Waiting at block {}: {why}", now.height);
            }
        }
        if now.height == 0 && now.txs == 0 || !due(&mut self.writer) {
            return;
        }
        if now.saving {
            eprintln!("Saving the blocks up to {} of {target}...", now.height);
        } else {
            eprintln!(
                "Indexing block {} of {target}: {}/{} txs",
                now.height, now.done, now.txs
            );
        }
    }
}
