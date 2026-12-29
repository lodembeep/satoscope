//! Where money came from and where it went, coin by coin, from transaction to
//! transaction (#32), within limits, and with a report of what they left out
//! (#33).
//!
//! A transaction spends coins and makes coins. A coin is followed back to the
//! transaction that made it, or forward to the one that spent it, so the order
//! in time is right by itself. A transaction with several inputs does not say
//! which of them paid which output: coins go into it and coins come out, and
//! no input is linked to an output.
//!
//! A hop is money changing hands. A coin that went back to an address its own
//! transaction spent from is change, and following it is no hop.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksKey, LinksValue};
use engine::Reader;
use ingest::config::{
    DEFAULT_QUERY_DUST, DEFAULT_QUERY_FAN_OUT, DEFAULT_QUERY_HOPS, DEFAULT_QUERY_NODES,
    DEFAULT_QUERY_TXS,
};

use crate::lifeline::{MOST_MEMBERS, merged};
use crate::{QueryError, groups, members};

/// How far what was left out is counted. Counting has to end too.
const COUNT_MOST: u64 = 10_000;

/// A transaction, by its block and its place in it.
pub type TxAt = (Height, TxIndex);

/// Which way a walk goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// From the transactions that paid an address to those that made the
    /// coins they spent, and so on back.
    Ancestors,

    /// From the transactions an address spent in to those that spent the
    /// coins they made, and so on forward.
    Inheritors,
}

/// Where a walk stops.
///
/// Of what a limit cuts, the first is always kept, so the same walk of the
/// same index gives the same answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkLimits {
    /// The most hops from the start.
    pub hops: u32,

    /// The most coins followed from one transaction. The coins of one address
    /// between the same two transactions count as one. Coins that were not
    /// spent lead nowhere, and have as many places of their own.
    pub fan_out: usize,

    /// The most transactions read of the history of what the walk starts
    /// from, from the first on.
    pub txs: usize,

    /// The most transactions of the whole walk, at least one. Those it starts
    /// from get half of them at most. So do the addresses of a group it
    /// starts from, of which there are [`MOST_MEMBERS`] at most.
    pub nodes: usize,

    /// A coin of less than this, in satoshis, is not followed, and takes no
    /// place from one that is.
    pub dust: u64,
}

impl Default for WalkLimits {
    /// 3 hops, 50 coins a transaction, 100 transactions of the history it
    /// starts from, 1,000 transactions in all, and nothing under 546
    /// satoshis, which Bitcoin Core takes for dust in the most common old
    /// kind of output.
    fn default() -> Self {
        Self {
            hops: DEFAULT_QUERY_HOPS,
            fan_out: DEFAULT_QUERY_FAN_OUT,
            txs: DEFAULT_QUERY_TXS,
            nodes: DEFAULT_QUERY_NODES,
            dust: DEFAULT_QUERY_DUST,
        }
    }
}

/// An address a walk reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Node {
    /// The address.
    pub addr_id: AddrId,

    /// Its distance from the nearest start, 0 for a start.
    pub hop: u32,
}

/// A transaction of a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxNode {
    /// Where it is in the chain.
    pub at: TxAt,

    /// Its distance from the transactions the walk starts from.
    pub hop: u32,
}

/// Money from one transaction of a walk to another: the coins of an address
/// that the one made and the other spent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coin {
    /// The transaction that made it.
    pub made: TxAt,

    /// The transaction that spent it.
    pub spent: TxAt,

    /// Whose it was.
    pub addr_id: AddrId,

    /// What it was worth, in satoshis.
    pub amount: u64,

    /// The hop on which the walk took it, from 1.
    pub hop: u32,
}

/// A limit that left something out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Limit {
    /// [`WalkLimits::fan_out`]. What it skipped are coins.
    FanOut,

    /// [`WalkLimits::txs`]. What it skipped are transactions of the starts'
    /// history that were not read.
    Txs,

    /// [`WalkLimits::nodes`]. What it skipped are transactions, or addresses
    /// of a group.
    Nodes,

    /// [`WalkLimits::dust`]. What it skipped are coins.
    Dust,
}

