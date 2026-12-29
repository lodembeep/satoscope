//! Indexes a chain into an engine folder, without a sync.

// Not every test file uses every helper.
#![allow(dead_code)]

use std::path::Path;

use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::pow::CompactTarget;
use bitcoin::transaction::Version as TxVersion;
use bitcoin::{
    Amount, Block, BlockHash, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxMerkleNode,
    TxOut, Witness,
};
use codec::coinjoin::DEFAULT_COINJOIN_MIN;
use engine::{Engine, Reader};
use testkit::chain::{Expected, Step, generate};

/// Appends the blocks of `expected` that the engine does not have, and saves.
pub fn append(engine: &mut Engine, expected: &Expected) {
    let have = engine.tip().unwrap().map_or(0, |tip| tip.0 as usize + 1);
    for (height, block) in expected.blocks.iter().enumerate().skip(have) {
        let first = block.first_addr_id as usize;
        let end = expected
            .blocks
            .get(height + 1)
            .map_or(expected.addresses.len(), |next| next.first_addr_id as usize);
        let coins = &expected.block_coins[height];
        engine
            .append(engine::Block {
                hash: block.hash,
                header_time: block.header_time,
                bits: 0,
                links: &block.links,
                new_addresses: &expected.addresses[first..end],
                created: &coins.created,
                spent: &coins.spent,
                sources: &coins.sources,
            })
            .unwrap();
    }
    engine.save().unwrap();
}

/// Indexes a chain, with its days and groups.
pub fn index(dir: &Path, expected: &Expected) {
    let mut engine = Engine::open(dir, 1 << 30).unwrap();
    append(&mut engine, expected);
    engine.finish_days().unwrap();
    engine.save().unwrap();
    let _ = engine.prepare_grouping(DEFAULT_COINJOIN_MIN).unwrap();
    engine.start_grouping(0).unwrap();
    engine.finish_grouping().unwrap();
    engine.save().unwrap();
}

pub fn reader(dir: &Path) -> Reader {
    Reader::open(dir, 1 << 30).unwrap()
}

/// The chain that the steps of a seed end on.
pub fn random_chain(seed: u64) -> Vec<Block> {
    let mut chain = Vec::new();
    for step in generate(seed).0 {
        match step {
            Step::Block(block) => chain.push(block),
            Step::Reorg(depth) => chain.truncate(chain.len() - depth),
            Step::Refused(_) => {}
        }
    }
    chain
}

pub fn script(name: &str) -> ScriptBuf {
    ScriptBuf::from_bytes(name.as_bytes().to_vec())
}

pub fn outpoint(tx: &Transaction, vout: u32) -> OutPoint {
    OutPoint::new(tx.compute_txid(), vout)
}

pub fn tx(inputs: &[OutPoint], outputs: Vec<(ScriptBuf, u64)>) -> Transaction {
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

/// The height keeps the txid unique.
pub fn coinbase(height: u32, outputs: Vec<(ScriptBuf, u64)>) -> Transaction {
    let mut tx = tx(&[OutPoint::null()], outputs);
    tx.input[0].script_sig = ScriptBuf::from_bytes(height.to_be_bytes().to_vec());
    tx
}

/// Blocks ten minutes apart, each linked to the one before.
pub fn chain(blocks: Vec<Vec<Transaction>>) -> Vec<Block> {
    let mut prev_blockhash = BlockHash::all_zeros();
    (0..)
        .zip(blocks)
        .map(|(height, txdata)| {
            let txids: Vec<u8> = txdata
                .iter()
                .flat_map(|tx| tx.compute_txid().to_byte_array())
                .collect();
            let block = Block {
                header: Header {
                    version: Version::ONE,
                    prev_blockhash,
                    merkle_root: TxMerkleNode::hash(&txids),
                    time: 1_231_006_505 + height * 600,
                    bits: CompactTarget::from_consensus(0x207f_ffff),
                    nonce: 0,
                },
                txdata,
            };
            prev_blockhash = block.block_hash();
            block
        })
        .collect()
}

/// A chain where one transaction spends a coin of each of `members`
/// addresses, which makes them one group.
pub fn large_group(members: u32) -> Vec<Block> {
    let paid = (0..members).map(|n| (script(&format!("m{n}")), 1_000));
    let first = coinbase(0, paid.collect());
    let txid = first.compute_txid();
    let coins: Vec<_> = (0..members).map(|vout| OutPoint::new(txid, vout)).collect();
    let joined = tx(&coins, vec![(script("all"), 1_000_000)]);
    let mut blocks = vec![vec![first], vec![coinbase(1, Vec::new()), joined]];
    blocks.extend((2..150).map(|height| vec![coinbase(height, vec![(script("miner"), 50)])]));

    chain(blocks)
}
