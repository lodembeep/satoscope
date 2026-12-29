//! Who fed an address and whom it fed, from address to address (#32), within
//! limits, and with a report of what they left out (#33).
//!
//! The walk goes by who was in a transaction with whom. It does not look at
//! the order of the transactions: an ancestor's ancestor may have paid it
//! after it paid on. A transaction with several inputs does not say which of
//! them paid which output, so each is linked to all.

use std::collections::{HashMap, HashSet, VecDeque};
use std::num::NonZeroUsize;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksEntry, LinksValue};
use engine::Reader;
use lru::LruCache;

use crate::{QueryError, groups, members};

/// The transactions read at a time.
const BATCH: usize = 64;

/// The addresses of a row that is held during a walk, at least.
const LARGE_ROW: usize = 1_000;

/// The large rows held at most. The largest have some 100,000 addresses, so
/// they take a few MB at most each.
const LARGE_ROWS: NonZeroUsize = NonZeroUsize::new(8).unwrap();

/// How far what was left out is counted. Counting has to end too.
const COUNT_MOST: u64 = 10_000;

/// Which way a walk goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// To the inputs of the transactions that paid an address.
    Ancestors,

    /// To the outputs of the transactions an address spent in.
    Inheritors,
}

/// Where a walk stops.
///
/// Of what a limit cuts, the first by position in the chain is always kept,
/// so the same walk of the same index gives the same answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkLimits {
    /// The most hops from the start.
    pub hops: u32,

    /// The most neighbours taken of one address.
    pub fan_out: usize,

    /// The most transactions read of one address, from its first on.
    pub txs: usize,

    /// The most addresses of the whole walk, at least one. The addresses it
    /// starts from get half of them at most, so that a large group leaves
    /// room for others.
    pub nodes: usize,

    /// The least a neighbour must have paid or got in a transaction, in
    /// satoshis. It is asked of those the other limits kept.
    pub dust: u64,
}

impl Default for WalkLimits {
    /// 3 hops, 50 neighbours and 100 transactions an address, 1,000 addresses
    /// in all, and nothing under 546 satoshis, which Bitcoin Core takes for
    /// dust in the most common old kind of output.
    fn default() -> Self {
        Self {
            hops: 3,
            fan_out: 50,
            txs: 100,
            nodes: 1_000,
            dust: 546,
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

/// Two addresses that a transaction links, once however many do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    /// The one that spent.
    pub from: AddrId,

    /// The one that was paid.
    pub to: AddrId,

    /// The hop on which the walk took it, from 1.
    pub hop: u32,

    /// The block of the first transaction read that links them.
    pub height: Height,

    /// That transaction in the block.
    pub tx_index: TxIndex,
}

/// A limit that left something out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Limit {
    /// [`WalkLimits::fan_out`]. What it skipped is counted once for each
    /// transaction read, so an address can count more than once.
    FanOut,

    /// [`WalkLimits::txs`], or enough neighbours found before the last
    /// transaction. What it skipped are transactions that were not read.
    Txs,

    /// [`WalkLimits::nodes`]. What it skipped are addresses.
    Nodes,

    /// [`WalkLimits::dust`]. What it skipped are addresses.
    Dust,
}

/// What one limit left out at one address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cut {
    /// The limit.
    pub limit: Limit,

    /// The address whose neighbours are not all there. For starts that did
    /// not fit, the last start that did.
    pub addr_id: AddrId,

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

    /// Addresses that are in the walk, but whose neighbours were not looked
    /// for once [`WalkLimits::nodes`] was reached.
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
    /// The addresses, nearest first.
    pub nodes: Vec<Node>,

    /// The links it took between them.
    pub edges: Vec<Edge>,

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
    let mut large = large_rows();
    spread([Ok(addr_id)], direction, limits, |addr_id| {
        neighbours(reader, &mut large, addr_id, direction, limits)
    })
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
    let starts = members(groups(reader)?, addr_id)?;

    let mut large = large_rows();
    spread(starts, direction, limits, |addr_id| {
        neighbours(reader, &mut large, addr_id, direction, limits)
    })
}

