//! The part of indexing that only needs the CPU: hashing transactions and
//! scripts. It touches no database, so it can run on every core.

use bitcoin::hashes::{Hash, sha256};
use bitcoin::{Block, BlockHash, OutPoint, Transaction};

/// A block reduced to what the index needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedBlock {
    /// Block hash.
    pub hash: BlockHash,

    /// Unix timestamp from the block header.
    pub header_time: u32,

    /// The `bits` field of the block header, its proof of work target.
    pub bits: u32,

    /// Transactions, in block order.
    pub txs: Vec<PreparedTx>,
}

/// A transaction reduced to what the index needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedTx {
    /// Raw transaction id.
    pub txid: [u8; 32],

    /// Coins it spends, in `vin` order. Empty for a coinbase transaction.
    pub inputs: Vec<OutPoint>,

    /// Coins it creates, in `vout` order, `OP_RETURN` excluded.
    pub outputs: Vec<PreparedOutput>,
}

/// An output that belongs to an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreparedOutput {
    /// Output position within the transaction.
    pub vout: u32,

    /// SHA256 digest of the scriptPubKey.
    pub script_hash: [u8; 32],

    /// Value of the output, in satoshis.
    pub amount: u64,
}

impl PreparedBlock {
    /// Hashes everything the index needs from `block`.
    ///
    /// # Panics
    ///
    /// Panics if an output position exceeds `u32::MAX`, which no real block
    /// does.
    #[must_use]
    pub fn new(block: &Block) -> Self {
        Self {
            hash: block.block_hash(),
            header_time: block.header.time,
            bits: block.header.bits.to_consensus(),
            txs: block
                .txdata
                .iter()
                .enumerate()
                .map(|(tx_index, tx)| prepare_tx(tx, tx_index == 0))
                .collect(),
        }
    }
}

fn prepare_tx(tx: &Transaction, coinbase: bool) -> PreparedTx {
    let inputs = if coinbase {
        Vec::new()
    } else {
        tx.input.iter().map(|input| input.previous_output).collect()
    };

    let outputs = (0..)
        .zip(&tx.output)
        .filter(|(_, output)| !output.script_pubkey.is_op_return())
        .map(|(vout, output)| PreparedOutput {
            vout,
            script_hash: sha256::Hash::hash(output.script_pubkey.as_bytes()).to_byte_array(),
            amount: output.value.to_sat(),
        })
        .collect();

    PreparedTx {
        txid: tx.compute_txid().to_byte_array(),
        inputs,
        outputs,
    }
}
