//! The rows worked out by hand, read from the engine: amounts, balances,
//! coins and the odd transactions.

mod common;

use bitcoin::hashes::{Hash, sha256};
use bitcoin::{Block, OutPoint, ScriptBuf, Transaction};
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksKey;
use codec::records::utxo::UtxoKey;
use common::engine::{assert_answers, linked, reader, sync};
use common::{block, coinbase, op_return, outpoint, script, tx, tx_paying};
use engine::Reader;
use ingest::block_source::{BlockSource, FixtureBlockSource};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/regtest-chain.hex");

const ALICE: &[u8] = b"alice";
const BOB: &[u8] = b"bob";
const CAROL: &[u8] = b"carol";
const DAVE: &[u8] = b"dave";
const ERIN: &[u8] = b"erin";
const MINER: &[u8] = b"miner";

/// 50 BTC.
const REWARD: u64 = 5_000_000_000;

/// A transaction: ((height, `tx_index`), inputs, outputs), each side as
/// (`addr_id`, satoshis).
type AmountsRow = ((u32, u32), Vec<(u32, u64)>, Vec<(u32, u64)>);

/// Every transaction of the folder.
fn amounts(reader: &Reader, blocks: &[Block]) -> Vec<AmountsRow> {
    let side = |side: Vec<codec::records::links::LinksEntry>| {
        side.into_iter()
            .map(|entry| (entry.addr_id.0, entry.amount))
            .collect()
    };
    let mut rows = Vec::new();
    for (height, block) in (0..).zip(blocks) {
        for tx in 0..u32::try_from(block.txdata.len()).unwrap() {
            let row = reader.links(Height(height), TxIndex(tx)).unwrap().unwrap();
            rows.push(((height, tx), side(row.inputs), side(row.outputs)));
        }
    }
    rows
}

/// Every balance after a transaction, as (`addr_id`, height, `tx_index`,
/// balance).
fn balances(reader: &Reader) -> Vec<(u32, u32, u32, u64)> {
    (0..reader.next_addr_id().unwrap().0)
        .flat_map(|id| reader.history(AddrId(id)).unwrap())
        .map(|(key, value)| (key.addr_id.0, key.height.0, key.tx_index.0, value.balance))
        .collect()
}

/// The address of the coin, if it is unspent.
fn coin(reader: &Reader, outpoint: OutPoint) -> Option<AddrId> {
    let key = UtxoKey {
        txid: outpoint.txid.to_byte_array(),
        vout: outpoint.vout,
    };
    reader.coin(&key).unwrap().map(|coin| coin.addr_id)
}

/// The height of the block that made the coin, if it is unspent.
fn maker(reader: &Reader, outpoint: OutPoint) -> Option<u32> {
    let key = UtxoKey {
        txid: outpoint.txid.to_byte_array(),
        vout: outpoint.vout,
    };
    reader.coin(&key).unwrap().map(|coin| coin.made.height.0)
}

/// A coinbase with the given outputs. `tag` sets its txid.
fn coinbase_paying(tag: u32, outputs: Vec<(ScriptBuf, u64)>) -> Transaction {
    let mut tx = tx_paying(&[OutPoint::null()], outputs);
    tx.input[0].script_sig = script(&tag.to_be_bytes());
    tx
}

/// Three blocks with amounts chosen by hand. Alice appears in three
/// transactions of block 1, and pays herself twice in block 2. Some value
/// goes to `OP_RETURN` outputs and to fees. Erin gets a coin of 0.
fn paid_chain() -> [Block; 3] {
    let mined = coinbase_paying(0, vec![(op_return(), 7), (script(MINER), REWARD)]);
    let t1 = tx_paying(&[outpoint(&mined, 1)], vec![(script(ALICE), 4_999_990_000)]);
    let t2 = tx_paying(
        &[outpoint(&t1, 0)],
        vec![
            (script(BOB), 3_000_000_000),
            (script(ALICE), 1_990_000_000),
            (op_return(), 1_000),
        ],
    );
    let t3 = tx_paying(
        &[outpoint(&t2, 0)],
        vec![
            (script(CAROL), 1_000_000_000),
            (script(DAVE), 1_999_000_000),
            (script(ALICE), 500_000),
        ],
    );
    let t4 = tx_paying(
        &[outpoint(&t2, 1), outpoint(&t3, 2)],
        vec![
            (script(ALICE), 600_000_000),
            (script(BOB), 990_000_000),
            (script(ALICE), 400_000_000),
            (script(ERIN), 0),
        ],
    );

    [
        block(vec![mined]),
        block(vec![
            coinbase_paying(1, vec![(script(MINER), REWARD)]),
            t1,
            t2,
            t3,
        ]),
        block(vec![coinbase_paying(2, vec![(script(MINER), REWARD)]), t4]),
    ]
}

/// Block 3 repeats the coinbase of block 1 while its coin is unspent, and
/// block 4 spends that coin.
fn repeating_chain() -> [Block; 5] {
    repeating_chain_with(0, 0).try_into().unwrap()
}

