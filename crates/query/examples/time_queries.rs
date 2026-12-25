//! Times the questions of #36 on a real index: the life of each address, and
//! its walks both ways with the default limits. Give it a normal address, a
//! busy one and an exchange. It only reads, and a running sync never waits.
//!
//! Each question is asked twice. The first time reads from the disk what the
//! system does not have in memory yet: for the time of a true first click,
//! run it before anything else reads the folder.
//!
//! Usage:
//! `cargo run --release -p query --example time_queries -- <folder> <memory-gb> <address>...`

use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use bitcoin::Address;
use engine::Reader;
use query::find;
use query::lifeline::lifeline;
use query::walk::{Direction, WalkLimits, walk};

const USAGE: &str = "usage: time_queries <folder> <memory-gb> <address>...";

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [folder, gb, addresses @ ..] = args.as_slice() else {
        bail!(USAGE);
    };
    if addresses.is_empty() {
        bail!(USAGE);
    }
    let gb: u64 = gb
        .parse()
        .with_context(|| format!("{gb} is not a number of GB"))?;
    let bytes = gb.checked_mul(1_000_000_000).context("too many GB")?;

    let start = Instant::now();
    let reader = Reader::open(folder, bytes)
        .with_context(|| format!("could not open the index {folder}"))?;
    println!("opened in {}", millis(start.elapsed()));

    for address in addresses {
        let script = address
            .parse::<Address<_>>()
            .with_context(|| format!("{address} is not an address"))?
            .assume_checked()
            .script_pubkey();
        let Some(addr_id) = find(&reader, &script)? else {
            println!("{address}: not in the index");
            continue;
        };
        println!("{address}:");

        let (txs, times) = twice(|| {
            let mut txs = 0;
            for appearance in lifeline(&reader, addr_id)? {
                appearance?;
                txs += 1;
            }
            Ok(txs)
        })?;
        println!("  lifeline, {txs} transactions: {times}");
        for direction in [Direction::Ancestors, Direction::Inheritors] {
            let limits = WalkLimits::default();
            let (found, times) = twice(|| Ok(walk(&reader, addr_id, direction, &limits)?))?;
            println!(
                "  {direction:?}, {} addresses, {}: {times}",
                found.nodes.len(),
                if found.truncation.is_empty() {
                    "whole"
                } else {
                    "cut by the limits"
                }
            );
        }
    }

    Ok(())
}

/// The answer to a question asked twice, and both times.
fn twice<T>(mut ask: impl FnMut() -> anyhow::Result<T>) -> anyhow::Result<(T, String)> {
    let start = Instant::now();
    ask()?;
    let first = start.elapsed();
    let start = Instant::now();
    let answer = ask()?;
    let times = format!("first {}, then {}", millis(first), millis(start.elapsed()));

    Ok((answer, times))
}

fn millis(time: Duration) -> String {
    format!("{:.1} ms", time.as_secs_f64() * 1_000.0)
}