/// An address next to another.
struct Neighbour {
    addr_id: AddrId,
    height: Height,
    tx_index: TxIndex,
    /// The most it had in one of the transactions read.
    amount: u64,
}

/// The neighbours of one address, and what the limits left out of them.
#[derive(Default)]
struct Found {
    neighbours: Vec<Neighbour>,
    cuts: Vec<Cut>,
}

/// Counts what is left of `rest`, up to [`COUNT_MOST`].
fn skipped<T, E>(
    limit: Limit,
    addr_id: AddrId,
    rest: impl Iterator<Item = Result<T, E>>,
) -> Result<Option<Cut>, E> {
    let mut skipped = 0;
    for row in rest {
        row?;
        if skipped == COUNT_MOST {
            return Ok(Some(Cut {
                limit,
                addr_id,
                skipped,
                more: true,
            }));
        }
        skipped += 1;
    }

    Ok(cut(limit, addr_id, skipped))
}

/// A cut that was counted to its end, if it cut anything.
fn cut(limit: Limit, addr_id: AddrId, skipped: u64) -> Option<Cut> {
    (skipped > 0).then_some(Cut {
        limit,
        addr_id,
        skipped,
        more: false,
    })
}

/// The walk itself, breadth first, over whatever `neighbours` says is next to
/// an address.
fn spread(
    starts: impl IntoIterator<Item = Result<AddrId, QueryError>>,
    direction: Direction,
    limits: &WalkLimits,
    mut neighbours: impl FnMut(AddrId) -> Result<Found, QueryError>,
) -> Result<WalkResult, QueryError> {
    let most = limits.nodes.max(1);
    let mut result = WalkResult::default();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();

    let mut starts = starts.into_iter();
    for start in starts.by_ref().take(most.div_ceil(2)) {
        let addr_id = start?;
        if visited.insert(addr_id) {
            result.nodes.push(Node { addr_id, hop: 0 });
            queue.push_back(Node { addr_id, hop: 0 });
        }
    }
    if let Some(last) = result.nodes.last() {
        let left_out = skipped(Limit::Nodes, last.addr_id, starts)?;
        result.truncation.cuts.extend(left_out);
    }

    while let Some(node) = queue.pop_front() {
        if node.hop >= limits.hops {
            // So are all those behind it.
            break;
        }
        let hop = node.hop + 1;
        let found = neighbours(node.addr_id)?;
        result.truncation.cuts.extend(found.cuts);

        let mut no_room = 0;
        for next in found.neighbours {
            let addr_id = next.addr_id;
            // Marked when it goes in the queue, so it goes in once.
            if !visited.contains(&addr_id) {
                if result.nodes.len() == most {
                    no_room += 1;
                    continue;
                }
                visited.insert(addr_id);
                result.nodes.push(Node { addr_id, hop });
                queue.push_back(Node { addr_id, hop });
            }
            let (from, to) = match direction {
                Direction::Ancestors => (addr_id, node.addr_id),
                Direction::Inheritors => (node.addr_id, addr_id),
            };
            result.edges.push(Edge {
                from,
                to,
                hop,
                height: next.height,
                tx_index: next.tx_index,
            });
        }
        let left_out = cut(Limit::Nodes, node.addr_id, no_room);
        result.truncation.cuts.extend(left_out);
        if result.nodes.len() == most {
            let inside = queue.iter().filter(|node| node.hop < limits.hops);
            result.truncation.unexplored = inside.count();
            break;
        }
    }

    Ok(result)
}

