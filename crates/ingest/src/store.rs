//! Where [`crate::follow`] keeps the chain: what it asks of the index
//! between two downloads, and what writes the blocks of one.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use bitcoin::BlockHash;
use codec::primitives::Height;

use crate::block_source::BlockSource;
use crate::follow::FollowError;
use crate::rollback::Fork;
use crate::sync::{ResumeError, SyncError, Writing};

/// A block was saved.
pub(crate) struct Saved {
    /// Height of the last block it holds.
    pub height: Height,
    /// Spent coins found in memory during this catch-up.
    pub hits: u64,
    /// Spent coins read from disk during this catch-up.
    pub misses: u64,
}

/// An index of the chain.
pub(crate) trait Store: Send + 'static {
    /// What writes the blocks of one catch-up.
    type Writer<'a>: Writer;

    /// The indexed block hashes, from genesis up, so that headers are asked
    /// for from the last indexed block on. Just `genesis` if nothing is
    /// indexed. Asked once, before anything else.
    fn indexed_chain(&mut self, genesis: BlockHash) -> Result<Vec<BlockHash>, FollowError>;

    /// Where the index leaves `chain`, or `None` if its last block is on it.
    fn fork(&mut self, chain: &[BlockHash]) -> Result<Option<Fork>, FollowError>;

    /// Takes the blocks above `to` out of the index.
    fn roll_back(&mut self, to: Height) -> Result<(), FollowError>;

    /// Gets ready to write the blocks of a catch-up, on a chain of
    /// `headers` block headers.
    fn writer(&mut self, headers: usize) -> Result<Self::Writer<'_>, FollowError>;
}

/// Writes the blocks of one catch-up.
pub(crate) trait Writer {
    /// The part of `chain`, every block hash from genesis up, that is not
    /// indexed.
    fn missing<'c>(&self, chain: &'c [BlockHash]) -> Result<&'c [BlockHash], ResumeError>;

    /// The memory the download may hold ahead of the writer.
    fn ahead_bytes(&self) -> u64;

    /// What it is doing, to read from another thread.
    fn writing(&self) -> Arc<Writing>;

    /// Indexes every block of `source`, saving every `batch_txs`
    /// transactions, and once `save_every` has passed since the last save if
    /// one is given, until the last one or until `stop` is set. `on_ahead`
    /// is told when [`Writer::ahead_bytes`] changes on the way.
    fn run<S>(
        self,
        source: &mut S,
        batch_txs: usize,
        save_every: Option<Duration>,
        stop: &AtomicBool,
        on_ahead: impl FnMut(u64),
        on_save: impl FnMut(Saved),
    ) -> Result<(), SyncError<S::Error>>
    where
        S: BlockSource + Send,
        S::Error: Send;
}
