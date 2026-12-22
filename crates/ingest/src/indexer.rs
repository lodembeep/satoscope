//! Turns blocks into index rows: `blocks`, `addr_dict`, `links` and
//! `threads`, plus the UTXO map that resolves inputs to addresses, and an
//! undo record for each of the last blocks.
//!
//! `OP_RETURN` outputs are not addresses. They are already gone from a
//! [`PreparedBlock`], so they get no id and appear in no table.

use std::collections::HashSet;

use bitcoin::OutPoint;
use bitcoin::hashes::Hash;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::addr_dict::{AddrDictKey, AddrDictValue};
use codec::records::blocks::{BlockKey, BlockValue};
use codec::records::links::{LinksKey, LinksValue};
use codec::records::threads::ThreadsKey;
use codec::records::undo::UndoValue;
use codec::records::utxo::UtxoKey;
use heed::{Env, RoTxn, RwTxn};
use index::IndexError;
use index::addr_dict::AddrDictDb;
use index::blocks::BlocksDb;
use index::links::LinksDb;
use index::threads::ThreadsDb;
use index::undo::{UNDO_BLOCKS, UndoDb};
use index::utxo_cache::UtxoCache;

use rayon::prelude::*;

use crate::memory::Memory;
use crate::prepare::{PreparedBlock, PreparedTx};
use crate::script_cache::ScriptCache;

/// Keys read ahead in each read transaction. Kept short, since pages that
/// a reader still sees cannot be reused, which makes the file grow.
const READ_KEYS: usize = 256;

/// Error produced while indexing a block.
#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    /// A database read or write failed.
    #[error("database error: {0}")]
    Db(#[from] IndexError),

    /// Every `addr_id` is taken.
    #[error("no addr_id left to allocate")]
    AddrIdsExhausted,

    /// A replayed output has an address the index does not know.
    #[error("block {height} was indexed, but one of its addresses has no addr_id")]
    MissingAddr {
        /// Height of the block holding the output.
        height: u32,
    },

    /// An input spends a coin that is not in the UTXO map.
    #[error("block {height} spends unknown coin {outpoint}")]
    MissingCoin {
        /// Height of the block holding the input.
        height: u32,
        /// The coin it tried to spend.
        outpoint: OutPoint,
    },
}

/// Gives every script its `addr_id`, stored in `addr_dict`.
///
/// Scripts seen during this run are cached in memory, which saves an LMDB
/// lookup when they come back.
pub struct Interner<'env> {
    addr_dict: AddrDictDb<'env>,
    next_addr_id: u64,
    cache: ScriptCache,
}

impl<'env> Interner<'env> {
    /// Creates an interner that continues after the ids already stored,
    /// with its cache sized by `memory`.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
    pub fn open(env: &'env Env, memory: Memory) -> Result<Self, IndexError> {
        let addr_dict = AddrDictDb::open(env)?;
        let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
        let next_addr_id = addr_dict.len(&rtxn)?;

        Ok(Self {
            addr_dict,
            next_addr_id,
            cache: ScriptCache::new(memory.generation),
        })
    }

    /// The next id to allocate.
    ///
    /// # Errors
    ///
    /// Returns [`IndexerError::AddrIdsExhausted`] if every id is taken.
    pub fn next_addr_id(&self) -> Result<AddrId, IndexerError> {
        u32::try_from(self.next_addr_id)
            .map(AddrId)
            .map_err(|_| IndexerError::AddrIdsExhausted)
    }

    /// Returns the `addr_id` of a script hash, allocating one if it is new.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails or every id is taken.
    pub fn intern(
        &mut self,
        wtxn: &mut RwTxn<'env>,
        script_hash: [u8; 32],
    ) -> Result<AddrId, IndexerError> {
        if let Some(addr_id) = self.lookup(wtxn, script_hash)? {
            return Ok(addr_id);
        }

        let addr_id = self.next_addr_id()?;
        self.addr_dict.put(
            wtxn,
            &AddrDictKey { script_hash },
            &AddrDictValue { addr_id },
        )?;
        self.next_addr_id += 1;
        self.cache.insert(script_hash, addr_id);

        Ok(addr_id)
    }

    /// Returns the `addr_id` of a script hash, or `None` if it has none.
    fn lookup(
        &mut self,
        txn: &RoTxn<'env>,
        script_hash: [u8; 32],
    ) -> Result<Option<AddrId>, IndexError> {
        if let Some(addr_id) = self.cache.get(&script_hash) {
            return Ok(Some(addr_id));
        }

        let value = self.addr_dict.get(txn, &AddrDictKey { script_hash })?;

        if let Some(value) = value {
            self.cache.insert(script_hash, value.addr_id);
        }

        Ok(value.map(|value| value.addr_id))
    }
}

