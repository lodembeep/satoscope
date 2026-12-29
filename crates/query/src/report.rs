//! What the command `query` prints about an address.

use std::collections::VecDeque;
use std::fmt;
use std::io::Write;

use bitcoin::{Address, Network, Script};
use codec::primitives::AddrId;
use engine::Reader;
use ingest::block_source::BlockAccess;
use ingest::command::QueryLimits;
use ingest::config::DEFAULT_QUERY_ROWS;

use crate::QueryError;
use crate::details::BlockCache;
use crate::lifeline::{Appearance, lifeline};
use crate::walk::{Cut, Direction, Limit, Truncation, WalkLimits, walk};

/// How far the walks go and how much of each list is printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shown {
    /// The limits of both walks.
    pub limits: WalkLimits,
    /// The rows of a list printed at its start, and of a lifeline also at its
    /// end.
    pub rows: usize,
    /// Every row is printed, whatever `rows` says.
    pub all: bool,
}

impl Default for Shown {
    /// The default limits and 10 rows.
    fn default() -> Self {
        Self {
            limits: WalkLimits::default(),
            rows: DEFAULT_QUERY_ROWS,
            all: false,
        }
    }
}

impl Shown {
    /// The defaults, with what the config file sets in their place.
    #[must_use]
    pub fn new(set: &QueryLimits, all: bool) -> Self {
        let default = Self::default();
        let limits = default.limits;
        Self {
            limits: WalkLimits {
                hops: set.hops.unwrap_or(limits.hops),
                fan_out: set.fan_out.unwrap_or(limits.fan_out),
                txs: set.txs.unwrap_or(limits.txs),
                nodes: set.nodes.unwrap_or(limits.nodes),
                dust: set.dust.unwrap_or(limits.dust),
            },
            rows: set.rows.unwrap_or(default.rows),
            all,
        }
    }
}

/// Why a report ended early.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    /// The question has no answer.
    #[error(transparent)]
    Query(#[from] QueryError),

    /// It could not be printed.
    #[error("could not print: {0}")]
    Print(#[from] std::io::Error),
}

/// Where what the index does not hold comes from.
pub struct Fetch<'a, S> {
    /// The blocks fetched last.
    pub cache: &'a BlockCache,
    /// Where the others are fetched.
    pub source: &'a mut S,
    /// The chain, which addresses are written for.
    pub network: Network,
}

/// Prints the life of an address, then its ancestors and its inheritors
/// within the limits of `shown`, and what the limits left out.
///
/// The index has numbers for addresses and transactions. With `fetch`, their
/// text and txids are read in blocks that are fetched, only for the rows
/// printed.
///
/// # Errors
///
/// Returns an error if the index cannot be read, a block cannot be fetched or
/// `out` cannot be written to.
pub fn print<S: BlockAccess>(
    out: &mut impl Write,
    reader: &Reader,
    addr_id: AddrId,
    shown: &Shown,
    mut fetch: Option<Fetch<'_, S>>,
) -> Result<(), ReportError> {
    let tip = reader.tip().map_err(QueryError::from)?;
    let balance = reader.balance(addr_id).map_err(QueryError::from)?;
    writeln!(out, "Address {}", name(reader, addr_id, &mut fetch)?)?;
    if let Some(tip) = tip {
        writeln!(out, "Balance {} BTC at block {}", Btc(balance), tip.0)?;
    }

    writeln!(out, "\nTransactions, oldest first")?;
    writeln!(
        out,
        "{:>12} {:>20} {:>20} {:>20}",
        "block:tx", "sent", "received", "balance"
    )?;
    let mut count = 0_u64;
    let mut last = VecDeque::new();
    for appearance in lifeline(reader, addr_id)? {
        let appearance = appearance?;
        count += 1;
        if shown.all || count <= shown.rows as u64 {
            row(out, reader, &appearance, &mut fetch)?;
        } else {
            last.push_back(appearance);
            if last.len() > shown.rows {
                last.pop_front();
            }
        }
    }
    let hidden = count.saturating_sub(shown.rows as u64 + last.len() as u64);
    if !shown.all && hidden > 0 {
        writeln!(out, "{:>12} {hidden} more (--all prints them)", "...")?;
    }
    for appearance in &last {
        row(out, reader, appearance, &mut fetch)?;
    }
    writeln!(out, "{count} in all")?;

    for direction in [Direction::Ancestors, Direction::Inheritors] {
        walked(out, reader, addr_id, direction, shown, &mut fetch)?;
    }

    if let Some(fetch) = fetch {
        let (hits, misses) = fetch.cache.hits_and_misses();
        let asked = (hits + misses).max(1);
        writeln!(
            out,
            "\nBlocks: {misses} fetched, {hits} found in memory ({}%)",
            hits * 100 / asked
        )?;
    }

    Ok(())
}

