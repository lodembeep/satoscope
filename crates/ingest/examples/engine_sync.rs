//! Indexes the chain from public peers into the engine's folder, as
//! `index_chain` does into LMDB.
//!
//! Usage: `cargo run --release -p ingest --example engine_sync -- <addr> <window> <folder> <network> <last-height> <memory-gb> [batch-txs] [peers]`
//!
//! The arguments are those of `index_chain`, in its order, with one folder
//! for its two. With `seeds` as the address, it downloads from many public
//! mainnet peers, found through the DNS seeds of Bitcoin Core. Any other
//! address is a single peer, and the window is how many blocks to request
//! from it at once. The folder is the engine's own: a new one, or one an
//! earlier run of this made, which is then continued. With `tip` as the last
//! height, it follows the chain instead of stopping. The memory, in GB, is
//! the limit the engine shares out. The batch is how many transactions are
//! saved at once: by default 200,000, or fewer if the memory is too small
//! for them. The peers are how many to download from at once, at least, 100
//! by default. The engine needs an open file limit of 2048 or more: see
//! `ulimit -n`.
//!
//! Ctrl+C saves what is done and exits. A run that reaches its last height
//! also writes the days that have closed and groups the addresses.

mod progress;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context, ensure};
use bitcoin::Network;
use ingest::follow::{Config, Event, Grouped, follow_engine};
use ingest::memory::{self, Memory};
use ingest::multi_fetch::DEFAULT_PEERS;
use progress::Display;

const USAGE: &str = "usage: engine_sync <addr> <window> <folder> <network> <last-height|tip> <memory-gb> [batch-txs] [peers]";

/// The number `arg` is, or an error that names what it is for.
fn number<T: std::str::FromStr>(arg: &str, what: &str) -> anyhow::Result<T>
where
    T::Err: std::error::Error + Send + Sync + 'static,
{
    arg.parse()
        .with_context(|| format!("invalid {what}: {arg}"))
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut required = || args.next().context(USAGE);
    let addr = required()?;
    let window = number(&required()?, "window")?;
    let dir = PathBuf::from(required()?);
    let network = required()?;
    let network: Network = network
        .parse()
        .with_context(|| format!("invalid network: {network}"))?;
    let last_height = required()?;
    let last_height = match last_height.as_str() {
        "tip" => None,
        height => Some(number(height, "last height")?),
    };
    let gb = number(&required()?, "memory in GB")?;
    let entered_batch: Option<u64> = args
        .next()
        .map(|arg| number(&arg, "batch size"))
        .transpose()?;
    ensure!(
        entered_batch != Some(0),
        "the batch must hold at least one transaction"
    );
    let min_peers = args
        .next()
        .map(|arg| number(&arg, "number of peers"))
        .transpose()?
        .unwrap_or(DEFAULT_PEERS);
    ensure!(min_peers > 0, "there must be at least one peer");
    // A batch that the memory cannot hold is refused here.
    let memory = Memory::new(gb, memory::machine(), entered_batch)?;
    let batch_txs = usize::try_from(entered_batch.unwrap_or(memory.save_txs()))
        .context("the batch does not fit in this machine's addresses")?;

    let peers = peer_list(&addr, network)?;
    let known = peers.len();

    let config = Config {
        peers,
        magic: network.magic(),
        genesis: bitcoin::constants::genesis_block(network).block_hash(),
        window,
        min_peers,
        batch_txs,
        last_height,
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
    let show = move |event: Event<'_>| {
        let opened = matches!(event, Event::Opened(_));
        display.show(&event);
        if opened {
            eprintln!("Saving every {batch_txs} transactions.");
            eprintln!("Connecting, {known} known peer(s)...");
        }
    };
    let grouped = follow_engine(config, &dir, ctrl_c, show)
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