/// The addresses on the other side of the transactions of `addr_id`, first
/// ones first.
fn neighbours(
    reader: &Reader,
    large: &mut LargeRows,
    addr_id: AddrId,
    direction: Direction,
    limits: &WalkLimits,
) -> Result<Found, QueryError> {
    let mut rows = reader.history_iter(addr_id)?;
    let mut near = Near {
        addr_id,
        direction,
        limits,
        kept: Vec::new(),
        at: HashMap::new(),
        no_room: 0,
    };

    let mut left = limits.txs;
    while left > 0 && near.kept.len() < limits.fan_out {
        let txs = rows
            .by_ref()
            .take(left.min(BATCH))
            .map(|row| row.map(|(key, _)| (key.height, key.tx_index)))
            .collect::<Result<Vec<_>, _>>()?;
        if txs.is_empty() {
            break;
        }
        left -= txs.len();
        let mut rest = txs.as_slice();
        while let Some((&first, after)) = rest.split_first() {
            if let Some(row) = large.get(&first) {
                near.take(first, row);
                rest = after;
                continue;
            }
            // Up to the next one that is held, in one go.
            let held = after.iter().position(|tx| large.contains(tx));
            let (read, after) = rest.split_at(held.map_or(rest.len(), |at| at + 1));
            read_rows(reader, large, read, &mut near)?;
            rest = after;
        }
    }

    let mut found = Found::default();
    found.cuts.extend(cut(Limit::FanOut, addr_id, near.no_room));
    found.cuts.extend(skipped(Limit::Txs, addr_id, rows)?);
    let before = near.kept.len();
    near.kept.retain(|next| next.amount >= limits.dust);
    let dust = (before - near.kept.len()) as u64;
    found.cuts.extend(cut(Limit::Dust, addr_id, dust));
    found.neighbours = near.kept;

    Ok(found)
}

/// Reads the rows of `txs` for `near`, and holds the large ones.
fn read_rows(
    reader: &Reader,
    large: &mut LargeRows,
    txs: &[(Height, TxIndex)],
    near: &mut Near<'_>,
) -> Result<(), QueryError> {
    let mut number = 0;
    let read = reader.links_each(txs.iter().copied(), |row| {
        near.take(txs[number], &row);
        if row.inputs.len() + row.outputs.len() >= LARGE_ROW {
            large.put(txs[number], row);
        }
        number += 1;
    })?;
    if let Some(at) = read.iter().position(Option::is_none) {
        let (height, tx_index) = txs[at];
        return Err(QueryError::Mismatch { height, tx_index });
    }

    Ok(())
}

/// The large rows a walk read last. Addresses that are near each other are
/// often in the same large transaction, which is slow to read for each.
type LargeRows = LruCache<(Height, TxIndex), LinksValue>;

fn large_rows() -> LargeRows {
    LruCache::new(LARGE_ROWS)
}

/// Gathers the neighbours of `addr_id`.
struct Near<'a> {
    addr_id: AddrId,
    direction: Direction,
    limits: &'a WalkLimits,
    kept: Vec<Neighbour>,
    /// Where each one is in `kept`.
    at: HashMap<AddrId, usize>,
    no_room: u64,
}

