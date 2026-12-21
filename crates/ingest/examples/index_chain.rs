//! Indexes a live regtest node's whole chain: syncs headers, fetches every
//! block, and indexes it.
//!
//! Ctrl+C commits what is done and exits. Running it again resumes.
//!
//! Usage: `cargo run -p ingest --example index_chain -- [addr] [window] [main-db-dir] [utxo-db-dir]`
//! Defaults to `127.0.0.1:18444`, window 16, `./satoscope-db`,
//! `./satoscope-utxo-db`.

use std::net::Shutdown;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context;
use bitcoin::p2p::Magic;
use ingest::fetch::P2pBlockSource;
use ingest::header_sync::sync_headers;
use ingest::sync::Syncer;

/// Transactions indexed per commit.
const BATCH_TXS: usize = 200_000;

fn main() -> anyhow::Result<()> {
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

    std::fs::create_dir_all(&main_dir).with_context(|| format!("creating {main_dir}"))?;
    std::fs::create_dir_all(&utxo_dir).with_context(|| format!("creating {utxo_dir}"))?;

    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).block_hash();

    let main_env = index::open_env(&main_dir).context("opening the main LMDB env")?;

    let utxo_env = index::utxo::open_env(&utxo_dir).context("opening the UTXO env")?;
    let syncer = Syncer::open(&main_env, &utxo_env).context("opening the databases")?;

    let (mut header_stream, _version) = ingest::handshake::connect(addr, magic)
        .with_context(|| format!("handshake with {addr} failed"))?;

    let hashes = sync_headers(&mut header_stream, magic, genesis).context("syncing headers")?;
    drop(header_stream);

    println!("Synced headers to height {}", hashes.len() - 1);

    let missing = syncer.missing(&hashes).context("resuming")?;
    println!("{} blocks to fetch", missing.len());

    let (mut fetch_stream, _version) = ingest::handshake::connect(addr, magic)
        .with_context(|| format!("handshake with {addr} failed"))?;

    let connection = fetch_stream.try_clone().context("cloning the stream")?;
    let mut source = P2pBlockSource::new(&mut fetch_stream, magic, missing.to_vec(), window);

    let stop = Arc::new(AtomicBool::new(false));
    ctrlc::set_handler({
        let stop = Arc::clone(&stop);
        move || {
            stop.store(true, Ordering::Relaxed);
            // Wakes up a read that is waiting for the node.
            let _ = connection.shutdown(Shutdown::Both);
        }
    })
    .context("setting the Ctrl+C handler")?;

    syncer
        .run(&mut source, BATCH_TXS, &stop, |height, utxo| {
            let (hits, misses) = (utxo.hits(), utxo.misses());
            let rate = (hits * 100).checked_div(hits + misses).unwrap_or(0);
            println!(
                "Indexed up to height {}, UTXO cache hit rate {rate}% ({hits} hits, {misses} misses)",
                height.0
            );
        })
        .context("indexing")?;

    println!("Main env at {main_dir}");
    println!("UTXO env at {utxo_dir}");

    Ok(())
}
