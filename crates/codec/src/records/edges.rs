//! The links between addresses that one transaction makes, and the rows
//! that store them.
//!
//! Each input address links to each output address of a transaction, once
//! per transaction. A self link, an address to itself, is no link. The
//! transaction at `tx_index` 0 is a coinbase and makes none: it spends no
//! coin, and the input that a repeated coinbase lists is the coin it made
//! unspendable.

use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use crate::error::CodecError;
use crate::primitives::{AddrId, Height, TxIndex};
use crate::records::links::{LinksEntry, LinksKey, LinksValue};
use crate::records::rollups::Day;
use crate::traits::{Decode, Encode};

/// The most links one transaction gets rows for. A transaction with more
/// is stored once, and its links are worked out from `links` on request.
pub const MAX_EDGE_PAIRS: usize = 10_000;

/// A link on a day, the key of a `day_edges` row. Its value is the number
/// of the day's transactions that made it, a u32.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct EdgeKey {
    /// The day.
    pub day: Day,
    /// The input address.
    pub from: AddrId,
    /// The output address.
    pub to: AddrId,
}

/// A big transaction on a day, the key of a `big_edge_txs` row, whose
/// value is empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BigEdgeTxKey {
    /// The day of its block.
    pub day: Day,
    /// Where it is in the chain.
    pub tx: LinksKey,
}

fn three(bytes: &[u8]) -> Result<[u32; 3], CodecError> {
    if bytes.len() != 12 {
        return Err(CodecError::InvalidLength {
            expected: 12,
            actual: bytes.len(),
        });
    }
    let word =
        |i: usize| u32::from_be_bytes(bytes[i * 4..i * 4 + 4].try_into().unwrap_or_default());

    Ok([word(0), word(1), word(2)])
}

fn encode_three(words: [u32; 3]) -> [u8; 12] {
    let mut bytes = [0; 12];
    for (chunk, word) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    bytes
}

impl Encode for EdgeKey {
    type Bytes = [u8; 12];

    fn encode(&self) -> Self::Bytes {
        encode_three([self.day.0, self.from.0, self.to.0])
    }
}

impl Decode for EdgeKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let [day, from, to] = three(bytes)?;

        Ok(Self {
            day: Day(day),
            from: AddrId(from),
            to: AddrId(to),
        })
    }
}

impl Encode for BigEdgeTxKey {
    type Bytes = [u8; 12];

    fn encode(&self) -> Self::Bytes {
        encode_three([self.day.0, self.tx.height.0, self.tx.tx_index.0])
    }
}

impl Decode for BigEdgeTxKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let [day, height, tx_index] = three(bytes)?;

        Ok(Self {
            day: Day(day),
            tx: LinksKey {
                height: Height(height),
                tx_index: TxIndex(tx_index),
            },
        })
    }
}

/// Decodes the count of a `day_edges` row.
///
/// # Errors
///
/// Returns an error if it is not 4 bytes.
pub fn decode_count(bytes: &[u8]) -> Result<u32, CodecError> {
    let bytes: [u8; 4] = bytes.try_into().map_err(|_| CodecError::InvalidLength {
        expected: 4,
        actual: bytes.len(),
    })?;

    Ok(u32::from_be_bytes(bytes))
}

/// The links of one transaction, as (input address, output address).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxEdges {
    /// At most the bound, sorted, each once.
    Pairs(Vec<(AddrId, AddrId)>),

    /// More than the bound: `count` of them.
    Big {
        /// How many links [`pairs`] gives for it.
        count: usize,
    },
}

/// The links of a transaction, or how many there are if it has more than
/// `bound`. The list is built only within the bound.
#[must_use]
pub fn tx_edges(key: &LinksKey, value: &LinksValue, bound: usize) -> TxEdges {
    if key.tx_index.0 == 0 {
        return TxEdges::Pairs(Vec::new());
    }
    let (inputs, outputs) = sides(value);
    let count = inputs.len() * outputs.len() - inputs.intersection(&outputs).count();

    if count > bound {
        TxEdges::Big { count }
    } else {
        TxEdges::Pairs(pairs(key, value).collect())
    }
}

