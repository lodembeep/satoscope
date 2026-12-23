//! Indexes mainnet from public peers into the engine's folder, up to a last
//! height.
//!
//! Usage: `cargo run --release -p ingest --example engine_sync -- <folder> <last-height> <memory-gb>`
//! Blocks come from many peers found through the DNS seeds of Bitcoin Core.
//! The folder is the engine's own: a new one, or one an earlier run of this
//! made, which is then continued. The memory, in GB, is the limit the engine
//! shares out. The engine needs an open file limit of 2048 or more: see
//! `ulimit -n`.
//!
//! Ctrl+C saves what is done and exits. A run that reaches its last height
//! also writes the days that have closed and groups the addresses.

mod progress;

use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, ensure};
use bitcoin::Network;
use ingest::follow::{Config, Grouped, follow_engine};
use ingest::memory::{self, Memory, SAVE_TXS};
use progress::Display;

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
    eprintln!("Memory: {gb} GB in all, the limit the engine shares out.");
    let batch_txs = usize::try_from(SAVE_TXS)?;
    eprintln!("Saving every {batch_txs} transactions.");

    let peers = ingest::peers::from_dns_seeds();
    ensure!(!peers.is_empty(), "no DNS seed answered");
    eprintln!("Connecting, {} known peer(s)...", peers.len());

    let network = Network::Bitcoin;
    let config = Config {
        peers,
        magic: network.magic(),
        genesis: bitcoin::constants::genesis_block(network).block_hash(),
        window: 16,
        batch_txs,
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
    let mut display = Display::new(true);
    let grouped = follow_engine(config, &dir, ctrl_c, move |event| display.show(&event))
        .await
        .context("following the chain")?;

    match grouped {
        None => {}
        Some(Grouped::TooShort) => println!("{}", progress::clusters_too_short()),
        Some(Grouped::Unchanged(through)) => println!("{}", progress::clusters_unchanged(through)),
        Some(Grouped::New {
            through,
            coinjoins,
            coinjoin_min,
        }) => println!(
            "{}",
            progress::clusters_grouped(through, coinjoins, coinjoin_min)
        ),
    }

    println!(
        "Engine folder at {}, done in {:.1} s",
        dir.display(),
        start.elapsed().as_secs_f64()
    );

    Ok(())
}