/// Where a limit cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum At {
    /// In the history of an address the walk starts from.
    Address(AddrId),

    /// Among the coins of a transaction.
    Tx(TxAt),
}

/// What one limit left out at one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cut {
    /// The limit.
    pub limit: Limit,

    /// Where. An address is the first the walk starts from, or for the
    /// addresses of a group that did not fit, the last one that did.
    pub at: At,

    /// How many it skipped.
    pub skipped: u64,

    /// Whether there are more than `skipped`, which were not counted.
    pub more: bool,
}

/// What a walk left out because of its limits. The hops are not among them:
/// a walk that ends at the hops it was asked for is whole.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Truncation {
    /// Every place where a limit cut something, in the order of the walk.
    pub cuts: Vec<Cut>,

    /// Transactions that are in the walk, but whose coins were not followed
    /// once [`WalkLimits::nodes`] was reached.
    pub unexplored: usize,
}

impl Truncation {
    /// Whether nothing was left out.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cuts.is_empty() && self.unexplored == 0
    }
}

/// What a walk found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WalkResult {
    /// The addresses whose coins it met, nearest first. The starts come
    /// first.
    pub nodes: Vec<Node>,

    /// The transactions.
    pub txs: Vec<TxNode>,

    /// The coins it followed between them.
    pub coins: Vec<Coin>,

    /// What is missing.
    pub truncation: Truncation,
}

/// Walks from an address.
///
/// # Errors
///
/// Returns an error if the index cannot be read.
pub fn walk(
    reader: &Reader,
    addr_id: AddrId,
    direction: Direction,
    limits: &WalkLimits,
) -> Result<WalkResult, QueryError> {
    from(reader, [Ok(addr_id)], direction, limits)
}

/// Walks from every address of the group that `addr_id` is in.
///
/// # Errors
///
/// As [`walk`], and [`QueryError::NotGrouped`] if the index has no groups.
pub fn walk_group(
    reader: &Reader,
    addr_id: AddrId,
    direction: Direction,
    limits: &WalkLimits,
) -> Result<WalkResult, QueryError> {
    let addresses = members(groups(reader)?, addr_id)?;

    from(reader, addresses, direction, limits)
}

/// Walks from some addresses.
fn from(
    reader: &Reader,
    addresses: impl IntoIterator<Item = Result<AddrId, QueryError>>,
    direction: Direction,
    limits: &WalkLimits,
) -> Result<WalkResult, QueryError> {
    let mut result = WalkResult::default();
    let starts = starts(reader, addresses, direction, limits, &mut result)?;

    spread(starts, direction, limits, result, |at| match direction {
        Direction::Ancestors => back(reader, at, limits),
        Direction::Inheritors => forward(reader, at, limits),
    })
}

/// The transactions a walk starts from: for ancestors those that paid one of
/// `addresses`, for inheritors those one of them spent in. The histories of
/// the addresses are read as one, so that a transaction they share is read
/// once.
fn starts(
    reader: &Reader,
    addresses: impl IntoIterator<Item = Result<AddrId, QueryError>>,
    direction: Direction,
    limits: &WalkLimits,
    result: &mut WalkResult,
) -> Result<Vec<TxAt>, QueryError> {
    let half = limits.nodes.max(1).div_ceil(2);
    let mut addresses = addresses.into_iter();
    let taken: Vec<AddrId> = addresses
        .by_ref()
        .take(half.min(MOST_MEMBERS))
        .collect::<Result<_, _>>()?;
    let (Some(&first), Some(&last)) = (taken.first(), taken.last()) else {
        return Ok(Vec::new());
    };
    result
        .nodes
        .extend(taken.iter().map(|&addr_id| Node { addr_id, hop: 0 }));
    let left_out = skipped(Limit::Nodes, At::Address(last), addresses)?;
    result.truncation.cuts.extend(left_out);

    let mut starts = Vec::new();
    let (mut dust, mut no_room) = (0, 0);
    let mut life = merged(reader, taken)?;
    for row in life.by_ref().take(limits.txs) {
        let row = row?;
        let own = match direction {
            Direction::Ancestors => row.received,
            Direction::Inheritors => row.sent,
        };
        let Some(amount) = own else { continue };
        // Dust paid to them says nothing of who fed them. What they spent
        // counts however small.
        if direction == Direction::Ancestors && amount < limits.dust {
            dust += 1;
        } else if starts.len() == half {
            no_room += 1;
        } else {
            starts.push((row.height, row.tx_index));
        }
    }
    let here = At::Address(first);
    let cuts = &mut result.truncation.cuts;
    cuts.extend(skipped(Limit::Txs, here, life)?);
    cuts.extend(cut(Limit::Dust, here, dust));
    cuts.extend(cut(Limit::Nodes, here, no_room));

    Ok(starts)
}

