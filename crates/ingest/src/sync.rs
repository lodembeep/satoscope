//! Indexes blocks in checkpointed batches, and resumes where it stopped.
//!
//! The index and the UTXO map are separate LMDB environments, so they
//! cannot commit together. The index always commits first. If a crash lands
//! between the two commits, the UTXO map is behind, and the missing blocks
//! are replayed into it alone.
//!
//! Four stages run at once, joined by bounded queues: one thread reads
//! blocks, one hashes them on every core, one looks up their addresses and
//! coins ahead of the writer on every core, and the caller's thread is the
//! only one that writes, strictly in height order.
//!
//! The lookups ahead only bring the pages the writer will need into
//! memory, so that it waits less for the disk: the scripts, the spent
//! coins, and the last `threads` row of each address they find, which
//! holds the balance the writer starts from. Their results are thrown
//! away: the writer looks everything up again, in its own transaction.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin::hashes::Hash;
use bitcoin::{Block, BlockHash};
use codec::primitives::{AddrId, Height};
use codec::records::addr_dict::AddrDictKey;
use codec::records::utxo::UtxoKey;
use heed::Env;
use index::IndexError;
use index::addr_dict::AddrDictDb;
use index::blocks::BlocksDb;
use index::threads::ThreadsDb;
use index::utxo::UtxoDb;
use index::utxo_cache::UtxoCache;
use rayon::prelude::*;

use crate::block_source::BlockSource;
use crate::budget::{self, BudgetReceiver, BudgetSender};
use crate::indexer::{Indexer, IndexerError};
use crate::memory::{DECODED, Memory, PREPARED, Queues, save_price};
use crate::prepare::PreparedBlock;
use crate::rollback::{self, RollbackError};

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
    /// Says what the engine's appends are paused for. Never paused with the
    /// LMDB index.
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

    /// The day rollups of the index could not be brought up to date.
    #[error("could not write the day rollups: {0}")]
    Rollups(#[from] IndexerError),

    /// The day rollups, miner tags and edges of the index were made by
    /// another version of the program. It is left as it is.
    #[error(
        "the day rollups, miner tags and edges of this index are from another version: \
         sync it again from block 0 into new directories"
    )]
    Outdated,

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

    /// The engine could not take a block or save.
    #[error(transparent)]
    Engine(#[from] engine::Error),
}

/// Indexes blocks into the main index env and the UTXO map.
pub struct Syncer<'env, 'utxo> {
    env: &'env Env,
    utxo_env: &'utxo Env,
    utxo: UtxoDb<'utxo>,
    addr_dict: AddrDictDb<'env>,
    threads: ThreadsDb<'env>,
    indexer: Indexer<'env, 'utxo>,
    writing: Arc<Writing>,
    queues: Queues,
    save_bytes: u64,

    /// For tests: the process aborts after the index commit of the first
    /// save that reaches this height, before the UTXO map's commit.
    abort_after_index_commit: Option<u32>,

    /// Height and hash of the last block in the index.
    tip: Option<(u32, BlockHash)>,

    /// Next block to process. At or below the tip, it is only replayed into
    /// the UTXO map.
    next_height: u32,
}