/// [`repeating_chain`] with `before` more blocks before the repeat, and
/// `after` more between it and the spend.
fn repeating_chain_with(before: u32, after: u32) -> Vec<Block> {
    let mined = |tag| coinbase_paying(tag, vec![(script(MINER), REWARD)]);
    let repeated = mined(77);
    let spend = tx_paying(&[outpoint(&repeated, 0)], vec![(script(ALICE), REWARD)]);
    let fill = |from: u32, count| (from..from + count).map(|tag| block(vec![mined(tag)]));

    let mut blocks = vec![
        block(vec![mined(0)]),
        block(vec![repeated.clone()]),
        block(vec![mined(2)]),
    ];
    blocks.extend(fill(1_000, before));
    blocks.push(block(vec![repeated]));
    blocks.extend(fill(2_000, after));
    blocks.push(block(vec![mined(4), spend]));

    blocks
}

#[tokio::test(flavor = "multi_thread")]
async fn balances_match_the_ones_worked_out_by_hand() {
    let blocks = linked(paid_chain().to_vec());
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks).await.unwrap();
    let reader = reader(dir.path());
    let (miner, alice, bob, carol, dave, erin) = (0, 1, 2, 3, 4, 5);

    assert_eq!(
        amounts(&reader, &blocks),
        [
            ((0, 0), vec![], vec![(miner, REWARD)]),
            ((1, 0), vec![], vec![(miner, REWARD)]),
            ((1, 1), vec![(miner, REWARD)], vec![(alice, 4_999_990_000)]),
            (
                (1, 2),
                vec![(alice, 4_999_990_000)],
                vec![(bob, 3_000_000_000), (alice, 1_990_000_000)]
            ),
            (
                (1, 3),
                vec![(bob, 3_000_000_000)],
                vec![
                    (carol, 1_000_000_000),
                    (dave, 1_999_000_000),
                    (alice, 500_000)
                ]
            ),
            ((2, 0), vec![], vec![(miner, REWARD)]),
            (
                (2, 1),
                vec![(alice, 1_990_500_000)],
                vec![(alice, 1_000_000_000), (bob, 990_000_000), (erin, 0)]
            ),
        ]
    );
    assert_eq!(
        balances(&reader),
        [
            (miner, 0, 0, 5_000_000_000),
            (miner, 1, 0, 10_000_000_000),
            (miner, 1, 1, 5_000_000_000),
            (miner, 2, 0, 10_000_000_000),
            (alice, 1, 1, 4_999_990_000),
            (alice, 1, 2, 1_990_000_000),
            (alice, 1, 3, 1_990_500_000),
            (alice, 2, 1, 1_000_000_000),
            (bob, 1, 2, 3_000_000_000),
            (bob, 1, 3, 0),
            (bob, 2, 1, 990_000_000),
            (carol, 1, 3, 1_000_000_000),
            (dave, 1, 3, 1_999_000_000),
            (erin, 2, 1, 0),
        ]
    );
    // A coin of 0 is still a coin.
    assert_eq!(
        coin(&reader, outpoint(&blocks[2].txdata[1], 3)),
        Some(AddrId(erin))
    );
    // The expected answers agree with the hand.
    assert_answers(dir.path(), &blocks);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_coinbase_takes_the_lost_coin_from_the_balance() {
    let blocks = linked(repeating_chain().to_vec());
    let (miner, alice) = (0, 1);
    let dir = tempfile::tempdir().unwrap();
    // Stopped before the repeat, and on it, and then finished.
    for len in [3, 4, 5] {
        sync(dir.path(), &blocks[..len]).await.unwrap();
    }
    let reader = reader(dir.path());

    // The lost coin is the input of the repeat, so the amounts explain
    // the balance.
    assert_eq!(
        amounts(&reader, &blocks)[3],
        ((3, 0), vec![(miner, REWARD)], vec![(miner, REWARD)])
    );
    assert_eq!(
        balances(&reader),
        [
            (miner, 0, 0, REWARD),
            (miner, 1, 0, 2 * REWARD),
            (miner, 2, 0, 3 * REWARD),
            (miner, 3, 0, 3 * REWARD),
            (miner, 4, 0, 4 * REWARD),
            (miner, 4, 1, 3 * REWARD),
            (alice, 4, 1, REWARD),
        ]
    );
    assert_eq!(coin(&reader, outpoint(&blocks[1].txdata[0], 0)), None);
    assert_answers(dir.path(), &blocks);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_coin_of_a_repeated_coinbase_is_the_later_ones() {
    // With more than 100 blocks after a coin, it is in the saved files: the
    // earlier coin, or the later one, or both.
    for (before, after) in [(0, 0), (0, 110), (110, 110)] {
        let blocks = linked(repeating_chain_with(before, after));
        let repeat = 3 + before;
        let spend = repeat + after + 1;
        let coinbase = outpoint(&blocks[1].txdata[0], 0);
        let at_repeat = repeat as usize + 1;
        // In one run, and stopped before the repeat and after it.
        for stops in [vec![], vec![repeat as usize, at_repeat]] {
            let dir = tempfile::tempdir().unwrap();
            for len in stops {
                sync(dir.path(), &blocks[..len]).await.unwrap();
                let made = if len < at_repeat { 1 } else { repeat };
                assert_eq!(maker(&reader(dir.path()), coinbase), Some(made));
            }
            sync(dir.path(), &blocks[..blocks.len() - 1]).await.unwrap();
            assert_eq!(maker(&reader(dir.path()), coinbase), Some(repeat));
            sync(dir.path(), &blocks).await.unwrap();

            let reader = reader(dir.path());
            let from = reader
                .sources_each([(Height(spend), TxIndex(1))], |sources| sources)
                .unwrap();
            let from: Vec<_> = from.into_iter().flatten().flatten().collect();
            let from: Vec<_> = from.iter().map(|source| source.made.height.0).collect();
            assert_eq!(from, [repeat]);
            let miner = AddrId(0);
            let spenders = |made| reader.spends(miner, Height(made), TxIndex(0)).unwrap();
            let by = LinksKey {
                height: Height(spend),
                tx_index: TxIndex(1),
            };
            assert_eq!(spenders(repeat), [(0, by)]);
            assert_eq!(spenders(1), []);
            assert_answers(dir.path(), &blocks);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reorg_across_a_repeated_coinbase_keeps_the_earlier_coin() {
    // A longer branch that leaves before the repeat, or right after it. The
    // earlier coin is in memory, or in the saved files.
    for before in [0, 110] {
        let blocks = linked(repeating_chain_with(before, 0));
        let repeat = 3 + before;
        for (to, made) in [(repeat - 1, 1), (repeat, repeat)] {
            let mut other = blocks[..=to as usize].to_vec();
            other.extend((0..4).map(|at| block(vec![coinbase(100 + at)])));
            let other = linked(other);

            let dir = tempfile::tempdir().unwrap();
            sync(dir.path(), &blocks).await.unwrap();
            sync(dir.path(), &other).await.unwrap();

            let reader = reader(dir.path());
            let coinbase = outpoint(&blocks[1].txdata[0], 0);
            assert_eq!(coin(&reader, coinbase), Some(AddrId(0)));
            assert_eq!(maker(&reader, coinbase), Some(made));
            assert_answers(dir.path(), &other);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_with_only_op_return_outputs_keeps_an_empty_row() {
    let mined = coinbase(0);
    let burn = tx(&[outpoint(&mined, 1)], vec![op_return()]);
    let blocks = linked(vec![block(vec![mined]), block(vec![coinbase(1), burn])]);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks).await.unwrap();
    let reader = reader(dir.path());

    assert_eq!(amounts(&reader, &blocks)[2], ((1, 1), vec![(0, 1)], vec![]));
    let touched: Vec<_> = balances(&reader)
        .iter()
        .map(|&(id, height, tx, _)| (id, height, tx))
        .collect();
    assert_eq!(touched, [(0, 0, 0), (0, 1, 0), (0, 1, 1)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn spending_a_spent_coin_is_an_error() {
    let mined = coinbase(0);
    let spend = |to: &[u8]| tx(&[outpoint(&mined, 1)], vec![script(to)]);
    let good = linked(vec![
        block(vec![mined.clone()]),
        block(vec![coinbase(1), spend(ALICE)]),
    ]);
    let mut bad = good.clone();
    bad.push(block(vec![coinbase(2), spend(BOB)]));
    let bad = linked(bad);

    // Spent in the block before it, saved or not.
    for first in [&good[..], &good[..1]] {
        let dir = tempfile::tempdir().unwrap();
        sync(dir.path(), first).await.unwrap();
        assert!(sync(dir.path(), &bad).await.is_err());
        // What it saved is a part of the good chain.
        sync(dir.path(), &good).await.unwrap();
        assert_answers(dir.path(), &good);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn fixture_chain_indexes_only_the_block_rewards() {
    let mut source = FixtureBlockSource::open(FIXTURE).unwrap();
    let mut blocks = Vec::new();
    while let Some(block) = source.next_block().unwrap() {
        blocks.push(block);
    }
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks).await.unwrap();
    let reader = reader(dir.path());

    // Every block is a lone coinbase. Past genesis it also carries an
    // OP_RETURN witness commitment, which must leave no trace.
    let rows = amounts(&reader, &blocks);
    assert_eq!(rows.len(), blocks.len());
    for (block, (_, inputs, outputs)) in blocks.iter().zip(&rows) {
        assert_eq!(*inputs, []);
        assert_eq!(outputs.len(), 1);
        let script = block.txdata[0].output[0].script_pubkey.as_bytes();
        let hash = sha256::Hash::hash(script).to_byte_array();
        assert_eq!(reader.addr_id(&hash).unwrap(), Some(AddrId(outputs[0].0)));
    }
    assert_eq!(rows[0].2[0].0, 0, "the genesis address has id 0");
    assert_answers(dir.path(), &blocks);
}