/// A coin on the far side of a transaction.
struct Far {
    addr_id: AddrId,
    /// Where it leads, or `None` for one that was not spent.
    next: Option<Next>,
}

/// The transaction at the other end of a coin.
struct Next {
    at: TxAt,
    amount: u64,
    /// Whether the coin is change of the transaction that made it.
    change: bool,
}

/// What is on the far side of one transaction, and what the limits left out.
#[derive(Default)]
struct Found {
    coins: Vec<Far>,
    cuts: Vec<Cut>,
}

/// Counts what is left of `rest`, up to [`COUNT_MOST`].
fn skipped<T, E>(
    limit: Limit,
    at: At,
    rest: impl Iterator<Item = Result<T, E>>,
) -> Result<Option<Cut>, E> {
    let mut skipped = 0;
    for row in rest {
        row?;
        if skipped == COUNT_MOST {
            return Ok(Some(Cut {
                limit,
                at,
                skipped,
                more: true,
            }));
        }
        skipped += 1;
    }

    Ok(cut(limit, at, skipped))
}

/// A cut that was counted to its end, if it cut anything.
fn cut(limit: Limit, at: At, skipped: u64) -> Option<Cut> {
    (skipped > 0).then_some(Cut {
        limit,
        at,
        skipped,
        more: false,
    })
}

/// The walk itself, over whatever `expand` says is on the far side of a
/// transaction. It goes breadth first by hops: change is looked at before
/// what is a hop further.
fn spread(
    starts: Vec<TxAt>,
    direction: Direction,
    limits: &WalkLimits,
    mut result: WalkResult,
    mut expand: impl FnMut(TxAt) -> Result<Found, QueryError>,
) -> Result<WalkResult, QueryError> {
    let most = limits.nodes.max(1);
    // The place of each transaction in `result.txs`.
    let mut known = HashMap::new();
    let mut queue = VecDeque::new();
    let mut done = HashSet::new();
    let mut addresses: HashSet<AddrId> = result.nodes.iter().map(|node| node.addr_id).collect();
    for at in starts {
        if let Entry::Vacant(free) = known.entry(at) {
            free.insert(result.txs.len());
            queue.push_back(result.txs.len());
            result.txs.push(TxNode { at, hop: 0 });
        }
    }

    while let Some(number) = queue.pop_front() {
        // One that was found nearer is in the queue twice.
        if done.contains(&number) {
            continue;
        }
        let TxNode { at, hop } = result.txs[number];
        if hop >= limits.hops {
            // So are all those behind it.
            break;
        }
        done.insert(number);
        let found = expand(at)?;
        result.truncation.cuts.extend(found.cuts);

        let mut no_room = HashSet::new();
        for Far { addr_id, next } in found.coins {
            if addresses.insert(addr_id) {
                result.nodes.push(Node {
                    addr_id,
                    hop: hop + 1,
                });
            }
            let Some(next) = next else { continue };
            let there = hop + u32::from(!next.change);
            match known.entry(next.at) {
                Entry::Occupied(known) => {
                    let known = *known.get();
                    if there < result.txs[known].hop {
                        result.txs[known].hop = there;
                        queue.push_front(known);
                    }
                }
                Entry::Vacant(free) => {
                    if result.txs.len() == most {
                        no_room.insert(next.at);
                        continue;
                    }
                    let number = *free.insert(result.txs.len());
                    result.txs.push(TxNode {
                        at: next.at,
                        hop: there,
                    });
                    if next.change {
                        queue.push_front(number);
                    } else {
                        queue.push_back(number);
                    }
                }
            }
            let (made, spent) = match direction {
                Direction::Ancestors => (next.at, at),
                Direction::Inheritors => (at, next.at),
            };
            result.coins.push(Coin {
                made,
                spent,
                addr_id,
                amount: next.amount,
                hop: hop + 1,
            });
        }
        let left_out = cut(Limit::Nodes, At::Tx(at), no_room.len() as u64);
        result.truncation.cuts.extend(left_out);
        if !no_room.is_empty() {
            let waiting: HashSet<usize> = queue
                .iter()
                .copied()
                .filter(|number| !done.contains(number) && result.txs[*number].hop < limits.hops)
                .collect();
            result.truncation.unexplored = waiting.len();
            break;
        }
    }

    Ok(result)
}

