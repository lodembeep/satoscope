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
    tx_paying(
        inputs,
        outputs.into_iter().map(|script| (script, 1)).collect(),
    )
}

/// A transaction whose outputs pay the given satoshis.
pub fn tx_paying(inputs: &[OutPoint], outputs: Vec<(ScriptBuf, u64)>) -> Transaction {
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
            .map(|(script_pubkey, sats)| TxOut {
                value: Amount::from_sat(sats),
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

/// The sum of the unspent coins, and the sum of the last balance of every
/// address. They must always be equal.
pub fn coins_and_balances(main: &heed::Env, utxo: &heed::Env) -> (u64, u64) {
    let rtxn = utxo.read_txn().unwrap();
    let coins = index::utxo::UtxoDb::open(utxo)
        .unwrap()
        .coins(&rtxn)
        .unwrap()
        .map(|coin| coin.unwrap().1.amount)
        .sum();

    let rtxn = main.read_txn().unwrap();
    let mut last = std::collections::BTreeMap::new();
    for row in index::threads::ThreadsDb::open(main)
        .unwrap()
        .entries(&rtxn)
        .unwrap()
    {
        let (key, value) = row.unwrap();
        last.insert(key.addr_id, value.balance);
    }

    (coins, last.values().sum())
}

/// Panics unless the unspent coins add up to all the balances.
pub fn assert_coins_equal_balances(main: &heed::Env, utxo: &heed::Env) {
    let (coins, balances) = coins_and_balances(main, utxo);
    assert_eq!(coins, balances, "unspent coins against balances");
}
