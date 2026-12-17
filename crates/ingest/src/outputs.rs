//! Output path: interning scripts, and writing `addr_out`, the UTXO map,
//! and the outputs half of `tx_edges`.
//!
//! Inputs are not touched here. Each `tx_edges` row is written with an
//! empty `inputs` list; the input path (a later issue) fills it in.

use std::collections::HashMap;

use bitcoin::Block;
use bitcoin::hashes::Hash;
use bitcoin::hashes::sha256;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::addr_dict::{AddrDictKey, AddrDictValue};
use codec::records::addr_out::{AddrOutKey, AddrOutValue};
use codec::records::addr_rev::{AddrRevKey, AddrRevValue};
use codec::records::tx_edges::{TxEdgesKey, TxEdgesValue};
use codec::records::utxo::{UtxoKey, UtxoValue};
use heed::RwTxn;
use index::IndexError;
use index::addr_dict::AddrDictDb;
use index::addr_out::AddrOutDb;
use index::addr_rev::AddrRevDb;
use index::tx_edges::TxEdgesDb;
use index::utxo::UtxoDb;

/// Error produced while indexing a block's outputs.
#[derive(Debug, thiserror::Error)]
pub enum OutputsError {
    /// A database read or write failed.
    #[error("database error: {0}")]
    Db(#[from] IndexError),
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

/// Indexes every output of `block`, at `height`, into `addr_out`, the
/// UTXO map, and the outputs half of `tx_edges`.
///
/// `wtxn` covers `addr_out` and `tx_edges` (the main index env);
/// `utxo_wtxn` covers the UTXO map's own, separate env.
///
/// # Errors
///
/// Returns an error if any database write fails.
///
/// # Panics
///
/// Panics if `block` has more than `u32::MAX` transactions or any one of
/// them has more than `u32::MAX` outputs, which no real block does.
#[allow(clippy::too_many_arguments)]
pub fn index_block_outputs<'env, 'utxo_env>(
    block: &Block,
    height: Height,
    interner: &mut Interner<'env>,
    addr_out: &AddrOutDb<'env>,
    tx_edges: &TxEdgesDb<'env>,
    utxo: &UtxoDb<'utxo_env>,
    wtxn: &mut RwTxn<'env>,
    utxo_wtxn: &mut RwTxn<'utxo_env>,
) -> Result<(), OutputsError> {
    for (tx_index, tx) in block.txdata.iter().enumerate() {
        let tx_index = TxIndex(u32::try_from(tx_index).expect("tx index fits in u32"));
        let coinbase = tx_index.0 == 0;
        let txid = tx.compute_txid();

        let mut outputs = Vec::with_capacity(tx.output.len());

        for (vout, output) in tx.output.iter().enumerate() {
            let vout = u32::try_from(vout).expect("vout fits in u32");
            let addr_id = interner.intern(wtxn, output.script_pubkey.as_bytes())?;

            addr_out.put(
                wtxn,
                &AddrOutKey {
                    addr_id,
                    height,
                    tx_index,
                    vout,
                },
                &AddrOutValue {
                    coinbase,
                    spent_at: None,
                },
            )?;

            utxo.put(
                utxo_wtxn,
                &UtxoKey {
                    txid: txid.to_byte_array(),
                    vout,
                },
                &UtxoValue {
                    addr_id,
                    height,
                    tx_index,
                },
            )?;

            outputs.push(addr_id);
        }

        tx_edges.put(
            wtxn,
            &TxEdgesKey { height, tx_index },
            &TxEdgesValue {
                inputs: Vec::new(),
                outputs,
            },
        )?;
    }

    Ok(())
}
