//! Builds small blocks by hand.

// Not every test file uses every builder.
#![allow(dead_code)]

pub mod node;

use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::pow::CompactTarget;
use bitcoin::transaction::Version as TxVersion;
use bitcoin::{
    Amount, Block, BlockHash, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxMerkleNode,
    TxOut, Witness,
};

const MINER: &[u8] = b"miner";

pub fn script(bytes: &[u8]) -> ScriptBuf {
    ScriptBuf::from_bytes(bytes.to_vec())
}

pub fn op_return() -> ScriptBuf {
    ScriptBuf::new_op_return(b"satoscope")
}

pub fn tx(inputs: &[OutPoint], outputs: Vec<ScriptBuf>) -> Transaction {
    Transaction {
        version: TxVersion::TWO,
        lock_time: LockTime::ZERO,
        input: inputs
            .iter()
            .map(|&previous_output| TxIn {
                previous_output,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            })
            .collect(),
        output: outputs
            .into_iter()
            .map(|script_pubkey| TxOut {
                value: Amount::from_sat(1),
                script_pubkey,
            })
            .collect(),
    }
}

/// A coinbase paying the miner. The height keeps its txid unique.
pub fn coinbase(height: u32) -> Transaction {
    let mut tx = tx(&[OutPoint::null()], vec![op_return(), script(MINER)]);
    tx.input[0].script_sig = script(&height.to_be_bytes());
    tx
}

/// The merkle root is not a real one, but it gives blocks with different
/// transactions different hashes.
pub fn block(txdata: Vec<Transaction>) -> Block {
    let txids: Vec<u8> = txdata
        .iter()
        .flat_map(|tx| tx.compute_txid().to_byte_array())
        .collect();

    Block {
        header: Header {
            version: Version::ONE,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::hash(&txids),
            time: 0,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        },
        txdata,
    }
}

pub fn outpoint(tx: &Transaction, vout: u32) -> OutPoint {
    OutPoint::new(tx.compute_txid(), vout)
}
