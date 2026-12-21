//! Turns blocks into index rows: `blocks`, `addr_dict`, `links` and
//! `threads`, plus the UTXO map that resolves inputs to addresses.
//!
//! `OP_RETURN` outputs are not addresses. They get no id and appear in no
//! table.

use std::collections::{HashMap, HashSet};

use bitcoin::hashes::{Hash, sha256};
use bitcoin::{Block, OutPoint, Transaction};
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::addr_dict::{AddrDictKey, AddrDictValue};
use codec::records::blocks::{BlockKey, BlockValue};
use codec::records::links::{LinksKey, LinksValue};
use codec::records::threads::ThreadsKey;
use codec::records::utxo::UtxoKey;
use heed::{Env, RoTxn, RwTxn};
use index::IndexError;
use index::addr_dict::AddrDictDb;
use index::blocks::BlocksDb;
use index::links::LinksDb;
use index::threads::ThreadsDb;
use index::utxo_cache::UtxoCache;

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
    cache: HashMap<[u8; 32], AddrId>,
}

impl<'env> Interner<'env> {
    /// Creates an interner that continues after the ids already stored.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
    pub fn open(env: &'env Env) -> Result<Self, IndexError> {
        let addr_dict = AddrDictDb::open(env)?;
        let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
        let next_addr_id = addr_dict.len(&rtxn)?;

        Ok(Self {
            addr_dict,
            next_addr_id,
            cache: HashMap::new(),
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

    /// Returns the `addr_id` of a script, allocating one if it is new.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails or every id is taken.
    pub fn intern(
        &mut self,
        wtxn: &mut RwTxn<'env>,
        script: &[u8],
    ) -> Result<AddrId, IndexerError> {
        let script_hash = script_hash(script);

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
        if let Some(&addr_id) = self.cache.get(&script_hash) {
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
    interner: Interner<'env>,
    blocks: BlocksDb<'env>,
    links: LinksDb<'env>,
    threads: ThreadsDb<'env>,
    utxo: UtxoCache<'utxo>,
    pending_threads: Vec<ThreadsKey>,
}

impl<'env, 'utxo> Indexer<'env, 'utxo> {
    /// Creates an indexer writing to the main index env and the UTXO map.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
    pub fn open(env: &'env Env, utxo: UtxoCache<'utxo>) -> Result<Self, IndexError> {
        Ok(Self {
            interner: Interner::open(env)?,
            blocks: BlocksDb::open(env)?,
            links: LinksDb::open(env)?,
            threads: ThreadsDb::open(env)?,
            utxo,
            pending_threads: Vec::new(),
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
    /// Panics if a transaction or output position exceeds `u32::MAX`,
    /// which no real block does.
    pub fn index_block(
        &mut self,
        block: &Block,
        height: Height,
        wtxn: &mut RwTxn<'env>,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<(), IndexerError> {
        self.blocks.append(
            wtxn,
            &BlockKey { height },
            &BlockValue {
                hash: block.block_hash().to_byte_array(),
                header_time: block.header.time,
                first_addr_id: self.interner.next_addr_id()?,
            },
        )?;

        // One transaction at a time, so that a later transaction can spend
        // the outputs of an earlier one in the same block.
        for (tx_index, tx) in block.txdata.iter().enumerate() {
            let tx_index = TxIndex(position(tx_index));

            let inputs = if tx_index.0 == 0 {
                Vec::new()
            } else {
                self.spend_inputs(tx, height, utxo_txn)?
            };
            let outputs = self.add_outputs(tx, |interner, script| interner.intern(wtxn, script))?;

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
        }

        Ok(())
    }

    /// Applies a block that is already in the index to the UTXO map alone.
    ///
    /// # Errors
    ///
    /// Returns an error if a database read fails, or if the block does not
    /// match the index or the UTXO map.
    ///
    /// # Panics
    ///
    /// Panics if an output position exceeds `u32::MAX`, which no real block
    /// does.
    pub fn replay_block(
        &mut self,
        block: &Block,
        height: Height,
        txn: &RoTxn<'env>,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<(), IndexerError> {
        for (tx_index, tx) in block.txdata.iter().enumerate() {
            if tx_index != 0 {
                self.spend_inputs(tx, height, utxo_txn)?;
            }

            self.add_outputs(tx, |interner, script| {
                interner
                    .lookup(txn, script_hash(script))?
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
        self.pending_threads.sort_unstable();

        for key in self.pending_threads.drain(..) {
            self.threads.put(wtxn, &key)?;
        }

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
        tx: &Transaction,
        height: Height,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<Vec<AddrId>, IndexerError> {
        let mut addr_ids = Vec::with_capacity(tx.input.len());

        for input in &tx.input {
            let outpoint = input.previous_output;
            let key = UtxoKey {
                txid: outpoint.txid.to_byte_array(),
                vout: outpoint.vout,
            };

            addr_ids.push(
                self.utxo
                    .take(utxo_txn, &key)?
                    .ok_or(IndexerError::MissingCoin {
                        height: height.0,
                        outpoint,
                    })?,
            );
        }

        Ok(unique(addr_ids))
    }

    /// Adds the coins created by `tx` and returns their addresses, each
    /// once, in `vout` order, `OP_RETURN` excluded. `addr_id_of` finds the
    /// address of a script.
    fn add_outputs(
        &mut self,
        tx: &Transaction,
        mut addr_id_of: impl FnMut(&mut Interner<'env>, &[u8]) -> Result<AddrId, IndexerError>,
    ) -> Result<Vec<AddrId>, IndexerError> {
        let txid = tx.compute_txid().to_byte_array();
        let mut addr_ids = Vec::with_capacity(tx.output.len());

        for (vout, output) in tx.output.iter().enumerate() {
            if output.script_pubkey.is_op_return() {
                continue;
            }

            let vout = position(vout);
            let addr_id = addr_id_of(&mut self.interner, output.script_pubkey.as_bytes())?;

            self.utxo.insert(UtxoKey { txid, vout }, addr_id);
            addr_ids.push(addr_id);
        }

        Ok(unique(addr_ids))
    }
}

fn script_hash(script: &[u8]) -> [u8; 32] {
    sha256::Hash::hash(script).to_byte_array()
}

/// Keeps the first appearance of each address.
fn unique(addr_ids: impl IntoIterator<Item = AddrId>) -> Vec<AddrId> {
    let mut seen = HashSet::new();

    addr_ids
        .into_iter()
        .filter(|&addr_id| seen.insert(addr_id))
        .collect()
}

fn position(index: usize) -> u32 {
    u32::try_from(index).expect("position in a block fits in u32")
}