/// Indexes blocks in chain order, genesis first.
///
/// `blocks`, `links` and `addr_dict` rows are written as blocks come in.
/// `threads` rows and UTXO changes are held in memory until
/// [`Indexer::flush`], which must be called before committing.
///
/// After an error, drop the indexer and both transactions: its memory no
/// longer matches what is on disk.
pub struct Indexer<'env, 'utxo> {
    env: &'env Env,
    interner: Interner<'env>,
    blocks: BlocksDb<'env>,
    links: LinksDb<'env>,
    threads: ThreadsDb<'env>,
    undo_db: UndoDb<'env>,
    utxo: UtxoCache<'utxo>,
    pending_threads: Vec<ThreadsKey>,

    /// The undo record of the block being indexed, and its first `addr_id`.
    /// `None` while a block is replayed.
    undo: Option<(UndoValue, u32)>,
}

impl<'env, 'utxo> Indexer<'env, 'utxo> {
    /// Creates an indexer writing to the main index env and the UTXO map,
    /// with its caches sized by `memory`.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
    pub fn open(
        env: &'env Env,
        utxo: UtxoCache<'utxo>,
        memory: Memory,
    ) -> Result<Self, IndexError> {
        Ok(Self {
            env,
            interner: Interner::open(env, memory)?,
            blocks: BlocksDb::open(env)?,
            links: LinksDb::open(env)?,
            threads: ThreadsDb::open(env)?,
            undo_db: UndoDb::open(env)?,
            utxo,
            pending_threads: Vec::new(),
            undo: None,
        })
    }

    /// Indexes `block` at `height`, which must be above every height
    /// already indexed.
    ///
    /// `wtxn` belongs to the main index env, `utxo_txn` to the UTXO map's
    /// own env.
    ///
    /// # Errors
    ///
    /// Returns an error if a database operation fails, every `addr_id` is
    /// taken, or an input spends a coin that is not in the UTXO map.
    ///
    /// # Panics
    ///
    /// Panics if a transaction position exceeds `u32::MAX`, which no real
    /// block does.
    pub fn index_block(
        &mut self,
        block: &PreparedBlock,
        height: Height,
        wtxn: &mut RwTxn<'env>,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<(), IndexerError> {
        self.index_block_with(block, height, wtxn, utxo_txn, |_| {})
    }

    /// [`Indexer::index_block`], calling `on_tx` with the number of
    /// transactions indexed after each one.
    pub(crate) fn index_block_with(
        &mut self,
        block: &PreparedBlock,
        height: Height,
        wtxn: &mut RwTxn<'env>,
        utxo_txn: &RoTxn<'utxo>,
        mut on_tx: impl FnMut(usize),
    ) -> Result<(), IndexerError> {
        let first_addr_id = self.interner.next_addr_id()?;
        self.blocks.append(
            wtxn,
            &BlockKey { height },
            &BlockValue {
                hash: block.hash.to_byte_array(),
                header_time: block.header_time,
                first_addr_id,
            },
        )?;

        let undo = UndoValue {
            bits: block.bits,
            ..UndoValue::default()
        };
        self.undo = Some((undo, first_addr_id.0));

        // One transaction at a time, so that a later transaction can spend
        // the outputs of an earlier one in the same block.
        for (tx_index, tx) in block.txs.iter().enumerate() {
            let tx_index = TxIndex(u32::try_from(tx_index).expect("tx index fits in u32"));

            let inputs = self.spend_inputs(tx, height, utxo_txn)?;
            let outputs = self.add_outputs(tx, |interner, script_hash| {
                interner.intern(wtxn, script_hash)
            })?;

            // One row per address, even when it is on both sides.
            self.pending_threads.extend(
                unique(inputs.iter().chain(&outputs).copied())
                    .into_iter()
                    .map(|addr_id| ThreadsKey {
                        addr_id,
                        height,
                        tx_index,
                    }),
            );

            self.links.append(
                wtxn,
                &LinksKey { height, tx_index },
                &LinksValue { inputs, outputs },
            )?;
            on_tx(tx_index.0 as usize + 1);
        }

        let (undo, _) = self.undo.take().expect("set above");
        self.undo_db.put(wtxn, height, &undo)?;
        if let Some(old) = height.0.checked_sub(UNDO_BLOCKS) {
            self.undo_db.remove(wtxn, Height(old))?;
        }

        Ok(())
    }