/// One transaction of a lifeline.
fn row<S: BlockAccess>(
    out: &mut impl Write,
    reader: &Reader,
    appearance: &Appearance,
    fetch: &mut Option<Fetch<'_, S>>,
) -> Result<(), ReportError> {
    let side = |amount: Option<u64>| amount.map_or("-".to_string(), |sats| Btc(sats).to_string());
    let (height, tx_index) = (appearance.height, appearance.tx_index);
    write!(
        out,
        "{:>12} {:>20} {:>20} {:>20}",
        format!("{}:{}", height.0, tx_index.0),
        side(appearance.sent),
        side(appearance.received),
        Btc(appearance.balance).to_string()
    )?;
    if let Some(fetch) = fetch {
        let details = fetch
            .cache
            .tx_details(reader, fetch.source, height, tx_index)?
            .ok_or(QueryError::Mismatch { height, tx_index })?;
        write!(out, "  {}", details.txid)?;
    }
    writeln!(out)?;

    Ok(())
}

/// A walk, nearest addresses first.
fn walked<S: BlockAccess>(
    out: &mut impl Write,
    reader: &Reader,
    addr_id: AddrId,
    direction: Direction,
    shown: &Shown,
    fetch: &mut Option<Fetch<'_, S>>,
) -> Result<(), ReportError> {
    let limits = &shown.limits;
    let found = walk(reader, addr_id, direction, limits)?;
    let what = match direction {
        Direction::Ancestors => "Ancestors, who may have fed it",
        Direction::Inheritors => "Inheritors, whom it may have fed",
    };
    // The first is the address itself.
    let others = &found.nodes[1..];
    writeln!(
        out,
        "\n{what}: {} within {} hops",
        others.len(),
        limits.hops
    )?;
    let rows = if shown.all { others.len() } else { shown.rows };
    for node in others.iter().take(rows) {
        writeln!(
            out,
            "{:>12} {}",
            format!("hop {}", node.hop),
            name(reader, node.addr_id, fetch)?
        )?;
    }
    if others.len() > rows {
        let hidden = others.len() - rows;
        writeln!(out, "{:>12} {hidden} more (--all prints them)", "...")?;
    }
    left_out(out, &found.truncation)?;

    Ok(())
}

/// What the limits left out, in words.
fn left_out(out: &mut impl Write, truncation: &Truncation) -> std::io::Result<()> {
    let limits = [
        (Limit::FanOut, "coins past the most a transaction gets"),
        (Limit::Txs, "transactions not read"),
        (Limit::Nodes, "past the most of a walk"),
        (Limit::Dust, "coins of dust"),
    ];
    for (limit, what) in limits {
        let cuts: Vec<&Cut> = truncation
            .cuts
            .iter()
            .filter(|cut| cut.limit == limit)
            .collect();
        if cuts.is_empty() {
            continue;
        }
        let skipped: u64 = cuts.iter().map(|cut| cut.skipped).sum();
        let least = if cuts.iter().any(|cut| cut.more) {
            "at least "
        } else {
            ""
        };
        writeln!(
            out,
            "  Not whole: {least}{skipped} {what}, in {} place(s)",
            cuts.len()
        )?;
    }
    if truncation.unexplored > 0 {
        writeln!(
            out,
            "  Not whole: {} transaction(s) reached and not followed",
            truncation.unexplored
        )?;
    }

    Ok(())
}

/// The id of an address, and with `fetch` its text.
fn name<S: BlockAccess>(
    reader: &Reader,
    addr_id: AddrId,
    fetch: &mut Option<Fetch<'_, S>>,
) -> Result<String, QueryError> {
    let id = addr_id.0;
    let Some(fetch) = fetch else {
        return Ok(format!("id {id}"));
    };
    let script = fetch.cache.script_of(reader, fetch.source, addr_id)?;

    Ok(script.map_or_else(
        || format!("id {id}"),
        |script| format!("{} (id {id})", text(&script, fetch.network)),
    ))
}

/// How a scriptPubKey is written. A bare public key has no address.
fn text(script: &Script, network: Network) -> String {
    Address::from_script(script, network).map_or_else(
        |_| match script.p2pk_public_key() {
            Some(key) => format!("public key {key}"),
            None => format!("script {}", script.to_hex_string()),
        },
        |address| address.to_string(),
    )
}

/// Satoshis, written in BTC.
struct Btc(u64);

impl fmt::Display for Btc {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "{}.{:08}", self.0 / 100_000_000, self.0 % 100_000_000)
    }
}
