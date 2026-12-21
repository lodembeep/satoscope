//! Indexes a live node's whole chain, then follows it and indexes
//! new blocks as they come.
//!
//! Ctrl+C commits what is done and exits. Running it again resumes.
//!
//! Usage: `cargo run -p ingest --example index_chain -- [addr] [window] [main-db-dir] [utxo-db-dir] [network] [last-height]`
//! Defaults to `127.0.0.1:18444`, window 16, `./satoscope-db`,
//! `./satoscope-utxo-db`, `regtest`. Mainnet is `bitcoin`.
//! With a last height, it stops there instead of following the node.

use anyhow::Context;
use bitcoin::Network;
use ingest::follow::{Config, Event, follow};

/// Headers between two progress lines.
const HEADERS_PER_LINE: usize = 50_000;

/// Transactions indexed per commit.
const BATCH_TXS: usize = 200_000;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);

    let addr = args.next().unwrap_or_else(|| "127.0.0.1:18444".to_string());
    let addr = addr
        .parse()
        .with_context(|| format!("invalid address: {addr}"))?;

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

    let network = args.next().unwrap_or_else(|| "regtest".to_string());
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

    std::fs::create_dir_all(&main_dir).with_context(|| format!("creating {main_dir}"))?;
    std::fs::create_dir_all(&utxo_dir).with_context(|| format!("creating {utxo_dir}"))?;

    let magic = network.magic();
    let genesis = bitcoin::constants::genesis_block(network).block_hash();

    let main_env = index::open_env(&main_dir).context("opening the main LMDB env")?;

    let utxo_env = index::utxo::open_env(&utxo_dir).context("opening the UTXO env")?;

    let config = Config {
        addr,
        magic,
        genesis,
        window,
        batch_txs: BATCH_TXS,
        last_height,
    };
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            // Without a handler, Ctrl+C simply ends the process.
            std::future::pending::<()>().await;
        }
    };

    eprintln!("Connecting to {addr}...");
    let mut next_headers_line = 0;

    follow(config, main_env, utxo_env, ctrl_c, move |event| match event {
        Event::Connected { user_agent, height } => {
            eprintln!("Connected to {user_agent}, its tip is at height {height}");
            next_headers_line = 0;
        }
        Event::Headers { height, target } => {
            let done = i32::try_from(height).is_ok_and(|height| height >= target);

            if done || height >= next_headers_line {
                eprintln!("Headers: {height} of {target}");
                next_headers_line = height + HEADERS_PER_LINE;
            }
        }
        Event::Fetched {
            height,
            blocks,
            bytes,
            elapsed,
        } => {
            let millis = elapsed.as_millis().max(1);
            let blocks_per_second = blocks as u128 * 1000 / millis;
            let kb_per_second = bytes as u128 / millis;
            eprintln!(
                "Blocks: fetched up to height {height}, {blocks_per_second} blocks/s, {}.{} MB/s",
                kb_per_second / 1000,
                kb_per_second % 1000 / 100
            );
        }
        Event::Committed {
            height,
            hits,
            misses,
        } => {
            let rate = (hits * 100).checked_div(hits + misses).unwrap_or(0);
            eprintln!(
                "Indexed up to height {}, UTXO cache hit rate {rate}% ({hits} hits, {misses} misses)",
                height.0
            );
        }
        Event::UpToDate { height } => eprintln!("Up to date at height {height}"),
        Event::Retrying(error) => eprintln!("{error}, retrying"),
    })
    .await
    .context("following the node")?;

    println!("Main env at {main_dir}");
    println!("UTXO env at {utxo_dir}");

    Ok(())
}
