//! What the stages ahead of the writer share: the queues' bounds, reading and
//! preparing blocks, what the writer says it is doing, and why a run ends.
//!
//! Four stages run at once, joined by bounded queues: one thread reads
//! blocks, one hashes them on every core, one looks up their addresses and
//! coins ahead of the writer, and the caller's thread is the only one that
//! writes, strictly in height order (`engine_store.rs`).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use bitcoin::Block;
use rayon::prelude::*;

use crate::block_source::BlockSource;
use crate::budget::{BudgetReceiver, BudgetSender};
use crate::indexer::IndexerError;
use crate::memory::{DECODED, PREPARED};
use crate::prepare::PreparedBlock;

/// Most blocks waiting in each queue. Full blocks take several MB each.
pub(crate) const QUEUE_BLOCKS: usize = 64;

/// Most blocks whose lookups are done before the writer takes them.
pub(crate) const LOOKUP_LEAD: usize = 24;

/// Most blocks looked up together.
pub(crate) const LOOKUP_BATCH: usize = 8;

/// Keys looked up in each read transaction. Kept short, since pages that a
/// reader still sees cannot be reused, which makes the files grow.
pub(crate) const LOOKUP_KEYS: usize = 256;

pub use engine::Reason as PauseReason;

/// What the writer is doing, updated as it goes, for others to read at
/// any time.
#[derive(Debug, Default)]
pub struct Writing {
    height: AtomicU32,
    txs: AtomicU32,
    done: AtomicU32,
    saving: AtomicBool,
    /// [`SaveTimes`], in milliseconds.
    last_save_ms: [AtomicU64; 4],
    /// Says what the engine's appends are paused for.
    pause: engine::Pause,
}

/// What the writer was doing at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WritingNow {
    /// Height of the block being indexed, or of the last one if saving.
    pub height: u32,
    /// Its number of transactions.
    pub txs: u32,
    /// How many of them are indexed.
    pub done: u32,
    /// Whether a batch is being saved.
    pub saving: bool,
    /// How long the parts of the last save took.
    pub last_save: SaveTimes,
    /// What the engine's writer is waiting for, if it is.
    pub paused: Option<PauseReason>,
}

/// How long each part of a save took.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SaveTimes {
    /// Writing the `threads` rows.
    pub threads: Duration,
    /// Writing the coin changes.
    pub coins: Duration,
    /// Committing the index.
    pub index_commit: Duration,
    /// Committing the UTXO map.
    pub coin_commit: Duration,
}

impl SaveTimes {
    /// The whole save.
    #[must_use]
    pub fn total(&self) -> Duration {
        self.threads + self.coins + self.index_commit + self.coin_commit
    }
}

impl Writing {
    /// For a writer that tells its pauses through `pause`.
    pub(crate) fn pausing(pause: engine::Pause) -> Self {
        Self {
            pause,
            ..Self::default()
        }
    }

    /// What the writer is doing now.
    #[must_use]
    pub fn now(&self) -> WritingNow {
        WritingNow {
            height: self.height.load(Ordering::Relaxed),
            txs: self.txs.load(Ordering::Relaxed),
            done: self.done.load(Ordering::Relaxed),
            saving: self.saving.load(Ordering::Relaxed),
            last_save: {
                let ms = |part: usize| {
                    Duration::from_millis(self.last_save_ms[part].load(Ordering::Relaxed))
                };
                SaveTimes {
                    threads: ms(0),
                    coins: ms(1),
                    index_commit: ms(2),
                    coin_commit: ms(3),
                }
            },
            paused: self.pause.now().map(|(reason, _)| reason),
        }
    }

    pub(crate) fn tx_done(&self, done: usize) {
        self.done
            .store(u32::try_from(done).unwrap_or(u32::MAX), Ordering::Relaxed);
    }

    pub(crate) fn start_block(&self, height: u32, txs: usize) {
        self.height.store(height, Ordering::Relaxed);
        self.txs
            .store(u32::try_from(txs).unwrap_or(u32::MAX), Ordering::Relaxed);
        self.done.store(0, Ordering::Relaxed);
    }

    pub(crate) fn set_saving(&self, saving: bool) {
        self.saving.store(saving, Ordering::Relaxed);
    }

    pub(crate) fn saved(&self, times: &SaveTimes) {
        let parts = [
            times.threads,
            times.coins,
            times.index_commit,
            times.coin_commit,
        ];
        for (slot, part) in self.last_save_ms.iter().zip(parts) {
            let ms = u64::try_from(part.as_millis()).unwrap_or(u64::MAX);
            slot.store(ms, Ordering::Relaxed);
        }
        self.saving.store(false, Ordering::Relaxed);
    }
}

/// Why the folder cannot be resumed.
#[derive(Debug, thiserror::Error)]
pub enum ResumeError {
    /// The last indexed block is not on the given chain.
    #[error("indexed block {height} is not on the peer's chain")]
    TipNotOnChain {
        /// Height of the last indexed block.
        height: u32,
    },
}

/// Error produced while syncing. `E` is the block source's error.
#[derive(Debug, thiserror::Error)]
pub enum SyncError<E: std::error::Error> {
    /// The next block could not be read.
    #[error("block source error: {0}")]
    Source(E),

    /// A block could not be indexed.
    #[error(transparent)]
    Indexer(#[from] IndexerError),

    /// The engine could not take a block or save.
    #[error(transparent)]
    Engine(#[from] engine::Error),
}

/// Bytes a decoded block takes in memory, at most.
fn decoded_bytes(block: &Block) -> u64 {
    block.total_size() as u64 * DECODED
}

/// Reads blocks until the source ends or fails, or nobody wants more.
pub(crate) fn read_blocks<S: BlockSource>(
    source: &mut S,
    blocks: &BudgetSender<Result<Block, S::Error>>,
) {
    while let Some(block) = source.next_block().transpose() {
        let failed = block.is_err();
        let bytes = block.as_ref().map_or(0, decoded_bytes);

        if blocks.send(block, bytes).is_err() || failed {
            return;
        }
    }
}

/// Prepares blocks on every core and passes them on in the same order.
/// The batch keeps the bytes of its blocks counted in their queue until
/// it is passed on.
pub(crate) fn prepare_blocks<E: Send>(
    blocks: &BudgetReceiver<Result<Block, E>>,
    prepared: &BudgetSender<Result<PreparedBlock, E>>,
) {
    while let Ok(first) = blocks.recv() {
        // Take what is already waiting, without holding back the first one.
        let (batch, tickets): (Vec<_>, Vec<_>) = std::iter::once(first)
            .chain(blocks.try_iter().take(QUEUE_BLOCKS - 1))
            .unzip();

        let batch: Vec<_> = batch
            .into_par_iter()
            .map(|block| {
                let block = block.map(|block| (PreparedBlock::new(&block), block.total_size()));
                let bytes = block
                    .as_ref()
                    .map_or(0, |&(_, size)| size as u64 * PREPARED);
                (block.map(|(block, _)| block), bytes)
            })
            .collect();

        for (block, bytes) in batch {
            if prepared.send(block, bytes).is_err() {
                return;
            }
        }
        drop(tickets);
    }
}