/// The coins that the transaction `at` spent, each with the one that made it.
fn back(reader: &Reader, at: TxAt, limits: &WalkLimits) -> Result<Found, QueryError> {
    let sources = reader
        .sources_each([at], |sources| sources)?
        .pop()
        .flatten()
        .ok_or_else(|| mismatch(at))?;

    // The coins of one address from one transaction are followed as one.
    let mut coins: Vec<((AddrId, TxAt), u64)> = Vec::new();
    let mut places = HashMap::new();
    for source in sources {
        let key = (source.addr_id, tx_at(source.made));
        let place = *places.entry(key).or_insert_with(|| {
            coins.push((key, 0));
            coins.len() - 1
        });
        coins[place].1 += source.amount;
    }
    let mut found = Found::default();
    let all = coins.len();
    coins.retain(|&(_, amount)| amount >= limits.dust);
    let here = At::Tx(at);
    found
        .cuts
        .extend(cut(Limit::Dust, here, (all - coins.len()) as u64));
    let kept = coins.len().min(limits.fan_out);
    found
        .cuts
        .extend(cut(Limit::FanOut, here, (coins.len() - kept) as u64));
    coins.truncate(kept);

    // A coin is change if the transaction that made it spent from its address.
    let mut makers = Vec::new();
    let mut asked: HashMap<TxAt, Vec<AddrId>> = HashMap::new();
    for &((addr_id, made), _) in &coins {
        let addresses = asked.entry(made).or_default();
        if addresses.is_empty() {
            makers.push(made);
        }
        addresses.push(addr_id);
    }
    let mut number = 0;
    let changed = reader.links_each(makers.iter().copied(), |row| {
        let mut addresses = asked[&makers[number]].clone();
        let made = makers[number];
        addresses.retain(|&addr_id| spent_from(made, &row, addr_id));
        number += 1;
        addresses
    })?;
    let mut change = HashSet::new();
    for (&made, addresses) in makers.iter().zip(changed) {
        let addresses = addresses.ok_or_else(|| mismatch(made))?;
        change.extend(addresses.into_iter().map(|addr_id| (addr_id, made)));
    }

    found.coins = coins
        .into_iter()
        .map(|((addr_id, made), amount)| Far {
            addr_id,
            next: Some(Next {
                at: made,
                amount,
                change: change.contains(&(addr_id, made)),
            }),
        })
        .collect();

    Ok(found)
}