/// Every link of a transaction, whatever its size, sorted, each once, one
/// at a time: a big transaction is never held as a list. A coinbase has
/// none.
pub fn pairs(key: &LinksKey, value: &LinksValue) -> impl Iterator<Item = (AddrId, AddrId)> {
    let (inputs, outputs) = if key.tx_index.0 == 0 {
        (BTreeSet::new(), BTreeSet::new())
    } else {
        sides(value)
    };
    let outputs: Rc<[AddrId]> = outputs.into_iter().collect();

    inputs.into_iter().flat_map(move |from| {
        let outputs = Rc::clone(&outputs);
        (0..outputs.len())
            .map(move |i| (from, outputs[i]))
            .filter(|(from, to)| from != to)
    })
}

fn sides(value: &LinksValue) -> (BTreeSet<AddrId>, BTreeSet<AddrId>) {
    let ids = |side: &[LinksEntry]| {
        side.iter()
            .map(|entry| entry.addr_id)
            .collect::<BTreeSet<_>>()
    };

    (ids(&value.inputs), ids(&value.outputs))
}

/// One slice of the links of a day: those whose input address is from
/// `start` on. The slice ends before the first input address that would
/// take it over its size, unless that is the only one in it, so each
/// input address is in one slice, whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayEdges {
    bound: usize,
    start: AddrId,
    end: Option<AddrId>,
    max_pairs: usize,

    /// Each link of the slice, with how many of the day's transactions
    /// within the bound made it, sorted.
    pub counts: BTreeMap<(AddrId, AddrId), u32>,

    /// The day's big transactions, in chain order. Only the first slice,
    /// from address 0, keeps them.
    pub big: Vec<LinksKey>,
}

impl DayEdges {
    /// An empty slice from `start`, of at most about `max_pairs` links, at
    /// least one, for transactions of at most `bound` links.
    #[must_use]
    pub fn new(bound: usize, start: AddrId, max_pairs: usize) -> Self {
        Self {
            bound,
            start,
            end: None,
            max_pairs: max_pairs.max(1),
            counts: BTreeMap::new(),
            big: Vec::new(),
        }
    }

    /// Adds the links of one transaction that fall in the slice. Pass the
    /// day's transactions in chain order.
    ///
    /// # Errors
    ///
    /// Returns the link whose count does not fit in a u32. The slice is
    /// consumed, since that transaction's other links are already in it.
    pub fn add(mut self, key: &LinksKey, value: &LinksValue) -> Result<Self, (AddrId, AddrId)> {
        // A later slice keeps no big transaction, so one whose input
        // addresses all fall outside it adds nothing, and its links are not
        // worked out.
        if self.start != AddrId(0) {
            let inputs = value.inputs.iter().map(|entry| entry.addr_id);
            let (Some(lowest), Some(highest)) = (inputs.clone().min(), inputs.max()) else {
                return Ok(self);
            };
            if highest < self.start || self.end.is_some_and(|end| lowest >= end) {
                return Ok(self);
            }
        }

        match tx_edges(key, value, self.bound) {
            TxEdges::Pairs(pairs) => {
                for pair in pairs {
                    if pair.0 < self.start || self.end.is_some_and(|end| pair.0 >= end) {
                        continue;
                    }
                    let count = self.counts.entry(pair).or_default();
                    *count = count.checked_add(1).ok_or(pair)?;
                    self.shrink();
                }
            }
            TxEdges::Big { .. } => {
                if self.start == AddrId(0) {
                    self.big.push(*key);
                }
            }
        }

        Ok(self)
    }

    /// Where the next slice starts, if this one ended before the last
    /// address.
    #[must_use]
    pub fn end(&self) -> Option<AddrId> {
        self.end
    }

