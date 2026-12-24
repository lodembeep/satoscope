//! Builds small blocks by hand.

// Not every test file uses every builder.
#![allow(dead_code)]

pub mod engine;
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

/// Every day rollup row, as (day, `addr_id`, as input, as output).
pub fn rollup_rows(main: &heed::Env) -> Vec<(u32, u32, u32, u32)> {
    let rollups = index::rollups::RollupsDb::open(main).unwrap();
    let rtxn = main.read_txn().unwrap();
    rollups
        .entries(&rtxn)
        .unwrap()
        .map(|row| {
            let (key, value) = row.unwrap();
            (key.day.0, key.addr_id.0, value.as_input, value.as_output)
        })
        .collect()
}

/// Panics unless the day rollups are a count of `links`, one day at a
/// time, up to their mark, which ends a day.
pub fn assert_rollups_match_links(main: &heed::Env) {
    check_rollups(main, false);
}

/// The edges of every written day, as [`index::edges::EdgesDb::bucket`]
/// reads them, against every input address to every output address of
/// each transaction in `links`, once per transaction, never to itself.
fn check_edges(
    edges: &index::edges::EdgesDb<'_>,
    links: &index::links::LinksDb<'_>,
    rtxn: &heed::RoTxn<'_>,
    days: &[u32],
    counted: Option<usize>,
) {
    use codec::records::rollups::{Day, Level};
    use std::collections::{BTreeMap, BTreeSet};

    let mut expected: BTreeMap<(u32, u32, u32), u32> = BTreeMap::new();
    for row in links.entries(rtxn).unwrap() {
        let (key, value) = row.unwrap();
        let height = key.height.0 as usize;
        if key.tx_index.0 == 0 || counted.is_none_or(|counted| height > counted) {
            continue;
        }
        let side = |entries: &[codec::records::links::LinksEntry]| {
            entries
                .iter()
                .map(|entry| entry.addr_id.0)
                .collect::<BTreeSet<_>>()
        };
        for &from in &side(&value.inputs) {
            for &to in &side(&value.outputs) {
                if from != to {
                    *expected.entry((days[height], from, to)).or_default() += 1;
                }
            }
        }
    }

    let mut read = BTreeMap::new();
    let written: BTreeSet<u32> = counted.map_or(BTreeSet::new(), |counted| {
        days[..=counted].iter().copied().collect()
    });
    for &day in &written {
        let bucket = edges.bucket(rtxn, Level::Day, Day(day)).unwrap();
        assert!(bucket.complete, "day {day} is written");
        for ((from, to), count) in bucket.rows {
            read.insert((day, from.0, to.0), count);
        }
    }
    assert_eq!(read, expected, "edges against links");
}

/// [`assert_rollups_match_links`], and every day that is over and more than
/// 100 blocks below the tip is counted. This holds after every save.
pub fn assert_rollups_are_complete(main: &heed::Env) {
    check_rollups(main, true);
}

fn check_rollups(main: &heed::Env, complete: bool) {
    use std::collections::BTreeMap;

    // Opened before the read transaction, which would not see a database
    // created after it began.
    let blocks_db = index::blocks::BlocksDb::open(main).unwrap();
    let links = index::links::LinksDb::open(main).unwrap();
    let rollups = index::rollups::RollupsDb::open(main).unwrap();
    let flags = index::flags::FlagsDb::open(main).unwrap();
    let edges = index::edges::EdgesDb::open(main).unwrap();
    let rtxn = main.read_txn().unwrap();
    let blocks: Vec<(u32, u32)> = blocks_db
        .entries(&rtxn)
        .unwrap()
        .map(|row| {
            let (key, value) = row.unwrap();
            (key.height.0, value.header_time)
        })
        .collect();
    let mut days = Vec::new();
    let mut previous = 0;
    for &(_, time) in &blocks {
        previous = if days.is_empty() {
            time / 86_400
        } else {
            previous.max(time / 86_400)
        };
        days.push(previous);
    }
    let tip = blocks.len().saturating_sub(1);
    // A day is written when a later day begins at or below tip - 100.
    let closable = (1..days.len())
        .rev()
        .find(|&next| next + 100 <= tip && days[next] > days[next - 1])
        .map(|next| next - 1);

    let mark = rollups
        .mark(&rtxn)
        .unwrap()
        .map(|mark| (mark.day.0, mark.height.0 as usize));
    // After a rollback the mark can be further: what was counted when the
    // tip was higher is still out of reach of any rollback.
    if complete {
        assert!(
            mark.map(|(_, height)| height) >= closable,
            "the rollup mark {mark:?} is behind block {closable:?}"
        );
    }
    let counted = mark.map(|(_, height)| height);
    if let Some((day, height)) = mark {
        assert_eq!(days[height], day, "the day of the mark");
        let next = days.get(height + 1).expect("the block that ended the day");
        assert!(*next > day, "the mark ends a day");
    }

    let mut counts: BTreeMap<(u32, u32), (u32, u32)> = BTreeMap::new();
    let mut miners = std::collections::BTreeSet::new();
    for row in links.entries(&rtxn).unwrap() {
        let (key, value) = row.unwrap();
        let height = key.height.0 as usize;
        if counted.is_none_or(|counted| height > counted) {
            continue;
        }
        if key.tx_index.0 != 0 {
            for entry in &value.inputs {
                counts.entry((days[height], entry.addr_id.0)).or_default().0 += 1;
            }
        }
        for entry in &value.outputs {
            counts.entry((days[height], entry.addr_id.0)).or_default().1 += 1;
            if key.tx_index.0 == 0 {
                miners.insert(entry.addr_id.0);
            }
        }
    }
    let tagged: std::collections::BTreeSet<u32> = flags
        .entries(&rtxn)
        .unwrap()
        .map(|row| {
            let (addr_id, flags) = row.unwrap();
            assert_eq!(flags, codec::records::flags::AddrFlags::MINER);
            addr_id.0
        })
        .collect();
    assert_eq!(tagged, miners, "miner tags against the coinbases in links");

    check_edges(&edges, &links, &rtxn, &days, counted);
    let expected: Vec<_> = counts
        .into_iter()
        .map(|((day, addr_id), (input, output))| (day, addr_id, input, output))
        .collect();

    drop(rtxn);
    assert_eq!(rollup_rows(main), expected, "day rollups against links");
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
