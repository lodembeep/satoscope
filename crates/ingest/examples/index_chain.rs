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

    follow(config, main_env, utxo_env, ctrl_c, |event| match event {
        Event::Committed {
            height,
            hits,
            misses,
        } => {
            let rate = (hits * 100).checked_div(hits + misses).unwrap_or(0);
            println!(
                "Indexed up to height {}, UTXO cache hit rate {rate}% ({hits} hits, {misses} misses)",
                height.0
            );
        }
        Event::UpToDate { height } => println!("Up to date at height {height}"),
        Event::Retrying(error) => println!("{error}, retrying"),
    })
    .await
    .context("following the node")?;

    println!("Main env at {main_dir}");
    println!("UTXO env at {utxo_dir}");

    Ok(())
}
