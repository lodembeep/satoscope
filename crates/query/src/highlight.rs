//! A walk as flat bytes for the GPU (#35).
//!
//! Every field is a `u32` in the machine's own byte order, so a WGSL struct of
//! the same `u32` fields in the same order has the same layout, 12 bytes for
//! each element of an array, and needs no padding. A field of another type
//! can change that.

use std::collections::{HashMap, HashSet};

use bytemuck::{Pod, Zeroable};
use codec::primitives::AddrId;

use crate::walk::WalkResult;

/// Set in [`HighlightNode::flags`] when some neighbours of the address are
/// missing because of a limit.
pub const CUT: u32 = 1;

/// An address of the walk, 12 bytes.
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

/// A link of the walk, 12 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct HighlightEdge {
    /// Bytes 0 to 3: the slot of the address that spent.
    pub source: u32,

    /// Bytes 4 to 7: the slot of the address that was paid.
    pub target: u32,

    /// Bytes 8 to 11: the hop on which the walk took it, from 1.
    pub hop: u32,
}

/// A walk, ready to upload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Highlight {
    /// The addresses, each at its slot.
    pub nodes: Vec<HighlightNode>,

    /// The links between them.
    pub edges: Vec<HighlightEdge>,

    /// The address at each slot. It stays on the CPU.
    pub addresses: Vec<AddrId>,
}

impl Highlight {
    /// Gives every address of the walk a slot, in the order of the walk.
    #[must_use]
    pub fn new(walk: &WalkResult) -> Self {
        let cut: HashSet<AddrId> = walk.truncation.cuts.iter().map(|cut| cut.addr_id).collect();
        // An id is a u32, so there are never more slots than that.
        let slots: HashMap<AddrId, u32> = (0..)
            .zip(&walk.nodes)
            .map(|(slot, node)| (node.addr_id, slot))
            .collect();

        Self {
            nodes: (0..)
                .zip(&walk.nodes)
                .map(|(slot, node)| HighlightNode {
                    slot,
                    hop: node.hop,
                    flags: if cut.contains(&node.addr_id) { CUT } else { 0 },
                })
                .collect(),
            edges: walk
                .edges
                .iter()
                .map(|edge| HighlightEdge {
                    source: slots[&edge.from],
                    target: slots[&edge.to],
                    hop: edge.hop,
                })
                .collect(),
            addresses: walk.nodes.iter().map(|node| node.addr_id).collect(),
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

    use codec::primitives::{Height, TxIndex};

    use super::*;
    use crate::walk::{Cut, Edge, Limit, Node, Truncation};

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
        let node = |id, hop| Node {
            addr_id: AddrId(id),
            hop,
        };
        let walk = WalkResult {
            nodes: vec![node(900, 0), node(7, 1)],
            edges: vec![Edge {
                from: AddrId(7),
                to: AddrId(900),
                hop: 1,
                height: Height(5),
                tx_index: TxIndex(2),
            }],
            truncation: Truncation {
                cuts: vec![Cut {
                    limit: Limit::Dust,
                    addr_id: AddrId(7),
                    skipped: 1,
                    more: false,
                }],
                unexplored: 0,
            },
        };

        let packed = Highlight::new(&walk);
        assert_eq!(packed.addresses, [AddrId(900), AddrId(7)]);
        let words = |words: &[u32]| -> Vec<u8> {
            words.iter().flat_map(|word| word.to_ne_bytes()).collect()
        };
        assert_eq!(packed.node_bytes(), words(&[0, 0, 0, 1, 1, CUT]));
        assert_eq!(packed.edge_bytes(), words(&[1, 0, 1]));
        assert_eq!(Highlight::default().node_bytes(), [0; 0]);
    }
}
