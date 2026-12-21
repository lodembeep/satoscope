//! Indexes a live regtest node's whole chain: syncs headers, fetches every
//! block, and writes its inputs and outputs.
//!
//! Usage: `cargo run -p ingest --example index_chain -- [addr] [window] [main-db-dir] [utxo-db-dir]`
//! Defaults to `127.0.0.1:18444`, window 16, `./satoscope-db`,
//! `./satoscope-utxo-db`.

use anyhow::Context;
use bitcoin::BlockHash;
use bitcoin::hashes::Hash;
use bitcoin::p2p::Magic;
use codec::primitives::Height;
use index::addr_dict::AddrDictDb;
use index::addr_out::AddrOutDb;
use index::addr_rev::AddrRevDb;
use index::blocks::BlocksDb;
use index::tx_edges::TxEdgesDb;
use index::utxo::UtxoDb;
use index::utxo_cache::UtxoCache;
use ingest::block_source::BlockSource;
use ingest::fetch::P2pBlockSource;
use ingest::header_sync::sync_headers;
use ingest::indexer::{Indexer, Interner};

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
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest);

    let main_env = index::open_env(&main_dir).context("opening the main LMDB env")?;
    let blocks_db = BlocksDb::open(&main_env).context("opening blocks")?;
    let addr_dict = AddrDictDb::open(&main_env).context("opening addr_dict")?;
    let addr_rev = AddrRevDb::open(&main_env).context("opening addr_rev")?;
    let addr_out = AddrOutDb::open(&main_env).context("opening addr_out")?;
    let tx_edges = TxEdgesDb::open(&main_env).context("opening tx_edges")?;

    let utxo_env = index::utxo::open_env(&utxo_dir).context("opening the UTXO env")?;
    let utxo = UtxoDb::open(&utxo_env).context("opening the UTXO database")?;

    let (mut header_stream, _version) = ingest::handshake::connect(addr, magic)
        .with_context(|| format!("handshake with {addr} failed"))?;

    let height = sync_headers(&mut header_stream, magic, &genesis, &blocks_db, &main_env)
        .context("syncing headers")?;
    drop(header_stream);

    println!("Synced headers to height {height}");

    let rtxn = main_env.read_txn().context("opening a read transaction")?;
    let hashes = blocks_db
        .hashes(&rtxn)?
        .map(|entry| entry.map(|(_, hash)| BlockHash::from_byte_array(hash)))
        .collect::<Result<Vec<_>, _>>()
        .context("reading back block hashes")?;
    drop(rtxn);

    let (mut fetch_stream, _version) = ingest::handshake::connect(addr, magic)
        .with_context(|| format!("handshake with {addr} failed"))?;

    let mut source = P2pBlockSource::new(&mut fetch_stream, magic, hashes, window);
    let interner =
        Interner::open(&main_env, addr_dict, addr_rev).context("opening the interner")?;
    let mut indexer = Indexer::new(interner, addr_out, tx_edges, UtxoCache::new(utxo));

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
