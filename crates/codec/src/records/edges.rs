//! The links between addresses that one transaction makes.
//!
//! Each input address links to each output address of a transaction, once
//! per transaction. A self link, an address to itself, is no link. The
//! transaction at `tx_index` 0 is a coinbase and makes none: it spends no
//! coin, and the input that a repeated coinbase lists is the coin it made
//! unspendable.

use std::collections::BTreeSet;

use crate::primitives::AddrId;
use crate::records::links::{LinksKey, LinksValue};

/// The most links one transaction gets rows for. A transaction with more
/// is stored once, and its links are worked out from `links` on request.
pub const MAX_EDGE_PAIRS: usize = 10_000;

/// The links of one transaction, as (input address, output address).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxEdges {
    /// At most [`MAX_EDGE_PAIRS`] links, sorted, each once.
    Pairs(Vec<(AddrId, AddrId)>),

    /// More than [`MAX_EDGE_PAIRS`] links: `count` of them.
    Big {
        /// How many links [`pairs`] gives for it.
        count: usize,
    },
}

/// The links of a transaction, or how many there are if it is big.
#[must_use]
pub fn tx_edges(key: &LinksKey, value: &LinksValue) -> TxEdges {
    if key.tx_index.0 == 0 {
        return TxEdges::Pairs(Vec::new());
    }
    let (inputs, outputs) = sides(value);
    let count = inputs.len() * outputs.len() - inputs.intersection(&outputs).count();

    if count > MAX_EDGE_PAIRS {
        TxEdges::Big { count }
    } else {
        TxEdges::Pairs(expand(&inputs, &outputs))
    }
}

/// Every link of a transaction, whatever its size, sorted, each once. A
/// coinbase has none.
#[must_use]
pub fn pairs(key: &LinksKey, value: &LinksValue) -> Vec<(AddrId, AddrId)> {
    if key.tx_index.0 == 0 {
        return Vec::new();
    }
    let (inputs, outputs) = sides(value);

    expand(&inputs, &outputs)
}

/// The links of the transactions of one day, counted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DayEdges {
    /// Each link of the day's transactions that are not big, with how many
    /// transactions made it, sorted.
    pub counts: std::collections::BTreeMap<(AddrId, AddrId), u32>,

    /// The day's big transactions, in chain order.
    pub big: Vec<LinksKey>,
}

impl DayEdges {
    /// Adds the links of one transaction.
    ///
    /// # Errors
    ///
    /// Returns the link whose count does not fit in a u32.
    pub fn add(&mut self, key: &LinksKey, value: &LinksValue) -> Result<(), (AddrId, AddrId)> {
        match tx_edges(key, value) {
            TxEdges::Pairs(pairs) => {
                for pair in pairs {
                    let count = self.counts.entry(pair).or_default();
                    *count = count.checked_add(1).ok_or(pair)?;
                }
            }
            TxEdges::Big { .. } => self.big.push(*key),
        }

        Ok(())
    }
}

fn sides(value: &LinksValue) -> (BTreeSet<AddrId>, BTreeSet<AddrId>) {
    let ids = |side: &[crate::records::links::LinksEntry]| {
        side.iter()
            .map(|entry| entry.addr_id)
            .collect::<BTreeSet<_>>()
    };

    (ids(&value.inputs), ids(&value.outputs))
}

fn expand(inputs: &BTreeSet<AddrId>, outputs: &BTreeSet<AddrId>) -> Vec<(AddrId, AddrId)> {
    inputs
        .iter()
        .flat_map(|&from| {
            outputs
                .iter()
                .filter(move |&&to| to != from)
                .map(move |&to| (from, to))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives::{Height, TxIndex};
    use crate::records::links::LinksEntry;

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
    fn every_input_links_to_every_output_but_itself() {
        // Change back to A: B to A is a link, A to A is not.
        assert_eq!(
            tx_edges(&key(1), &value(&[1, 2], &[3, 1])),
            ids(&[(1, 3), (2, 1), (2, 3)])
        );
        assert_eq!(tx_edges(&key(1), &value(&[1], &[1])), ids(&[]));
        assert_eq!(tx_edges(&key(1), &value(&[], &[1, 2])), ids(&[]));
    }

    #[test]
    fn a_coinbase_makes_no_link_even_when_it_lists_an_input() {
        assert_eq!(tx_edges(&key(0), &value(&[], &[1, 2])), ids(&[]));
        // A repeated coinbase lists the coin it made unspendable.
        assert_eq!(tx_edges(&key(0), &value(&[7], &[7, 8])), ids(&[]));
        assert_eq!(pairs(&key(0), &value(&[7], &[8])), []);
    }

    #[test]
    fn a_transaction_over_the_bound_is_big_and_still_expands() {
        let side = |range: std::ops::Range<u32>| range.collect::<Vec<_>>();

        // 100 x 100 is exactly the bound.
        let at = value(&side(0..100), &side(100..200));
        assert!(matches!(tx_edges(&key(1), &at), TxEdges::Pairs(p) if p.len() == MAX_EDGE_PAIRS));

        let over = value(&side(0..101), &side(101..201));
        assert_eq!(tx_edges(&key(1), &over), TxEdges::Big { count: 10_100 });
        assert_eq!(
            pairs(&key(1), &over),
            brute_force(&side(0..101), &side(101..201))
        );

        // Self links do not count toward the bound: 101 x 100 less 100.
        let shared = value(&side(0..101), &side(1..101));
        assert_eq!(
            tx_edges(&key(1), &shared),
            TxEdges::Pairs(brute_force(&side(0..101), &side(1..101)))
        );
    }

    #[test]
    fn a_day_counts_each_link_once_per_transaction_and_keeps_the_big_ones_aside() {
        let side = |range: std::ops::Range<u32>| range.collect::<Vec<_>>();
        let mut day = DayEdges::default();

        day.add(&key(0), &value(&[], &[1])).unwrap();
        day.add(&key(1), &value(&[1, 2], &[3])).unwrap();
        day.add(&key(2), &value(&[1], &[3, 1])).unwrap();
        day.add(&key(3), &value(&side(0..101), &side(101..201)))
            .unwrap();

        let counts: Vec<_> = day
            .counts
            .iter()
            .map(|(&(from, to), &count)| (from.0, to.0, count))
            .collect();
        assert_eq!(counts, [(1, 3, 2), (2, 3, 1)]);
        assert_eq!(day.big, [key(3)]);

        let mut full = DayEdges::default();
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

            assert_eq!(
                tx_edges(&key(1), &value(&inputs, &outputs)),
                TxEdges::Pairs(expected.clone())
            );
            assert_eq!(pairs(&key(1), &value(&inputs, &outputs)), expected);
        }
    }
}
