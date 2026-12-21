//! Turns blocks into index rows: interned scripts, `addr_out`, `tx_edges`
//! and the UTXO map.
//!
//! `OP_RETURN` outputs are not addresses. They get no id and appear in no
//! table.

use std::collections::{BTreeMap, HashMap};

use bitcoin::hashes::{Hash, sha256};
use bitcoin::{Block, OutPoint, Transaction};
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::addr_dict::{AddrDictKey, AddrDictValue};
use codec::records::addr_out::{AddrOutKey, AddrOutValue, SpentAt};
use codec::records::addr_rev::{AddrRevKey, AddrRevValue};
use codec::records::tx_edges::{EdgeInput, TxEdgesKey, TxEdgesValue};
use codec::records::utxo::{UtxoKey, UtxoValue};
use heed::{RoTxn, RwTxn};
use index::IndexError;
use index::addr_dict::AddrDictDb;
use index::addr_out::AddrOutDb;
use index::addr_rev::AddrRevDb;
use index::tx_edges::TxEdgesDb;
use index::utxo_cache::UtxoCache;

/// Error produced while indexing a block.
#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    /// A database read or write failed.
    #[error("database error: {0}")]
    Db(#[from] IndexError),

    /// An input spends a coin that is not in the UTXO map.
    #[error("block {height} spends unknown coin {outpoint}")]
    MissingCoin {
        /// Height of the block holding the input.
        height: u32,
        /// The coin it tried to spend.
        outpoint: OutPoint,
    },
}

/// Interns scripts into `addr_dict`/`addr_rev`.
///
/// Recently seen scripts are cached in memory, so a script repeated
/// within a run (e.g. the same address receiving several outputs) costs
/// one LMDB round trip instead of one per occurrence.
pub struct Interner<'env> {
    addr_dict: AddrDictDb<'env>,
    addr_rev: AddrRevDb<'env>,
    next_addr_id: u64,
    cache: HashMap<[u8; 32], AddrId>,
}

impl<'env> Interner<'env> {
    /// Creates an interner, resuming the `addr_id` counter from whatever is
    /// already stored in `addr_rev`.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails.
    pub fn open(
        env: &'env heed::Env,
        addr_dict: AddrDictDb<'env>,
        addr_rev: AddrRevDb<'env>,
    ) -> Result<Self, IndexError> {
        let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
        let next_addr_id = addr_rev.max_addr_id(&rtxn)?.map_or(0, |id| id.0 + 1);

        Ok(Self {
            addr_dict,
            addr_rev,
            next_addr_id,
            cache: HashMap::new(),
        })
    }

    /// Interns a script, returning its `addr_id`: the existing one if the
    /// script has been seen before, or a newly assigned one otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read or write fails.
    pub fn intern(&mut self, wtxn: &mut RwTxn<'env>, script: &[u8]) -> Result<AddrId, IndexError> {
        let hash = sha256::Hash::hash(script).to_byte_array();

        if let Some(&addr_id) = self.cache.get(&hash) {
            return Ok(addr_id);
        }

        if let Some(value) = self
            .addr_dict
            .get(&*wtxn, &AddrDictKey { script_hash: hash })?
        {
            self.cache.insert(hash, value.addr_id);
            return Ok(value.addr_id);
        }

        let addr_id = AddrId(self.next_addr_id);
        self.next_addr_id += 1;

        self.addr_dict.put(
            wtxn,
            &AddrDictKey { script_hash: hash },
            &AddrDictValue { addr_id },
        )?;
        self.addr_rev.put(
            wtxn,
            &AddrRevKey { addr_id },
            &AddrRevValue {
                script_pub_key: script.to_vec(),
            },
        )?;
        self.cache.insert(hash, addr_id);

        Ok(addr_id)
    }
}

/// Indexes blocks in chain order.
///
/// `tx_edges` rows and interned scripts are written as blocks come in.
/// `addr_out` rows and UTXO changes are held in memory until
/// [`Indexer::flush`], which must be called before committing.
///
/// After an error, drop the indexer and both transactions: its memory no
/// longer matches what is on disk.
pub struct Indexer<'env, 'utxo> {
    interner: Interner<'env>,
    addr_out: AddrOutDb<'env>,
    tx_edges: TxEdgesDb<'env>,
    utxo: UtxoCache<'utxo>,
    addr_out_rows: BTreeMap<AddrOutKey, AddrOutValue>,
}

impl<'env, 'utxo> Indexer<'env, 'utxo> {
    /// Creates an indexer writing to the given databases.
    #[must_use]
    pub fn new(
        interner: Interner<'env>,
        addr_out: AddrOutDb<'env>,
        tx_edges: TxEdgesDb<'env>,
        utxo: UtxoCache<'utxo>,
    ) -> Self {
        Self {
            interner,
            addr_out,
            tx_edges,
            utxo,
            addr_out_rows: BTreeMap::new(),
        }
    }

