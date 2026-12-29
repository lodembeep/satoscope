//! A walk as flat bytes for the GPU (#35).
//!
//! Every field is a `u32` in the machine's own byte order, so a WGSL struct of
//! the same `u32` fields in the same order has the same layout, 12 bytes for
//! each element of an array, and needs no padding. A field of another type
//! can change that.

use std::collections::{HashMap, HashSet};

use crate::walk::{At, TxAt, WalkResult};
use bytemuck::{Pod, Zeroable};

/// Set in [`HighlightNode::flags`] when some coins of the transaction are
/// missing because of a limit.
pub const CUT: u32 = 1;

/// A transaction of the walk, 12 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct HighlightNode {
    /// Bytes 0 to 3: its number in the buffer, which the edges use.
    pub slot: u32,

    /// Bytes 4 to 7: its distance from the start.
    pub hop: u32,

    /// Bytes 8 to 11: [`CUT`] or 0.
    pub flags: u32,
}

/// A coin of the walk, 12 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct HighlightEdge {
    /// Bytes 0 to 3: the slot of the transaction that made it.
    pub source: u32,

    /// Bytes 4 to 7: the slot of the transaction that spent it.
    pub target: u32,

    /// Bytes 8 to 11: the hop on which the walk took it, from 1.
    pub hop: u32,
}

/// A walk, ready to upload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Highlight {
    /// The transactions, each at its slot.
    pub nodes: Vec<HighlightNode>,

    /// The coins between them.
    pub edges: Vec<HighlightEdge>,

    /// The transaction at each slot. It stays on the CPU.
    pub txs: Vec<TxAt>,
}

impl Highlight {
    /// Gives every transaction of the walk a slot, in the order of the walk.
    #[must_use]
    pub fn new(walk: &WalkResult) -> Self {
        let cuts = walk.truncation.cuts.iter();
        let cut: HashSet<At> = cuts.map(|cut| cut.at).collect();
        // A walk is far from having as many transactions as a u32 counts.
        let slots: HashMap<TxAt, u32> = (0..)
            .zip(&walk.txs)
            .map(|(slot, tx)| (tx.at, slot))
            .collect();

        Self {
            nodes: (0..)
                .zip(&walk.txs)
                .map(|(slot, tx)| HighlightNode {
                    slot,
                    hop: tx.hop,
                    flags: if cut.contains(&At::Tx(tx.at)) { CUT } else { 0 },
                })
                .collect(),
            edges: walk
                .coins
                .iter()
                .map(|coin| HighlightEdge {
                    source: slots[&coin.made],
                    target: slots[&coin.spent],
                    hop: coin.hop,
                })
                .collect(),
            txs: walk.txs.iter().map(|tx| tx.at).collect(),
        }
    }

    /// The bytes of the nodes.
    #[must_use]
    pub fn node_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.nodes)
    }

    /// The bytes of the edges.
    #[must_use]
    pub fn edge_bytes(&self) -> &[u8] {
        bytemuck::cast_slice(&self.edges)
    }
}

#[cfg(test)]
mod tests {
    use std::mem::offset_of;

    use codec::primitives::{AddrId, Height, TxIndex};

    use super::*;
    use crate::walk::{Coin, Cut, Limit, Truncation, TxNode};

    #[test]
    fn the_layout_is_the_documented_one() {
        assert_eq!(
            (size_of::<HighlightNode>(), align_of::<HighlightNode>()),
            (12, 4)
        );
        assert_eq!(offset_of!(HighlightNode, slot), 0);
        assert_eq!(offset_of!(HighlightNode, hop), 4);
        assert_eq!(offset_of!(HighlightNode, flags), 8);

        assert_eq!(
            (size_of::<HighlightEdge>(), align_of::<HighlightEdge>()),
            (12, 4)
        );
        assert_eq!(offset_of!(HighlightEdge, source), 0);
        assert_eq!(offset_of!(HighlightEdge, target), 4);
        assert_eq!(offset_of!(HighlightEdge, hop), 8);
    }

    #[test]
    fn a_walk_is_packed_by_slot() {
        let at = |height| (Height(height), TxIndex(2));
        let walk = WalkResult {
            nodes: Vec::new(),
            txs: vec![TxNode { at: at(9), hop: 0 }, TxNode { at: at(5), hop: 1 }],
            coins: vec![Coin {
                made: at(5),
                spent: at(9),
                addr_id: AddrId(7),
                amount: 100,
                hop: 1,
            }],
            truncation: Truncation {
                cuts: vec![Cut {
                    limit: Limit::Dust,
                    at: At::Tx(at(5)),
                    skipped: 1,
                    more: false,
                }],
                unexplored: 0,
            },
        };

        let packed = Highlight::new(&walk);
        assert_eq!(packed.txs, [at(9), at(5)]);
        let words = |words: &[u32]| -> Vec<u8> {
            words.iter().flat_map(|word| word.to_ne_bytes()).collect()
        };
        assert_eq!(packed.node_bytes(), words(&[0, 0, 0, 1, 1, CUT]));
        assert_eq!(packed.edge_bytes(), words(&[1, 0, 1]));
        assert_eq!(Highlight::default().node_bytes(), [0; 0]);
    }
}