/// The coins that the transaction `at` made, each with the one that spent it.
fn forward(reader: &Reader, at: TxAt, limits: &WalkLimits) -> Result<Found, QueryError> {
    let row = reader.links(at.0, at.1)?.ok_or_else(|| mismatch(at))?;

    let (mut dust, mut no_room) = (0, 0);
    // Each coin with where it was spent, if it was.
    let mut coins: Vec<(AddrId, Option<TxAt>)> = Vec::new();
    // Coins that lead on, and coins that do not, have places of their own: a
    // large payment that was mostly not spent does not end a trail.
    let (mut followed, mut ends) = (0, 0);
    for output in &row.outputs {
        if output.amount < limits.dust {
            dust += 1;
            continue;
        }
        // Past the most, its coins are not even looked up.
        if followed >= limits.fan_out {
            no_room += 1;
            continue;
        }
        let spends = reader.spends(output.addr_id, at.0, at.1)?;
        let mut spenders: Vec<TxAt> = spends.into_iter().map(|(_, by)| tx_at(by)).collect();
        spenders.sort_unstable();
        spenders.dedup();
        if spenders.is_empty() {
            if ends < limits.fan_out {
                ends += 1;
                coins.push((output.addr_id, None));
            } else {
                no_room += 1;
            }
        }
        for by in spenders {
            if followed < limits.fan_out {
                followed += 1;
                coins.push((output.addr_id, Some(by)));
            } else {
                no_room += 1;
            }
        }
    }

    // What each was worth is in the sources of the one that spent it.
    let mut spenders: Vec<TxAt> = coins.iter().filter_map(|&(_, by)| by).collect();
    spenders.sort_unstable();
    spenders.dedup();
    let worth = reader.sources_each(spenders.iter().copied(), |sources| {
        sources
            .into_iter()
            .filter(|source| tx_at(source.made) == at)
            .map(|source| (source.addr_id, source.amount))
            .collect::<Vec<_>>()
    })?;
    let mut amounts = HashMap::new();
    for (&by, coins) in spenders.iter().zip(worth) {
        for (addr_id, amount) in coins.ok_or_else(|| mismatch(by))? {
            *amounts.entry((addr_id, by)).or_insert(0) += amount;
        }
    }

    let mut found = Found::default();
    let here = At::Tx(at);
    found.cuts.extend(cut(Limit::Dust, here, dust));
    found.cuts.extend(cut(Limit::FanOut, here, no_room));
    for (addr_id, by) in coins {
        let next = match by {
            Some(by) => Some(Next {
                at: by,
                amount: *amounts.get(&(addr_id, by)).ok_or_else(|| mismatch(by))?,
                change: spent_from(at, &row, addr_id),
            }),
            None => None,
        };
        found.coins.push(Far { addr_id, next });
    }

    Ok(found)
}

/// Whether the transaction `at` spent a coin of `addr_id`, which makes a coin
/// it pays that address change. A coinbase spends none: one that repeats an
/// earlier coinbase has its coin among the inputs of its row.
fn spent_from((_, tx_index): TxAt, row: &LinksValue, addr_id: AddrId) -> bool {
    tx_index != TxIndex(0) && row.inputs.iter().any(|input| input.addr_id == addr_id)
}

fn tx_at(key: LinksKey) -> TxAt {
    (key.height, key.tx_index)
}

