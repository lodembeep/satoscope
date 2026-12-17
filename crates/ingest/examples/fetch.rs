//! Syncs headers, then pipelines a full block fetch, logging throughput.
//!
//! Usage: `cargo run -p ingest --example fetch -- [addr] [window] [db-dir]`
//! Defaults to a local regtest node at `127.0.0.1:18444`, window 16, and a
//! throwaway directory deleted on exit. Pass `db-dir` to keep the LMDB env
//! on disk afterward (e.g. to inspect it with `dump_blocks`).

use std::time::Instant;

use anyhow::Context;
use bitcoin::BlockHash;
use bitcoin::hashes::Hash;
use bitcoin::p2p::Magic;
use index::blocks::BlocksDb;
use ingest::block_source::BlockSource;
use ingest::fetch::P2pBlockSource;
use ingest::header_sync::sync_headers;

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

    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest);

    // Kept alive for the whole run if we create one, so it isn't deleted
    // before we're done with it.
    let mut _tempdir_guard: Option<tempfile::TempDir> = None;

    let db_dir = if let Some(dir) = args.next() {
        std::path::PathBuf::from(dir)
    } else {
        let tempdir = tempfile::tempdir().context("creating a scratch LMDB dir")?;
        let path = tempdir.path().to_path_buf();
        _tempdir_guard = Some(tempdir);
        path
    };

    std::fs::create_dir_all(&db_dir).with_context(|| format!("creating {}", db_dir.display()))?;

    let env = index::open_env(&db_dir).context("opening the LMDB env")?;
    let blocks_db = BlocksDb::open(&env).context("opening the blocks database")?;

    let (mut header_stream, _version) = ingest::handshake::connect(addr, magic)
        .with_context(|| format!("handshake with {addr} failed"))?;

    let height = sync_headers(&mut header_stream, magic, &genesis, &blocks_db, &env)
        .context("syncing headers")?;
    drop(header_stream);

    println!("Synced headers to height {height}");

    let rtxn = env.read_txn().context("opening a read transaction")?;
    let hashes = blocks_db
        .hashes(&rtxn)?
        .map(|entry| entry.map(|(_, hash)| BlockHash::from_byte_array(hash)))
        .collect::<Result<Vec<_>, _>>()
        .context("reading back block hashes")?;
    drop(rtxn);

    let (mut fetch_stream, _version) = ingest::handshake::connect(addr, magic)
        .with_context(|| format!("handshake with {addr} failed"))?;

    let mut source = P2pBlockSource::new(&mut fetch_stream, magic, hashes.clone(), window);

    let start = Instant::now();
    let mut fetched = 0usize;

    while source.next_block().context("fetching a block")?.is_some() {
        fetched += 1;
    }

    let elapsed = start.elapsed();
    // Block counts never come close to f64's 52-bit mantissa limit.
    #[allow(clippy::cast_precision_loss)]
    let throughput = fetched as f64 / elapsed.as_secs_f64().max(f64::EPSILON);

    println!(
        "Fetched {fetched} blocks in {elapsed:.2?} ({throughput:.1} blocks/s), window {window}"
    );
    println!("LMDB env at {}", db_dir.display());

    Ok(())
}