impl<'env, 'utxo> Syncer<'env, 'utxo> {
    /// Opens both environments' databases, finishes a rollback that a
    /// crash interrupted, and finds where to resume. `memory` sizes the
    /// caches.
    ///
    /// # Errors
    ///
    /// Returns an error if a database operation fails, the rollback cannot
    /// be finished, or the UTXO map is ahead of the index.
    pub fn open(env: &'env Env, utxo_env: &'utxo Env, memory: Memory) -> Result<Self, ResumeError> {
        if index::rollups::outdated(env)? {
            return Err(ResumeError::Outdated);
        }
        rollback::finish(env, utxo_env)?;
        let blocks = BlocksDb::open(env)?;
        let utxo = UtxoDb::open(utxo_env)?;
        let addr_dict = AddrDictDb::open(env)?;
        let threads = ThreadsDb::open(env)?;
        let indexer = Indexer::open(env, UtxoCache::new(utxo), memory)?;

        // An index made before the day rollups, or stopped during a sweep,
        // gets them here, a few days at a time.
        let catch_up = usize::try_from(memory.catch_up_txs).unwrap_or(usize::MAX);
        let mut rounds = 0;
        while indexer.sweep(catch_up)? {
            rounds += 1;
            if memory.abort_after_catch_up == Some(rounds) {
                std::process::abort();
            }
        }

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
            queues: memory.queues,
            save_bytes: memory.save_bytes,
            abort_after_index_commit: None,
            env,
            utxo_env,
            utxo,
            addr_dict,
            threads,
            indexer,
            writing: Arc::default(),
            tip,
            next_height: utxo_height.map_or(0, |height| height + 1),
        })
    }

    /// What the writer is doing, while [`Syncer::run`] runs.
    #[must_use]
    pub fn writing(&self) -> Arc<Writing> {
        Arc::clone(&self.writing)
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
            let (block_tx, block_rx) = budget::channel(QUEUE_BLOCKS, self.queues.downloaded);
            let (prepared_tx, prepared_rx) = budget::channel(QUEUE_BLOCKS, self.queues.prepared);
            let (looked_up_tx, looked_up_rx) = budget::channel(LOOKUP_LEAD, self.queues.looked_up);
            let lookups = Lookups {
                env: self.env,
                utxo_env: self.utxo_env,
                addr_dict: self.addr_dict,
                threads: self.threads,
                utxo: self.utxo,
            };

            scope.spawn(move || read_blocks(source, &block_tx));
            scope.spawn(move || prepare_blocks(&block_rx, &prepared_tx));
            scope.spawn(move || lookups.run(&prepared_rx, &looked_up_tx));

            // Returning drops the receiver, which ends the other stages.
            // The receiver is dropped with this closure, before the
            // stages are joined.
            self.write_blocks(&looked_up_rx, batch_txs, stop, on_commit)
        })
    }

    /// The same, aborting the process once the first save that reaches
    /// `height` has committed the index and before it commits the UTXO map. For
    /// tests of a crash between the two commits.
    #[doc(hidden)]
    #[must_use]
    pub fn abort_after_index_commit(self, height: u32) -> Self {
        Self {
            abort_after_index_commit: Some(height),
            ..self
        }
    }

    /// The writing stage of [`Syncer::run`].
    fn write_blocks<E: std::error::Error>(
        mut self,
        blocks: &BudgetReceiver<Result<PreparedBlock, E>>,
        batch_txs: usize,
        stop: &AtomicBool,
        mut on_commit: impl FnMut(Height, &UtxoCache<'utxo>),
    ) -> Result<(), SyncError<E>> {
        // A block that would have taken the last save past its bytes.
        let mut held = None;

        loop {
            let mut wtxn = self.env.write_txn().map_err(IndexError::Lmdb)?;
            let mut utxo_wtxn = self.utxo_env.write_txn().map_err(IndexError::Lmdb)?;

            let mut last = None;
            let mut txs = 0;
            let mut priced = 0;

            while txs < batch_txs && !stop.load(Ordering::Relaxed) {
                // Its bytes are given back once it is indexed.
                let (block, ticket) = if let Some(held) = held.take() {
                    held
                } else {
                    let Ok((block, ticket)) = blocks.recv() else {
                        break;
                    };
                    match block {
                        Ok(block) => (block, ticket),
                        // The caller may cut the connection to stop at once.
                        Err(_) if stop.load(Ordering::Relaxed) => break,
                        Err(error) => return Err(SyncError::Source(error)),
                    }
                };
                let price = save_bytes(&block);
                if txs > 0 && priced + price > self.save_bytes {
                    held = Some((block, ticket));
                    break;
                }
                priced += price;
                let _ticket = ticket;
                let height = Height(self.next_height);
                self.writing.start_block(height.0, block.txs.len());

                if self.tip.is_some_and(|(tip, _)| height.0 <= tip) {
                    self.indexer
                        .replay_block(&block, height, &wtxn, &utxo_wtxn)?;
                } else {
                    self.indexer.index_block_with(
                        &block,
                        height,
                        &mut wtxn,
                        &utxo_wtxn,
                        |done| self.writing.tx_done(done),
                    )?;
                }
                self.writing.tx_done(block.txs.len());

                txs += block.txs.len();
                last = Some(height);
                self.next_height += 1;
            }

            let Some(height) = last else {
                return Ok(());
            };

            self.writing.set_saving(true);
            let mut times = SaveTimes::default();
            let mut part_start = Instant::now();
            let mut lap = |part: &mut Duration| {
                *part = part_start.elapsed();
                part_start = Instant::now();
            };
            self.indexer.flush_threads(&mut wtxn)?;
            lap(&mut times.threads);
            self.indexer.flush_utxo(&mut utxo_wtxn)?;
            self.utxo.set_height(&mut utxo_wtxn, height)?;
            lap(&mut times.coins);

            // The index first: see the module documentation.
            wtxn.commit().map_err(IndexError::Lmdb)?;
            if self
                .abort_after_index_commit
                .is_some_and(|at| height.0 >= at)
            {
                std::process::abort();
            }
            lap(&mut times.index_commit);
            utxo_wtxn.commit().map_err(IndexError::Lmdb)?;
            lap(&mut times.coin_commit);
            // The day rollups, tags and edges commit on their own, after
            // the save, and count in its `threads` part.
            let sweep_start = Instant::now();
            self.indexer.sweep(usize::MAX)?;
            times.threads += sweep_start.elapsed();
            self.writing.saved(&times);

            on_commit(height, self.indexer.utxo());
        }
    }
}