/// The index does not agree with itself about the transaction `at`.
fn mismatch((height, tx_index): TxAt) -> QueryError {
    QueryError::Mismatch { height, tx_index }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDE: WalkLimits = WalkLimits {
        hops: 10,
        fan_out: 100,
        txs: 100,
        nodes: 100,
        dust: 0,
    };

    fn at(number: u32) -> TxAt {
        (Height(number), TxIndex(0))
    }

    /// Walks a drawn graph forward: transaction `n` pays into `graph[n]`,
    /// where `(m, change)` is a coin of address `m` that transaction `m`
    /// spends.
    fn over(
        graph: &[&[(u32, bool)]],
        starts: &[u32],
        limits: &WalkLimits,
    ) -> (WalkResult, Vec<u32>) {
        let mut asked = Vec::new();
        let starts = starts.iter().map(|&number| at(number)).collect();
        let result = spread(
            starts,
            Direction::Inheritors,
            limits,
            WalkResult::default(),
            |tx| {
                asked.push(tx.0.0);
                let near = graph.get(tx.0.0 as usize).copied().unwrap_or(&[]);
                let coins = near.iter().map(|&(number, change)| Far {
                    addr_id: AddrId(number),
                    next: Some(Next {
                        at: at(number),
                        amount: 1,
                        change,
                    }),
                });
                Ok(Found {
                    coins: coins.collect(),
                    cuts: Vec::new(),
                })
            },
        )
        .unwrap();

        (result, asked)
    }

    fn txs(result: &WalkResult) -> Vec<(u32, u32)> {
        result.txs.iter().map(|tx| (tx.at.0.0, tx.hop)).collect()
    }

    fn coins(result: &WalkResult) -> Vec<(u32, u32, u32)> {
        let coins = result.coins.iter();
        coins
            .map(|coin| (coin.made.0.0, coin.spent.0.0, coin.hop))
            .collect()
    }

    #[test]
    fn a_loop_ends_and_each_transaction_is_looked_into_once() {
        let graph: [&[(u32, bool)]; 4] = [
            &[(1, false), (2, false)],
            &[(3, false)],
            &[(3, false)],
            &[(0, false)],
        ];
        let (result, asked) = over(&graph, &[0], &WIDE);
        assert_eq!(txs(&result), [(0, 0), (1, 1), (2, 1), (3, 2)]);
        assert_eq!(
            coins(&result),
            [(0, 1, 1), (0, 2, 1), (1, 3, 2), (2, 3, 2), (3, 0, 3)]
        );
        assert_eq!(asked, [0, 1, 2, 3]);
        assert!(result.truncation.is_empty());
    }

    #[test]
    fn change_is_no_hop_and_brings_a_transaction_nearer() {
        // 0 pays 1 and 2. 2 is also reached from 1 as change, and 0 has
        // change of its own in 3, which pays 4.
        let graph: [&[(u32, bool)]; 5] = [
            &[(1, false), (2, false), (3, true)],
            &[(2, true)],
            &[],
            &[(4, false)],
            &[],
        ];
        let limits = WalkLimits { hops: 1, ..WIDE };
        let (result, asked) = over(&graph, &[0], &limits);
        assert_eq!(txs(&result), [(0, 0), (1, 1), (2, 1), (3, 0), (4, 1)]);
        assert_eq!(asked, [0, 3]);
        assert!(result.truncation.is_empty());

        // 2 is one hop away through 1, and no hop further than 1.
        let graph: [&[(u32, bool)]; 3] = [&[(1, false)], &[(2, true)], &[]];
        let (result, asked) = over(&graph, &[0], &WIDE);
        assert_eq!(txs(&result), [(0, 0), (1, 1), (2, 1)]);
        assert_eq!(asked, [0, 1, 2]);
    }

    #[test]
    fn the_hops_end_a_walk_that_is_whole() {
        let graph: [&[(u32, bool)]; 3] = [&[(1, false)], &[(2, false)], &[(3, false)]];
        let limits = WalkLimits { hops: 2, ..WIDE };
        let (result, asked) = over(&graph, &[0], &limits);
        assert_eq!(txs(&result), [(0, 0), (1, 1), (2, 2)]);
        assert_eq!(asked, [0, 1]);
        assert!(result.truncation.is_empty());

        let (result, asked) = over(&graph, &[0], &WalkLimits { hops: 0, ..WIDE });
        assert_eq!(txs(&result), [(0, 0)]);
        assert_eq!(asked, [0; 0]);
    }

    #[test]
    fn a_full_walk_says_what_it_left() {
        let graph: [&[(u32, bool)]; 3] = [
            &[(1, false), (2, false)],
            &[(3, false), (4, false), (5, false), (0, false)],
            &[(6, false)],
        ];
        let limits = WalkLimits { nodes: 4, ..WIDE };
        let (result, asked) = over(&graph, &[0], &limits);
        assert_eq!(txs(&result), [(0, 0), (1, 1), (2, 1), (3, 2)]);
        assert_eq!(coins(&result), [(0, 1, 1), (0, 2, 1), (1, 3, 2), (1, 0, 2)]);
        assert_eq!(asked, [0, 1]);
        let want = Truncation {
            cuts: vec![Cut {
                limit: Limit::Nodes,
                at: At::Tx(at(1)),
                skipped: 2,
                more: false,
            }],
            // 2 and 3.
            unexplored: 2,
        };
        assert_eq!(result.truncation, want);
    }
}
