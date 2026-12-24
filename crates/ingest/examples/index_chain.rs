//! Indexes the whole chain from public peers, then follows it and indexes
//! new blocks as they come, into an LMDB index or, with `engine` first,
//! into an engine folder.
//!
//! Ctrl+C commits what is done and exits. Running it again resumes.
//!
//! With `--version` alone, it prints the version and the commit it was built
//! from, and does nothing else.
//!
//! Usage: `cargo run -p ingest --example index_chain -- [addr] [window] [main-db-dir] [utxo-db-dir] [network] [last-height] [memory-gb] [batch-txs] [peers]`
//! or `cargo run --release -p ingest --example index_chain -- engine <addr> <window> <folder> <network> <last-height|tip> <memory-gb> [batch-txs] [peers]`
//!
//! The LMDB index:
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
//! refused, naming the largest that fits. The peers are how many to download
//! from at once, at least, 100 by default. Each of the two folders must
//! hold an LMDB index, or be missing or empty: a folder with other files in
//! it, such as an engine folder, is refused and left as it is.
//!
//! The engine: the arguments are the same, in the same order, with one
//! folder for the two, and all but the batch and the peers required. The
//! folder is the engine's own: a new one, or one an earlier run made, which
//! is then continued; any other is refused and left as it is. With `tip` as
//! the last height, it follows the chain instead of stopping. The memory, in
//! GB, is the limit the engine shares out. The engine needs an open file
//! limit of 2048 or more: see `ulimit -n`. A run that reaches its last
//! height also writes the days that have closed and groups the addresses.

mod progress;

use std::net::SocketAddr;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, ensure};
use bitcoin::Network;
use ingest::clusters::Regrouped;
use ingest::command::{self, EngineArgs};
use ingest::follow::{Config, Event, Grouped, follow, follow_engine};
use ingest::memory::{self, Memory};
use ingest::multi_fetch::DEFAULT_PEERS;
use progress::Display;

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
        Regrouped::TooShort => println!("{}", progress::clusters_too_short()),
        Regrouped::Unchanged(state) => {
            println!("{}", progress::clusters_unchanged(state.through.0));
        }
        Regrouped::New(state, skipped) => println!(
            "{}",
            progress::clusters_grouped(state.through.0, skipped, state.coinjoin_min)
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
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "--version") {
        println!("{}", ingest::version::LINE);
        return Ok(());
    }
    if command::is_engine(args.peek().map(String::as_str))? {
        args.next();
        run_engine(command::engine_args(args)?).await
    } else {
        run_lmdb(args).await
    }
}

/// The peers `addr` names.
fn peer_list(addr: &str, network: Network) -> anyhow::Result<Vec<SocketAddr>> {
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

    Ok(peers)
}

/// Ends when Ctrl+C is pressed.
async fn ctrl_c() {
    if tokio::signal::ctrl_c().await.is_err() {
        // Without a handler, Ctrl+C simply ends the process.
        std::future::pending::<()>().await;
    }
}

/// Indexes into an engine folder.
async fn run_engine(args: EngineArgs) -> anyhow::Result<()> {
    ensure!(
        args.batch_txs != Some(0),
        "the batch must hold at least one transaction"
    );
    ensure!(args.peers > 0, "there must be at least one peer");
    // A batch that the memory cannot hold is refused here.
    let memory = Memory::new(args.memory_gb, memory::machine(), args.batch_txs)?;
    let batch_txs = usize::try_from(args.batch_txs.unwrap_or(memory.save_txs()))
        .context("the batch does not fit in this machine's addresses")?;

    let peers = peer_list(&args.addr, args.network)?;
    let known = peers.len();

    let config = Config {
        peers,
        magic: args.network.magic(),
        genesis: bitcoin::constants::genesis_block(args.network).block_hash(),
        window: args.window,
        min_peers: args.peers,
        batch_txs,
        last_height: args.last_height,
        memory,
    };

    let start = Instant::now();
    let mut display = Display::new(true);
    let show = move |event: Event<'_>| {
        let opened = matches!(event, Event::Opened(_));
        display.show(&event);
        if opened {
            eprintln!("Saving every {batch_txs} transactions.");
            eprintln!("Connecting, {known} known peer(s)...");
        }
    };
    let grouped = follow_engine(config, &args.folder, ctrl_c(), show)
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
        args.folder.display(),
        start.elapsed().as_secs_f64()
    );

    Ok(())
}

/// Indexes into the LMDB index, from the arguments after the program's
/// name.
async fn run_lmdb(mut args: impl Iterator<Item = String>) -> anyhow::Result<()> {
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
    let min_peers = args
        .next()
        .map(|arg| {
            arg.parse()
                .with_context(|| format!("invalid number of peers: {arg}"))
        })
        .transpose()?
        .unwrap_or(DEFAULT_PEERS);
    ensure!(min_peers > 0, "there must be at least one peer");
    eprintln!("Saving every {batch_txs} transactions.");

    // Before anything is made in them.
    command::lmdb_folder(Path::new(&main_dir))?;
    command::lmdb_folder(Path::new(&utxo_dir))?;
    std::fs::create_dir_all(&main_dir).with_context(|| format!("creating {main_dir}"))?;
    std::fs::create_dir_all(&utxo_dir).with_context(|| format!("creating {utxo_dir}"))?;

    let peers = peer_list(&addr, network)?;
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
        min_peers,
        batch_txs,
        last_height,
        memory,
    };
    let mut display = Display::new(false);
    let main = main_env.clone();
    let target = config.memory.target_bytes();
    follow(config, main_env, utxo_env, ctrl_c(), move |event| {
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