impl Near<'_> {
    /// Takes the neighbours of one transaction.
    fn take(&mut self, (height, tx_index): (Height, TxIndex), row: &LinksValue) {
        let (own, others) = match self.direction {
            Direction::Ancestors => (&row.outputs, &row.inputs),
            Direction::Inheritors => (&row.inputs, &row.outputs),
        };
        let itself = |entry: &LinksEntry| entry.addr_id == self.addr_id;
        if !own.iter().any(itself) {
            return;
        }

        for other in others {
            // Its own change is no link.
            if other.addr_id == self.addr_id {
                continue;
            }
            if let Some(&at) = self.at.get(&other.addr_id) {
                let known = &mut self.kept[at];
                // The first transaction above the dust stands for the link.
                if known.amount < self.limits.dust && other.amount > known.amount {
                    (known.height, known.tx_index) = (height, tx_index);
                    known.amount = other.amount;
                }
            } else if self.kept.len() < self.limits.fan_out {
                self.at.insert(other.addr_id, self.kept.len());
                self.kept.push(Neighbour {
                    addr_id: other.addr_id,
                    height,
                    tx_index,
                    amount: other.amount,
                });
            } else {
                self.no_room += 1;
            }
        }
    }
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

    /// Walks a drawn graph: address `n` is next to `graph[n]`.
    fn over(graph: &[&[u32]], starts: &[u32], limits: &WalkLimits) -> (WalkResult, Vec<u32>) {
        let mut asked = Vec::new();
        let starts = starts.iter().map(|&id| Ok(AddrId(id)));
        let result = spread(starts, Direction::Inheritors, limits, |addr_id| {
            asked.push(addr_id.0);
            let near = graph.get(addr_id.0 as usize).copied().unwrap_or(&[]);
            Ok(Found {
                neighbours: near
                    .iter()
                    .map(|&id| Neighbour {
                        addr_id: AddrId(id),
                        height: Height(0),
                        tx_index: TxIndex(0),
                        amount: 1,
                    })
                    .collect(),
                cuts: Vec::new(),
            })
        })
        .unwrap();

        (result, asked)
    }

    fn nodes(result: &WalkResult) -> Vec<(u32, u32)> {
        let nodes = result.nodes.iter();
        nodes.map(|node| (node.addr_id.0, node.hop)).collect()
    }

    fn edges(result: &WalkResult) -> Vec<(u32, u32, u32)> {
        let edges = result.edges.iter();
        edges
            .map(|edge| (edge.from.0, edge.to.0, edge.hop))
            .collect()
    }

    #[test]
    fn a_loop_ends_and_each_address_is_asked_once_at_its_nearest_hop() {
        // 0 pays 1 and 2, both pay 3, which pays 0.
        let graph: [&[u32]; 4] = [&[1, 2], &[3], &[3], &[0]];
        let (result, asked) = over(&graph, &[0], &WIDE);
        assert_eq!(nodes(&result), [(0, 0), (1, 1), (2, 1), (3, 2)]);
        assert_eq!(
            edges(&result),
            [(0, 1, 1), (0, 2, 1), (1, 3, 2), (2, 3, 2), (3, 0, 3)]
        );
        assert_eq!(asked, [0, 1, 2, 3]);
        assert!(result.truncation.is_empty());
    }

    #[test]
    fn the_hops_end_a_walk_that_is_whole() {
        let graph: [&[u32]; 3] = [&[1], &[2], &[3]];
        let limits = WalkLimits { hops: 2, ..WIDE };
        let (result, asked) = over(&graph, &[0], &limits);
        assert_eq!(nodes(&result), [(0, 0), (1, 1), (2, 2)]);
        assert_eq!(asked, [0, 1]);
        assert!(result.truncation.is_empty());

        let (result, asked) = over(&graph, &[0], &WalkLimits { hops: 0, ..WIDE });
        assert_eq!(nodes(&result), [(0, 0)]);
        assert_eq!(asked, [0; 0]);
    }

    #[test]
    fn a_full_walk_says_what_it_left_and_keeps_links_to_what_it_has() {
        // 1 pays 0 again, after two it has no room for.
        let graph: [&[u32]; 3] = [&[1, 2], &[3, 4, 5, 0], &[6]];
        let limits = WalkLimits { nodes: 4, ..WIDE };
        let (result, asked) = over(&graph, &[0], &limits);
        assert_eq!(nodes(&result), [(0, 0), (1, 1), (2, 1), (3, 2)]);
        assert_eq!(edges(&result), [(0, 1, 1), (0, 2, 1), (1, 3, 2), (1, 0, 2)]);
        assert_eq!(asked, [0, 1]);
        let want = Truncation {
            cuts: vec![Cut {
                limit: Limit::Nodes,
                addr_id: AddrId(1),
                skipped: 2,
                more: false,
            }],
            // 2 and 3.
            unexplored: 2,
        };
        assert_eq!(result.truncation, want);
    }

    #[test]
    fn many_starts_leave_room_for_others_and_are_counted() {
        let starts: Vec<u32> = (0..10).collect();
        let limits = WalkLimits { nodes: 6, ..WIDE };
        let (result, _) = over(&[&[20], &[21]], &starts, &limits);
        assert_eq!(nodes(&result), [(0, 0), (1, 0), (2, 0), (20, 1), (21, 1)]);
        let left_out = Cut {
            limit: Limit::Nodes,
            addr_id: AddrId(2),
            skipped: 7,
            more: false,
        };
        assert_eq!(result.truncation.cuts, [left_out]);

        let starts: Vec<u32> = (0..20_000).collect();
        let (result, _) = over(&[], &starts, &limits);
        let left_out = result.truncation.cuts[0];
        assert_eq!((left_out.skipped, left_out.more), (COUNT_MOST, true));
    }
}
