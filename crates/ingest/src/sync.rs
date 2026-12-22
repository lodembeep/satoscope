//! Indexes blocks in checkpointed batches, and resumes where it stopped.
//!
//! The index and the UTXO map are separate LMDB environments, so they
//! cannot commit together. The index always commits first. If a crash lands
//! between the two commits, the UTXO map is behind, and the missing blocks
//! are replayed into it alone.
//!
//! Three stages run at once, joined by bounded queues: one thread reads
//! blocks, one hashes them on every core, and the caller's thread is the
//! only one that writes, strictly in height order.

use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use bitcoin::hashes::Hash;
use bitcoin::{Block, BlockHash};
use codec::primitives::Height;
use crossbeam_channel::{Receiver, Sender, bounded};
use heed::Env;
use index::IndexError;
use index::blocks::BlocksDb;
use index::utxo::UtxoDb;
use index::utxo_cache::UtxoCache;
use rayon::prelude::*;

use crate::block_source::BlockSource;
use crate::indexer::{Indexer, IndexerError};
use crate::prepare::PreparedBlock;
use crate::rollback::{self, RollbackError};

/// Most blocks waiting in each queue. Full blocks take several MB each.
const QUEUE_BLOCKS: usize = 64;

/// Error produced while opening or checking the databases.
#[derive(Debug, thiserror::Error)]
pub enum ResumeError {
    /// A database operation failed.
    #[error("database error: {0}")]
    Db(#[from] IndexError),

    /// The UTXO map is ahead of the index, which no crash can cause.
    #[error("the UTXO map is ahead of the index: they do not belong together")]
    UtxoAhead,

    /// A rollback that a crash interrupted could not be finished.
    #[error("could not finish a rollback: {0}")]
    Rollback(#[from] RollbackError),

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

    /// A database operation failed.
    #[error("database error: {0}")]
    Db(#[from] IndexError),
}

/// Indexes blocks into the main index env and the UTXO map.
pub struct Syncer<'env, 'utxo> {
    env: &'env Env,
    utxo_env: &'utxo Env,
    utxo: UtxoDb<'utxo>,
    indexer: Indexer<'env, 'utxo>,

    /// Height and hash of the last block in the index.
    tip: Option<(u32, BlockHash)>,

    /// Next block to process. At or below the tip, it is only replayed into
    /// the UTXO map.
    next_height: u32,
}

impl<'env, 'utxo> Syncer<'env, 'utxo> {
    /// Opens both environments' databases, finishes a rollback that a
    /// crash interrupted, and finds where to resume.
    ///
    /// # Errors
    ///
    /// Returns an error if a database operation fails, the rollback cannot
    /// be finished, or the UTXO map is ahead of the index.
    pub fn open(env: &'env Env, utxo_env: &'utxo Env) -> Result<Self, ResumeError> {
        rollback::finish(env, utxo_env)?;
        let blocks = BlocksDb::open(env)?;
        let utxo = UtxoDb::open(utxo_env)?;
        let indexer = Indexer::open(env, UtxoCache::new(utxo))?;

        let tip = {
            let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
            blocks
                .last(&rtxn)?
                .map(|(key, value)| (key.height.0, BlockHash::from_byte_array(value.hash)))
        };
        let utxo_height = {
            let rtxn = utxo_env.read_txn().map_err(IndexError::Lmdb)?;
            utxo.height(&rtxn)?.map(|height| height.0)
        };

        if utxo_height > tip.map(|(height, _)| height) {
            return Err(ResumeError::UtxoAhead);
        }

        Ok(Self {
            env,
            utxo_env,
            utxo,
            indexer,
            tip,
            next_height: utxo_height.map_or(0, |height| height + 1),
        })
    }

    /// Returns the part of `chain` that [`Syncer::run`] still needs.
    ///
    /// `chain` holds every block hash from genesis up, in order.
    ///
    /// # Errors
    ///
    /// Returns [`ResumeError::TipNotOnChain`] if the last indexed block is
    /// not in `chain`.
    pub fn missing<'c>(&self, chain: &'c [BlockHash]) -> Result<&'c [BlockHash], ResumeError> {
        if let Some((height, hash)) = self.tip
            && chain.get(as_index(height)) != Some(&hash)
        {
            return Err(ResumeError::TipNotOnChain { height });
        }

        Ok(chain.get(as_index(self.next_height)..).unwrap_or_default())
    }

    /// Indexes every block of `source`, committing each time at least
    /// `batch_txs` transactions are pending. `on_commit` runs after each
    /// commit.
    ///
    /// `source` must start at the first block [`Syncer::missing`] returned.
    /// Once `stop` is set, the blocks read so far are committed and this
    /// returns. A `source` waiting for a block delays that: to stop at once,
    /// make it fail after setting `stop`, and its error is ignored.
    ///
    /// # Errors
    ///
    /// Returns an error if a block cannot be read or indexed, or a database
    /// operation fails. The batch in progress is then lost: open a new
    /// `Syncer` to resume from the last commit.
    pub fn run<S>(
        self,
        source: &mut S,
        batch_txs: usize,
        stop: &AtomicBool,
        on_commit: impl FnMut(Height, &UtxoCache<'utxo>),
    ) -> Result<(), SyncError<S::Error>>
    where
        S: BlockSource + Send,
        S::Error: Send,
    {
        thread::scope(|scope| {
            let (block_tx, block_rx) = bounded(QUEUE_BLOCKS);
            let (prepared_tx, prepared_rx) = bounded(QUEUE_BLOCKS);

            scope.spawn(move || read_blocks(source, &block_tx));
            scope.spawn(move || prepare_blocks(&block_rx, &prepared_tx));

            // Returning drops the receiver, which ends the other two stages.
            self.write_blocks(prepared_rx, batch_txs, stop, on_commit)
        })
    }

    /// The writing stage of [`Syncer::run`].
    fn write_blocks<E: std::error::Error>(
        mut self,
        blocks: Receiver<Result<PreparedBlock, E>>,
        batch_txs: usize,
        stop: &AtomicBool,
        mut on_commit: impl FnMut(Height, &UtxoCache<'utxo>),
    ) -> Result<(), SyncError<E>> {
        let mut blocks = blocks.into_iter();

        loop {
            let mut wtxn = self.env.write_txn().map_err(IndexError::Lmdb)?;
            let mut utxo_wtxn = self.utxo_env.write_txn().map_err(IndexError::Lmdb)?;

            let mut last = None;
            let mut txs = 0;

            while txs < batch_txs && !stop.load(Ordering::Relaxed) {
                let Some(block) = blocks.next() else {
                    break;
                };
                let block = match block {
                    Ok(block) => block,
                    // The caller may cut the connection to stop at once.
                    Err(_) if stop.load(Ordering::Relaxed) => break,
                    Err(error) => return Err(SyncError::Source(error)),
                };
                let height = Height(self.next_height);

                if self.tip.is_some_and(|(tip, _)| height.0 <= tip) {
                    self.indexer
                        .replay_block(&block, height, &wtxn, &utxo_wtxn)?;
                } else {
                    self.indexer
                        .index_block(&block, height, &mut wtxn, &utxo_wtxn)?;
                }

                txs += block.txs.len();
                last = Some(height);
                self.next_height += 1;
            }

            let Some(height) = last else {
                return Ok(());
            };

            self.indexer.flush(&mut wtxn, &mut utxo_wtxn)?;
            self.utxo.set_height(&mut utxo_wtxn, height)?;

            // The index first: see the module documentation.
            wtxn.commit().map_err(IndexError::Lmdb)?;
            utxo_wtxn.commit().map_err(IndexError::Lmdb)?;

            on_commit(height, self.indexer.utxo());
        }
    }
}

/// Reads blocks until the source ends or fails, or nobody wants more.
fn read_blocks<S: BlockSource>(source: &mut S, blocks: &Sender<Result<Block, S::Error>>) {
    while let Some(block) = source.next_block().transpose() {
        let failed = block.is_err();

        if blocks.send(block).is_err() || failed {
            return;
        }
    }
}

/// Prepares blocks on every core and passes them on in the same order.
fn prepare_blocks<E: Send>(
    blocks: &Receiver<Result<Block, E>>,
    prepared: &Sender<Result<PreparedBlock, E>>,
) {
    while let Ok(first) = blocks.recv() {
        // Take what is already waiting, without holding back the first one.
        let batch: Vec<_> = std::iter::once(first)
            .chain(blocks.try_iter().take(QUEUE_BLOCKS - 1))
            .collect();

        let batch: Vec<_> = batch
            .into_par_iter()
            .map(|block| block.map(|block| PreparedBlock::new(&block)))
            .collect();

        for block in batch {
            if prepared.send(block).is_err() {
                return;
            }
        }
    }
}

fn as_index(height: u32) -> usize {
    usize::try_from(height).expect("a height fits in usize")
}
