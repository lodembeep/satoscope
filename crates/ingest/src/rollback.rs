//! What a reorg is weighed with, and why one is refused.

use bitcoin::pow::{CompactTarget, Target, Work};
use codec::records::undo::UNDO_BLOCKS;

/// Error produced while rolling back.
#[derive(Debug, thiserror::Error)]
pub enum RollbackError {
    /// A block to roll back has no undo record: the reorg is deeper than
    /// the last [`UNDO_BLOCKS`] blocks.
    #[error("block {height} cannot be rolled back: only the last {UNDO_BLOCKS} blocks can")]
    TooDeep {
        /// Height of the block.
        height: u32,
    },
}

/// Where the index leaves a chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fork {
    /// Height of the last indexed block that is on the chain.
    pub height: u32,

    /// Number of indexed blocks above it, which the chain does not have.
    pub blocks: u32,

    /// Their work, or at least the work of the ones that still have an undo
    /// record, counted down from the last one.
    pub work: Work,

    /// The highest of them without an undo record, if any. Rolling back to
    /// the fork is then impossible, and `work` falls short.
    pub too_deep: Option<u32>,
}

/// Work of a block whose header has these `bits`.
#[must_use]
pub fn work_of(bits: u32) -> Work {
    Target::from_compact(CompactTarget::from_consensus(bits)).to_work()
}