    fn shrink(&mut self) {
        if self.counts.len() <= self.max_pairs {
            return;
        }
        let (Some(&(first, _)), Some(&(last, _))) =
            (self.counts.keys().next(), self.counts.keys().next_back())
        else {
            return;
        };
        if first != last {
            self.counts.split_off(&(last, AddrId(0)));
            self.end = Some(last);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(tx_index: u32) -> LinksKey {
        LinksKey {
            height: Height(5),
            tx_index: TxIndex(tx_index),
        }
    }

    fn value(inputs: &[u32], outputs: &[u32]) -> LinksValue {
        let side = |ids: &[u32]| {
            ids.iter()
                .map(|&id| LinksEntry {
                    addr_id: AddrId(id),
                    amount: 1,
                })
                .collect()
        };

        LinksValue {
            inputs: side(inputs),
            outputs: side(outputs),
        }
    }

    fn ids(pairs: &[(u32, u32)]) -> TxEdges {
        TxEdges::Pairs(
            pairs
                .iter()
                .map(|&(from, to)| (AddrId(from), AddrId(to)))
                .collect(),
        )
    }

    fn side(range: std::ops::Range<u32>) -> Vec<u32> {
        range.collect()
    }

    /// The links by the plain rule: every input to every output, no self
    /// link, each pair once.
    fn brute_force(inputs: &[u32], outputs: &[u32]) -> Vec<(AddrId, AddrId)> {
        let mut pairs = BTreeSet::new();
        for &from in inputs {
            for &to in outputs {
                if from != to {
                    pairs.insert((AddrId(from), AddrId(to)));
                }
            }
        }
        pairs.into_iter().collect()
    }

    #[test]
    fn rows_round_trip_and_sort_by_day_then_from() {
        let edge = EdgeKey {
            day: Day(14_247),
            from: AddrId(2),
            to: AddrId(1),
        };
        assert_eq!(EdgeKey::decode(&edge.encode()), Ok(edge));
        let later = EdgeKey {
            day: Day(14_248),
            from: AddrId(0),
            to: AddrId(0),
        };
        assert!(edge.encode() < later.encode());
        let big = BigEdgeTxKey {
            day: Day(1),
            tx: key(3),
        };
        assert_eq!(BigEdgeTxKey::decode(&big.encode()), Ok(big));
        assert!(EdgeKey::decode(&[0; 11]).is_err());
        assert_eq!(decode_count(&7_u32.to_be_bytes()), Ok(7));
        assert!(decode_count(&[0; 3]).is_err());
    }

    #[test]
    fn every_input_links_to_every_output_but_itself() {
        // Change back to A: B to A is a link, A to A is not.
        assert_eq!(
            tx_edges(&key(1), &value(&[1, 2], &[3, 1]), MAX_EDGE_PAIRS),
            ids(&[(1, 3), (2, 1), (2, 3)])
        );
        assert_eq!(
            tx_edges(&key(1), &value(&[1], &[1]), MAX_EDGE_PAIRS),
            ids(&[])
        );
        assert_eq!(
            tx_edges(&key(1), &value(&[], &[1, 2]), MAX_EDGE_PAIRS),
            ids(&[])
        );
    }

    #[test]
    fn a_coinbase_makes_no_link_even_when_it_lists_an_input() {
        assert_eq!(
            tx_edges(&key(0), &value(&[], &[1, 2]), MAX_EDGE_PAIRS),
            ids(&[])
        );
        // A repeated coinbase lists the coin it made unspendable.
        assert_eq!(
            tx_edges(&key(0), &value(&[7], &[7, 8]), MAX_EDGE_PAIRS),
            ids(&[])
        );
        assert_eq!(pairs(&key(0), &value(&[7], &[8])).count(), 0);
    }

    #[test]
    fn the_bound_is_counted_without_self_links() {
        // 100 x 100 is exactly the bound.
        let at = value(&side(0..100), &side(100..200));
        assert!(
            matches!(tx_edges(&key(1), &at, MAX_EDGE_PAIRS), TxEdges::Pairs(p) if p.len() == MAX_EDGE_PAIRS)
        );

        // 10,001 links, without and with a self link.
        let without = value(&side(0..10_001), &[20_000]);
        assert_eq!(
            tx_edges(&key(1), &without, MAX_EDGE_PAIRS),
            TxEdges::Big { count: 10_001 }
        );
        let with = value(&side(0..10_002), &[1]);
        assert_eq!(
            tx_edges(&key(1), &with, MAX_EDGE_PAIRS),
            TxEdges::Big { count: 10_001 }
        );
        assert_eq!(
            pairs(&key(1), &with).collect::<Vec<_>>(),
            brute_force(&side(0..10_002), &[1])
        );

        // Self links do not count: 101 x 100 less 100.
        let shared = value(&side(0..101), &side(1..101));
        assert_eq!(
            tx_edges(&key(1), &shared, MAX_EDGE_PAIRS),
            TxEdges::Pairs(brute_force(&side(0..101), &side(1..101)))
        );
    }

    #[test]
    fn a_slice_keeps_its_input_addresses_whole_and_the_first_keeps_the_big_ones() {
        let txs = [
            (key(0), value(&[], &[1])),
            (key(1), value(&[1, 2], &[3])),
            (key(2), value(&[1, 4], &[3, 1])),
            (key(3), value(&[2, 3], &[5, 6])),
            (key(4), value(&side(10..20), &side(20..30))),
        ];
        let day = |start: u32, max_pairs: usize| {
            let mut edges = DayEdges::new(50, AddrId(start), max_pairs);
            for (key, value) in &txs {
                edges = edges.add(key, value).unwrap();
            }
            edges
        };
        let counts = |edges: &DayEdges| -> Vec<(u32, u32, u32)> {
            edges
                .counts
                .iter()
                .map(|(&(from, to), &count)| (from.0, to.0, count))
                .collect()
        };

        let whole = day(0, usize::MAX);
        assert_eq!(
            counts(&whole),
            [
                (1, 3, 2),
                (2, 3, 1),
                (2, 5, 1),
                (2, 6, 1),
                (3, 5, 1),
                (3, 6, 1),
                (4, 1, 1),
                (4, 3, 1)
            ]
        );
        assert_eq!(whole.big, [key(4)]);
        assert_eq!(whole.end(), None);

        // Sliced as small as it goes, the slices together are the day.
        let mut joined = Vec::new();
        let mut start = 0;
        loop {
            let slice = day(start, 1);
            if start > 0 {
                assert_eq!(slice.big, []);
            }
            let rows = counts(&slice);
            assert_eq!(
                rows.iter().map(|row| row.0).collect::<BTreeSet<_>>().len(),
                1,
                "one input address per slice"
            );
            joined.extend(rows);
            match slice.end() {
                Some(end) => start = end.0,
                None => break,
            }
        }
        assert_eq!(joined, counts(&whole));
    }

    #[test]
    fn a_count_that_overflows_consumes_the_slice() {
        let mut full = DayEdges::new(MAX_EDGE_PAIRS, AddrId(0), usize::MAX);
        full.counts.insert((AddrId(1), AddrId(2)), u32::MAX);
        assert_eq!(
            full.add(&key(1), &value(&[1], &[2])),
            Err((AddrId(1), AddrId(2)))
        );
    }

    #[test]
    fn the_links_match_a_brute_force_expansion() {
        // Small sides from a fixed pseudo-random walk, overlaps included.
        let mut state = 7_u32;
        let mut next = |below: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) % below
        };
        for _ in 0..2_000 {
            let inputs: BTreeSet<u32> = (0..next(6)).map(|_| next(10)).collect();
            let outputs: BTreeSet<u32> = (0..next(6)).map(|_| next(10)).collect();
            let (inputs, outputs): (Vec<_>, Vec<_>) =
                (inputs.into_iter().collect(), outputs.into_iter().collect());
            let expected = brute_force(&inputs, &outputs);
            let tx = value(&inputs, &outputs);

            assert_eq!(
                tx_edges(&key(1), &tx, MAX_EDGE_PAIRS),
                TxEdges::Pairs(expected.clone())
            );
            assert_eq!(pairs(&key(1), &tx).collect::<Vec<_>>(), expected);
            let bound = next(30) as usize;
            if expected.len() > bound {
                assert_eq!(
                    tx_edges(&key(1), &tx, bound),
                    TxEdges::Big {
                        count: expected.len()
                    }
                );
            }
        }
    }
}