/// Bytes a block takes in a save, at most.
fn save_bytes(block: &PreparedBlock) -> u64 {
    block
        .txs
        .iter()
        .map(|tx| save_price(tx.inputs.len() as u64, tx.outputs.len() as u64))
        .sum()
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

/// What the lookups ahead of the writer read.
struct Lookups<'env, 'utxo> {
    env: &'env Env,
    utxo_env: &'utxo Env,
    addr_dict: AddrDictDb<'env>,
    threads: ThreadsDb<'env>,
    utxo: UtxoDb<'utxo>,
}

impl Lookups<'_, '_> {
    /// Looks up the scripts and the spent coins of each block on every
    /// core, then passes the blocks on in the same order.
    fn run<E: Send>(
        &self,
        blocks: &BudgetReceiver<Result<PreparedBlock, E>>,
        looked_up: &BudgetSender<Result<PreparedBlock, E>>,
    ) {
        while let Ok(first) = blocks.recv() {
            // The batch keeps its bytes counted until it is passed on.
            let (batch, tickets): (Vec<_>, Vec<_>) = std::iter::once(first)
                .chain(blocks.try_iter().take(LOOKUP_BATCH - 1))
                .unzip();

            let txs = batch.iter().flatten().flat_map(|block| &block.txs);
            let scripts: Vec<AddrDictKey> = txs
                .clone()
                .flat_map(|tx| &tx.outputs)
                .map(|output| AddrDictKey {
                    script_hash: output.script_hash,
                })
                .collect();
            let coins: Vec<UtxoKey> = txs
                .flat_map(|tx| &tx.inputs)
                .map(|outpoint| UtxoKey {
                    txid: outpoint.txid.to_byte_array(),
                    vout: outpoint.vout,
                })
                .collect();

            // A failed lookup only means the writer reads from the disk.
            let mut addr_ids: Vec<AddrId> = scripts
                .par_chunks(LOOKUP_KEYS)
                .flat_map_iter(|keys| {
                    let rtxn = self.env.read_txn().ok();
                    keys.iter()
                        .filter_map(|key| {
                            let value = self.addr_dict.get(rtxn.as_ref()?, key).ok()??;
                            Some(value.addr_id)
                        })
                        .collect::<Vec<_>>()
                })
                .collect();
            addr_ids.par_extend(coins.par_chunks(LOOKUP_KEYS).flat_map_iter(|keys| {
                let rtxn = self.utxo_env.read_txn().ok();
                keys.iter()
                    .filter_map(|key| Some(self.utxo.get(rtxn.as_ref()?, key).ok()??.addr_id))
                    .collect::<Vec<_>>()
            }));
            addr_ids.par_sort_unstable();
            addr_ids.dedup();
            addr_ids.par_chunks(LOOKUP_KEYS).for_each(|ids| {
                if let Ok(rtxn) = self.env.read_txn() {
                    for &addr_id in ids {
                        let _ = self.threads.balance(&rtxn, addr_id);
                    }
                }
            });

            for (block, ticket) in batch.into_iter().zip(&tickets) {
                if looked_up.send(block, ticket.bytes()).is_err() {
                    return;
                }
            }
            drop(tickets);
        }
    }
}

fn as_index(height: u32) -> usize {
    usize::try_from(height).expect("a height fits in usize")
}
