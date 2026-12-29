//! `satoscope query`: prints what the index knows about an address, its
//! transactions, who may have fed it and whom it may have fed. It only reads
//! the index, and a running sync never waits.
//!
//! The index holds no address as text and no txid: addresses are printed as
//! the ids the index gave them, and an id can be asked about too. `--details`
//! fetches the blocks that have the text and the txids of the rows printed
//! from public peers, which then know which blocks were asked for.

use std::io::stdout;

use ::query::details::BlockCache;
use ::query::find;
use ::query::report::{Fetch, Shown, print};
use anyhow::{Context, bail, ensure};
use bitcoin::address::NetworkUnchecked;
use bitcoin::{Address, Network};
use codec::primitives::AddrId;
use engine::Reader;
use ingest::command::{Typed, query_args};
use ingest::config;
use ingest::memory::{self, Memory};
use ingest::single_fetch::PeerBlocks;

/// Runs `query` about `address`, an address or its id in the index.
///
/// # Errors
///
/// Returns an error if the options or the config file are wrong, the index
/// cannot be read, or it does not have the address.
pub fn run(address: String, typed: Typed, all: bool, details: bool) -> anyhow::Result<()> {
    let home = crate::home();
    if let Some(created) = config::create(home.as_deref()) {
        eprintln!("{created}");
    }
    let (args, from_file) = query_args(address, typed, all, details, home.as_deref())?;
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
