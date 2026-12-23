//! Where [`crate::follow`] keeps the chain: what it asks of the index
//! between two downloads, and what writes the blocks of one.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use bitcoin::BlockHash;
use bitcoin::hashes::Hash;
use codec::primitives::Height;
use heed::Env;
use index::IndexError;
use index::blocks::BlocksDb;

use crate::block_source::BlockSource;
use crate::follow::FollowError;
use crate::memory::Memory;
use crate::rollback::{self, Fork};
use crate::sync::{ResumeError, SyncError, Syncer, Writing};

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
    /// transactions, until the last one or until `stop` is set. `on_ahead`
    /// is told when [`Writer::ahead_bytes`] changes on the way.
    fn run<S>(
        self,
        source: &mut S,
        batch_txs: usize,
        stop: &AtomicBool,
        on_ahead: impl FnMut(u64),
        on_save: impl FnMut(Saved),
    ) -> Result<(), SyncError<S::Error>>
    where
        S: BlockSource + Send,
        S::Error: Send;
}

/// The LMDB index and the sync's UTXO map.
pub(crate) struct Lmdb {
    pub env: Env,
    pub utxo_env: Env,
    pub memory: Memory,
}

impl Store for Lmdb {
    type Writer<'a> = LmdbWriter<'a>;

    /// A rollback that a crash interrupted is finished first, or its blocks
    /// would be taken for the known chain.
    fn indexed_chain(&mut self, genesis: BlockHash) -> Result<Vec<BlockHash>, FollowError> {
        // Refused before anything is written, a pending rollback included.
        if index::rollups::outdated(&self.env).map_err(ResumeError::Db)? {
            return Err(ResumeError::Outdated.into());
        }
        rollback::finish(&self.env, &self.utxo_env)?;
        let blocks = BlocksDb::open(&self.env).map_err(rollback::RollbackError::Db)?;
        let rtxn = self.env.read_txn().map_err(lmdb)?;
        let mut hashes = blocks
            .entries(&rtxn)
            .map_err(rollback::RollbackError::Db)?
            .map(|entry| entry.map(|(_, row)| BlockHash::from_byte_array(row.hash)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(rollback::RollbackError::Db)?;
        if hashes.is_empty() {
            hashes.push(genesis);
        }
        Ok(hashes)
    }

    fn fork(&mut self, chain: &[BlockHash]) -> Result<Option<Fork>, FollowError> {
        // Blocks may have left it during this run or before it.
        rollback::finish(&self.env, &self.utxo_env)?;
        Ok(rollback::fork(&self.env, chain)?)
    }

    fn roll_back(&mut self, to: Height) -> Result<(), FollowError> {
        Ok(rollback::roll_back(&self.env, &self.utxo_env, to)?)
    }

    fn writer(&mut self, _headers: usize) -> Result<Self::Writer<'_>, FollowError> {
        Ok(LmdbWriter {
            syncer: Syncer::open(&self.env, &self.utxo_env, self.memory)?,
            ahead_bytes: self.memory.queues.ahead,
        })
    }
}

fn lmdb(error: heed::Error) -> rollback::RollbackError {
    rollback::RollbackError::Db(IndexError::Lmdb(error))
}

/// A [`Syncer`] as a [`Writer`].
pub(crate) struct LmdbWriter<'a> {
    syncer: Syncer<'a, 'a>,
    ahead_bytes: u64,
}

impl Writer for LmdbWriter<'_> {
    fn missing<'c>(&self, chain: &'c [BlockHash]) -> Result<&'c [BlockHash], ResumeError> {
        self.syncer.missing(chain)
    }

    fn ahead_bytes(&self) -> u64 {
        self.ahead_bytes
    }

    fn writing(&self) -> Arc<Writing> {
        self.syncer.writing()
    }

    fn run<S>(
        self,
        source: &mut S,
        batch_txs: usize,
        stop: &AtomicBool,
        _on_ahead: impl FnMut(u64),
        mut on_save: impl FnMut(Saved),
    ) -> Result<(), SyncError<S::Error>>
    where
        S: BlockSource + Send,
        S::Error: Send,
    {
        self.syncer.run(source, batch_txs, stop, |height, utxo| {
            on_save(Saved {
                height,
                hits: utxo.hits(),
                misses: utxo.misses(),
            });
        })
    }
}