    /// Applies a block that is already in the index to the UTXO map alone.
    ///
    /// # Errors
    ///
    /// Returns an error if a database read fails, or if the block does not
    /// match the index or the UTXO map.
    pub fn replay_block(
        &mut self,
        block: &PreparedBlock,
        height: Height,
        txn: &RoTxn<'env>,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<(), IndexerError> {
        for tx in &block.txs {
            self.spend_inputs(tx, height, utxo_txn)?;
            self.add_outputs(tx, |interner, script_hash| {
                interner
                    .lookup(txn, script_hash)?
                    .ok_or(IndexerError::MissingAddr { height: height.0 })
            })?;
        }

        Ok(())
    }

    /// Writes the pending `threads` rows, in key order, and the pending
    /// UTXO changes.
    ///
    /// # Errors
    ///
    /// Returns an error if a database write fails.
    pub fn flush(
        &mut self,
        wtxn: &mut RwTxn<'env>,
        utxo_wtxn: &mut RwTxn<'utxo>,
    ) -> Result<(), IndexerError> {
        self.flush_threads(wtxn)?;
        self.flush_utxo(utxo_wtxn)
    }

    /// The `threads` half of [`Indexer::flush`].
    ///
    /// The rows go to random places, so the pages they need are first
    /// read on every core, in short read transactions. Nothing has written
    /// to `threads` since the last commit, so those are the pages the
    /// writes then change.
    pub(crate) fn flush_threads(&mut self, wtxn: &mut RwTxn<'env>) -> Result<(), IndexerError> {
        self.pending_threads.sort_unstable();

        // A failed read only means the write reads from the disk.
        let (env, threads) = (self.env, self.threads);
        self.pending_threads.par_chunks(READ_KEYS).for_each(|keys| {
            if let Ok(rtxn) = env.read_txn() {
                for key in keys {
                    let _ = threads.touch(&rtxn, key);
                }
            }
        });

        for key in self.pending_threads.drain(..) {
            self.threads.put(wtxn, &key)?;
        }

        Ok(())
    }

    /// The UTXO half of [`Indexer::flush`].
    pub(crate) fn flush_utxo(&mut self, utxo_wtxn: &mut RwTxn<'utxo>) -> Result<(), IndexerError> {
        self.utxo.flush(utxo_wtxn)?;

        Ok(())
    }

    /// The UTXO cache, for its hit and miss counts.
    #[must_use]
    pub fn utxo(&self) -> &UtxoCache<'utxo> {
        &self.utxo
    }

    /// Spends the coins consumed by `tx` and returns their addresses, each
    /// once, in `vin` order.
    fn spend_inputs(
        &mut self,
        tx: &PreparedTx,
        height: Height,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<Vec<AddrId>, IndexerError> {
        let mut addr_ids = Vec::with_capacity(tx.inputs.len());

        for &outpoint in &tx.inputs {
            let key = UtxoKey {
                txid: outpoint.txid.to_byte_array(),
                vout: outpoint.vout,
            };

            let addr_id = self
                .utxo
                .take(utxo_txn, &key)?
                .ok_or(IndexerError::MissingCoin {
                    height: height.0,
                    outpoint,
                })?;
            if let Some((undo, _)) = &mut self.undo {
                undo.spent.push((key, addr_id));
            }
            addr_ids.push(addr_id);
        }

        Ok(unique(addr_ids))
    }

    /// Adds the coins created by `tx` and returns their addresses, each
    /// once, in `vout` order. `addr_id_of` finds the address of a script
    /// hash.
    fn add_outputs(
        &mut self,
        tx: &PreparedTx,
        mut addr_id_of: impl FnMut(&mut Interner<'env>, [u8; 32]) -> Result<AddrId, IndexerError>,
    ) -> Result<Vec<AddrId>, IndexerError> {
        let mut addr_ids = Vec::with_capacity(tx.outputs.len());

        for output in &tx.outputs {
            let addr_id = addr_id_of(&mut self.interner, output.script_hash)?;
            let key = UtxoKey {
                txid: tx.txid,
                vout: output.vout,
            };

            self.utxo.insert(key, addr_id);
            addr_ids.push(addr_id);

            if let Some((undo, first_addr_id)) = &mut self.undo {
                undo.created.push(key);
                // Ids are handed out one after the other, so the next new
                // one is the only one that can be new.
                if u64::from(addr_id.0)
                    == u64::from(*first_addr_id) + undo.new_addresses.len() as u64
                {
                    undo.new_addresses.push(output.script_hash);
                }
            }
        }

        Ok(unique(addr_ids))
    }
}

/// Keeps the first appearance of each address.
fn unique(addr_ids: impl IntoIterator<Item = AddrId>) -> Vec<AddrId> {
    let mut seen = HashSet::new();

    addr_ids
        .into_iter()
        .filter(|&addr_id| seen.insert(addr_id))
        .collect()
}
