//! Builds small blocks by hand.

// Not every test file uses every builder.
#![allow(dead_code)]

pub mod engine;
pub mod node;

use std::net::{TcpListener, TcpStream};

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

/// Two ends of one connection.
pub fn pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let ours = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (theirs, _) = listener.accept().unwrap();

    (ours, theirs)
}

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

pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % n
    }
}

/// `len` blocks whose transactions spend one to three random coins each
/// and pay a few of 60 addresses, so groups form, grow and merge.
pub fn random_chain(len: u32, seed: u64) -> Vec<Block> {
    let mut random = Random(seed);
    let mut coins: Vec<OutPoint> = Vec::new();
    let mut blocks = Vec::new();

    for height in 0..len {
        let base = coinbase(height);
        let mut txs = vec![base.clone()];
        let mut made = vec![outpoint(&base, 1)];
        for _ in 0..random.below(4) {
            if coins.is_empty() {
                break;
            }
            let spent: Vec<OutPoint> = (0..=random.below(3).min(coins.len() - 1))
                .map(|_| coins.swap_remove(random.below(coins.len())))
                .collect();
            let outputs: Vec<ScriptBuf> = (0..=random.below(3))
                .map(|_| script(&[b'a', u8::try_from(random.below(60)).unwrap()]))
                .collect();
            let count = u32::try_from(outputs.len()).unwrap();
            let payment = tx(&spent, outputs);
            made.extend((0..count).map(|vout| outpoint(&payment, vout)));
            txs.push(payment);
        }
        coins.extend(made);

        let mut block = block(txs);
        block.header.time = 1_231_006_505 + height * 600;
        blocks.push(block);
    }

    blocks
}
