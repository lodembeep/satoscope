//! Indexes a live regtest node's whole chain: syncs headers, fetches every
//! block, and indexes it.
//!
//! There is no resume yet, so both directories must be fresh.
//!
//! Usage: `cargo run -p ingest --example index_chain -- [addr] [window] [main-db-dir] [utxo-db-dir]`
//! Defaults to `127.0.0.1:18444`, window 16, `./satoscope-db`,
//! `./satoscope-utxo-db`.

use anyhow::Context;
use bitcoin::p2p::Magic;
use codec::primitives::Height;
use index::blocks::BlocksDb;
use index::utxo::UtxoDb;
use index::utxo_cache::UtxoCache;
use ingest::block_source::BlockSource;
use ingest::fetch::P2pBlockSource;
use ingest::header_sync::sync_headers;
use ingest::indexer::Indexer;

/// Blocks indexed per commit.
const BATCH_BLOCKS: u32 = 1000;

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

    let blocks = BlocksDb::open(&main_env).context("opening blocks")?;

    // `blocks` is only appended to, so indexing again from genesis would fail.
    let rtxn = main_env.read_txn().context("opening a read transaction")?;
    let is_fresh = blocks.entries(&rtxn)?.next().is_none();
    drop(rtxn);
    anyhow::ensure!(
        is_fresh,
        "{main_dir} is already indexed, use fresh directories"
    );

    let utxo_env = index::utxo::open_env(&utxo_dir).context("opening the UTXO env")?;
    let utxo = UtxoDb::open(&utxo_env).context("opening the UTXO database")?;

    let (mut header_stream, _version) = ingest::handshake::connect(addr, magic)
        .with_context(|| format!("handshake with {addr} failed"))?;

    let hashes = sync_headers(&mut header_stream, magic, genesis).context("syncing headers")?;
    drop(header_stream);

    println!("Synced headers to height {}", hashes.len() - 1);

    let (mut fetch_stream, _version) = ingest::handshake::connect(addr, magic)
        .with_context(|| format!("handshake with {addr} failed"))?;

    let mut source = P2pBlockSource::new(&mut fetch_stream, magic, hashes, window);
    let mut indexer =
        Indexer::open(&main_env, UtxoCache::new(utxo)).context("opening the indexer")?;

    let mut height = 0u32;
    let mut done = false;

    while !done {
        let mut wtxn = main_env
            .write_txn()
            .context("opening a write transaction")?;
        let mut utxo_wtxn = utxo_env
            .write_txn()
            .context("opening a UTXO write transaction")?;

        for _ in 0..BATCH_BLOCKS {
            let Some(block) = source.next_block().context("fetching a block")? else {
                done = true;
                break;
            };

            indexer
                .index_block(&block, Height(height), &mut wtxn, &utxo_wtxn)
                .with_context(|| format!("indexing block {height}"))?;
            height += 1;
        }

        indexer
            .flush(&mut wtxn, &mut utxo_wtxn)
            .context("flushing the batch")?;
        wtxn.commit().context("committing the write transaction")?;
        utxo_wtxn
            .commit()
            .context("committing the UTXO write transaction")?;

        let (hits, misses) = (indexer.utxo().hits(), indexer.utxo().misses());
        let rate = (hits * 100).checked_div(hits + misses).unwrap_or(0);
        println!(
            "Indexed {height} blocks, UTXO cache hit rate {rate}% ({hits} hits, {misses} misses)"
        );
    }

    println!("Main env at {main_dir}");
    println!("UTXO env at {utxo_dir}");

    Ok(())
}
