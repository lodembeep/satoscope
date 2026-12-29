//! Prints what an index knows about an address: its transactions, who may
//! have fed it and whom it may have fed. It only reads the index, and a
//! running sync never waits.
//!
//! Usage: `cargo run --release -p query -- <address|id> [folder] [memory-gb] [--all] [--details]`
//!
//! The folder and the memory are read from
//! `~/.config/satoscope/satoscope.toml` if they are not typed. The same file
//! can set `query_hops`, `query_fan_out`, `query_txs`, `query_nodes`,
//! `query_dust` and `query_rows`. The index holds
//! no address as text and no txid: addresses are printed as the ids the index
//! gave them, and an id can be asked about too. `--details` fetches the blocks
//! that have the text and the txids of the rows printed from public peers,
//! which then know which blocks were asked for. `--all` prints every row
//! instead of the first and last ones.

use std::io::stdout;
use std::path::PathBuf;

use anyhow::{Context, bail, ensure};
use bitcoin::address::NetworkUnchecked;
use bitcoin::{Address, Network};
use codec::primitives::AddrId;
use engine::Reader;
use ingest::command::query_args;
use ingest::memory::{self, Memory};
use ingest::single_fetch::PeerBlocks;
use query::details::BlockCache;
use query::find;
use query::report::{Fetch, Shown, print};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "--version") {
        println!("{}", ingest::version::LINE);
        return Ok(());
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    let (args, from_file) = query_args(args, home.map(PathBuf::from).as_deref())?;
    if let Some(from_file) = from_file {
        eprintln!("{from_file}");
    }

    // Refuses a limit the machine does not have, as a sync does.
    Memory::new(args.memory_gb, memory::machine(), None)?;
    let bytes = args.memory_gb * 1_000_000_000;
    // A quarter is for the blocks fetched.
    let cache_bytes = if args.details { bytes / 4 } else { 0 };
    let reader = Reader::open(&args.folder, bytes - cache_bytes)
        .with_context(|| format!("could not open the index {}", args.folder.display()))?;
    let addr_id = asked(&reader, &args.address, args.network)?;

    let shown = Shown::new(&args.limits, args.all);
    let mut out = stdout().lock();
    if args.details {
        let network = args.network.unwrap_or(Network::Bitcoin);
        ensure!(
            network == Network::Bitcoin,
            "--details only works on the `bitcoin` network"
        );
        eprintln!("Asking public peers for blocks...");
        let peers = ingest::peers::from_dns_seeds();
        ensure!(!peers.is_empty(), "no DNS seed answered");
        let fetch = Fetch {
            cache: &BlockCache::new(usize::try_from(cache_bytes)?),
            source: &mut PeerBlocks::new(peers, network.magic()),
            network,
        };
        print(&mut out, &reader, addr_id, &shown, Some(fetch))?;
    } else {
        print::<PeerBlocks>(&mut out, &reader, addr_id, &shown, None)?;
    }

    Ok(())
}

/// The id of what was typed: an id, or an address.
fn asked(reader: &Reader, typed: &str, network: Option<Network>) -> anyhow::Result<AddrId> {
    let tip = reader.tip()?.map_or(0, |tip| tip.0);
    if let Ok(id) = typed.parse() {
        let next = reader.next_addr_id()?.0;
        ensure!(id < next, "the index has no address {id}: it has {next}");
        return Ok(AddrId(id));
    }

    let address: Address<NetworkUnchecked> = typed
        .parse()
        .with_context(|| format!("{typed} is not a Bitcoin address"))?;
    let address = match network {
        Some(network) => address.require_network(network)?,
        None => address.assume_checked(),
    };
    let Some(addr_id) = find(reader, &address.script_pubkey())? else {
        bail!(
            "{typed} is not in the index, which ends at block {tip}. It may have been used only \
             later, or only through its bare public key"
        );
    };

    Ok(addr_id)
}
