//! `satoscope sync`: indexes the whole chain from public peers, then follows
//! it and indexes new blocks as they come.
//!
//! Ctrl+C, or `SIGTERM` on Linux, saves what is indexed and exits. Running it
//! again resumes.
//!
//! With `seeds` as the address, it downloads from many public mainnet peers,
//! found through the DNS seeds of Bitcoin Core. Any other address is a single
//! peer, and the window is how many blocks to request from it at once. The
//! peers are how many to download from at once, at least.
//!
//! The folder is the engine's own: a new one, or one an earlier run made,
//! which is then continued; any other is refused and left as it is. With
//! `tip` as the last height, it follows the chain instead of stopping. The
//! memory, in GB, is the limit the engine shares out. A batch entered with a
//! memory that cannot hold it is refused, naming the largest that fits. The
//! engine needs an open file limit of 2048 or more, and raises a lower one to
//! it where the hard limit allows: see `ulimit -Hn`. A run
//! that reaches its last height also writes the days that have closed and
//! groups the addresses. The groups keep the `CoinJoin` limit they were made
//! with: `satoscope regroup` makes them again with the file's.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use anyhow::{Context, ensure};
use bitcoin::Network;
use ingest::command::{self, EngineArgs, Typed};
use ingest::config;
use ingest::follow::{Config, Event, Grouped, follow_engine};
use ingest::memory::{self, Memory};

use crate::progress::{self, Display};

/// Printed when the sync is asked to stop, before what is indexed is saved.
const STOPPING: &str = "Stopping: saving what is indexed before exiting...";

/// Reads what was typed, and the config file for the rest, and syncs.
///
/// # Errors
///
/// Returns an error if a setting is wrong or missing, or the sync fails.
pub fn run(typed: Typed) -> anyhow::Result<()> {
    let home = crate::home();
    if let Some(created) = config::create(home.as_deref()) {
        eprintln!("{created}");
    }
    let (args, from_file) = command::engine_args(typed, home.as_deref())?;
    if let Some(from_file) = from_file {
        eprintln!("{from_file}");
    }

    index(&args)
}

/// Says what the grouping of an engine folder did.
pub fn tell_grouped(grouped: Grouped) {
    match grouped {
        Grouped::TooShort => println!("{}", progress::clusters_too_short()),
        Grouped::Unchanged(through) => println!("{}", progress::clusters_unchanged(through)),
        Grouped::New {
            through,
            coinjoins,
            coinjoin_min,
        } => println!(
            "{}",
            progress::clusters_grouped(through, coinjoins, coinjoin_min)
        ),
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
        vec![addr.parse().with_context(|| {
            format!("invalid peer address: {addr} (see --addr, or `addr` in the file)")
        })?]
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

/// Ends when the sync is asked to stop: Ctrl+C, or `SIGTERM` on Linux.
async fn asked_to_stop() {
    tokio::select! {
        () = ctrl_c() => {}
        () = os::terminated() => {}
    }
}

/// Indexes into an engine folder.
#[tokio::main]
async fn index(args: &EngineArgs) -> anyhow::Result<()> {
    ensure!(
        args.batch_txs != Some(0),
        "the batch must hold at least one transaction: see --batch-txs, or `batch_txs` in the file"
    );
    ensure!(
        args.peers > 0,
        "there must be at least one peer: see --peers, or `peers` in the file"
    );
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
    // Shared with what says that the sync is stopping.
    let display = Arc::new(Mutex::new(Display::new()));
    let shown = Arc::clone(&display);
    let stop = async move {
        asked_to_stop().await;
        let mut display = display.lock().unwrap_or_else(PoisonError::into_inner);
        display.line(STOPPING);
    };
    // Said again where the grouping is told.
    let kept = Arc::new(OnceLock::new());
    let told = Arc::clone(&kept);
    let show = move |event: Event<'_>| {
        if let Event::CoinJoinKept { asked, stored } = event {
            let _ = told.set((asked, stored));
        }
        let opened = matches!(event, Event::Opened(_));
        shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .show(&event);
        if opened {
            eprintln!("Saving every {batch_txs} transactions.");
            eprintln!("Connecting, {known} known peer(s)...");
        }
    };
    let grouped = follow_engine(config, &args.folder, args.coinjoin_min, stop, show)
        .await
        .context("following the chain")?;

    if let Some(grouped) = grouped {
        tell_grouped(grouped);
        if let Some(&(asked, stored)) = kept.get() {
            println!("{}", progress::coinjoin_kept(asked, stored));
        }
    }

    println!(
        "Engine folder at {}, done in {:.1} s",
        args.folder.display(),
        start.elapsed().as_secs_f64()
    );

    Ok(())
}