    /// Indexes every transaction of `block`, at `height`.
    ///
    /// `wtxn` belongs to the main index env, `utxo_txn` to the UTXO map's
    /// own env.
    ///
    /// # Errors
    ///
    /// Returns an error if a database operation fails, or if an input
    /// spends a coin that is not in the UTXO map.
    ///
    /// # Panics
    ///
    /// Panics if a transaction, input or output position exceeds
    /// `u32::MAX`, which no real block does.
    pub fn index_block(
        &mut self,
        block: &Block,
        height: Height,
        wtxn: &mut RwTxn<'env>,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<(), IndexerError> {
        // One transaction at a time, so that a later transaction can spend
        // the outputs of an earlier one in the same block.
        for (tx_index, tx) in block.txdata.iter().enumerate() {
            let tx_index = TxIndex(position(tx_index));

            let inputs = if tx_index.0 == 0 {
                Vec::new()
            } else {
                self.spend_inputs(tx, height, tx_index, utxo_txn)?
            };
            let outputs = self.add_outputs(tx, height, tx_index, wtxn)?;

            self.tx_edges.put(
                wtxn,
                &TxEdgesKey { height, tx_index },
                &TxEdgesValue { inputs, outputs },
            )?;
        }

        Ok(())
    }

    /// Writes the pending `addr_out` rows, in key order, and the pending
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
        for (key, value) in std::mem::take(&mut self.addr_out_rows) {
            self.addr_out.put(wtxn, &key, &value)?;
        }

        self.utxo.flush(utxo_wtxn)?;

        Ok(())
    }

    /// The UTXO cache, for its hit and miss counts.
    #[must_use]
    pub fn utxo(&self) -> &UtxoCache<'utxo> {
        &self.utxo
    }

    /// Marks the coins spent by `tx` and returns them in `vin` order.
    fn spend_inputs(
        &mut self,
        tx: &Transaction,
        height: Height,
        tx_index: TxIndex,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<Vec<EdgeInput>, IndexerError> {
        let mut inputs = Vec::with_capacity(tx.input.len());

        for (vin, input) in tx.input.iter().enumerate() {
            let outpoint = input.previous_output;
            let key = UtxoKey {
                txid: outpoint.txid.to_byte_array(),
                vout: outpoint.vout,
            };
            let coin = self
                .utxo
                .take(utxo_txn, &key)?
                .ok_or(IndexerError::MissingCoin {
                    height: height.0,
                    outpoint,
                })?;

            self.addr_out_rows.insert(
                AddrOutKey {
                    addr_id: coin.addr_id,
                    height: coin.height,
                    tx_index: coin.tx_index,
                    vout: outpoint.vout,
                },
                AddrOutValue {
                    // The coinbase is always the first transaction, so the
                    // old row does not have to be read back.
                    coinbase: coin.tx_index.0 == 0,
                    spent_at: Some(SpentAt {
                        height,
                        tx_index,
                        vin: position(vin),
                    }),
                },
            );

            inputs.push(EdgeInput {
                addr_id: coin.addr_id,
                prev_height: coin.height,
                prev_tx_index: coin.tx_index,
                prev_vout: outpoint.vout,
            });
        }

        Ok(inputs)
    }

    /// Records the coins created by `tx` and returns their addresses in
    /// `vout` order, `OP_RETURN` excluded.
    fn add_outputs(
        &mut self,
        tx: &Transaction,
        height: Height,
        tx_index: TxIndex,
        wtxn: &mut RwTxn<'env>,
    ) -> Result<Vec<AddrId>, IndexerError> {
        let txid = tx.compute_txid().to_byte_array();
        let mut outputs = Vec::with_capacity(tx.output.len());

        for (vout, output) in tx.output.iter().enumerate() {
            if output.script_pubkey.is_op_return() {
                continue;
            }

            let vout = position(vout);
            let addr_id = self
                .interner
                .intern(wtxn, output.script_pubkey.as_bytes())?;

            self.addr_out_rows.insert(
                AddrOutKey {
                    addr_id,
                    height,
                    tx_index,
                    vout,
                },
                AddrOutValue {
                    coinbase: tx_index.0 == 0,
                    spent_at: None,
                },
            );
            self.utxo.insert(
                UtxoKey { txid, vout },
                UtxoValue {
                    addr_id,
                    height,
                    tx_index,
                },
            );

            outputs.push(addr_id);
        }

        Ok(outputs)
    }
}

fn position(index: usize) -> u32 {
    u32::try_from(index).expect("position in a block fits in u32")
}
