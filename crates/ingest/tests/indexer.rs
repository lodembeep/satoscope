mod common;

use bitcoin::hashes::Hash;
use bitcoin::{Block, OutPoint};
use bitcoin::{ScriptBuf, Transaction};
use codec::primitives::{AddrId, Height};
use codec::records::links::LinksEntry;
use codec::records::threads::ThreadsKey;
use codec::records::threads::ThreadsValue;
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::Encode;
use common::{
    assert_coins_equal_balances, block, coinbase, op_return, outpoint, script, tx, tx_paying,
};
use heed::Env;
use index::addr_dict::AddrDictDb;
use index::blocks::BlocksDb;
use index::links::LinksDb;
use index::threads::ThreadsDb;
use index::undo::UndoDb;
use index::utxo::UtxoDb;
use index::utxo_cache::UtxoCache;
use ingest::block_source::{BlockSource, FixtureBlockSource};
use ingest::indexer::{Indexer, IndexerError};
use ingest::memory::Memory;
use ingest::prepare::PreparedBlock;
use ingest::rollback;
use tempfile::TempDir;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/regtest-chain.hex");

const ALICE: &[u8] = b"alice";
const BOB: &[u8] = b"bob";
const CAROL: &[u8] = b"carol";
const DAVE: &[u8] = b"dave";
const ERIN: &[u8] = b"erin";
const MINER: &[u8] = b"miner";

/// 50 BTC.
const REWARD: u64 = 5_000_000_000;

/// A `links` row: ((height, `tx_index`), inputs, outputs).
type LinksRow = ((u32, u32), Vec<u32>, Vec<u32>);

/// A `links` row with amounts, each side as (`addr_id`, satoshis).
type AmountsRow = ((u32, u32), Vec<(u32, u64)>, Vec<(u32, u64)>);

struct Envs {
    main: Env,
    utxo: Env,
    _dirs: [TempDir; 2],
}

impl Envs {
    fn new() -> Self {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];

        Self {
            main: index::open_env(dirs[0].path()).unwrap(),
            utxo: index::utxo::open_env(dirs[1].path()).unwrap(),
            _dirs: dirs,
        }
    }

    fn indexer(&self) -> Indexer<'_, '_> {
        let utxo = UtxoCache::new(UtxoDb::open(&self.utxo).unwrap());

        Indexer::open(&self.main, utxo, Memory::default()).unwrap()
    }

    /// Every `blocks` row, as (height, hash, time, first `addr_id`).
    fn blocks(&self) -> Vec<(u32, [u8; 32], u32, u32)> {
        let rtxn = self.main.read_txn().unwrap();

        BlocksDb::open(&self.main)
            .unwrap()
            .entries(&rtxn)
            .unwrap()
            .map(Result::unwrap)
            .map(|(key, value)| {
                (
                    key.height.0,
                    value.hash,
                    value.header_time,
                    value.first_addr_id.0,
                )
            })
            .collect()
    }

    /// Every `links` row.
    fn links(&self) -> Vec<LinksRow> {
        let rtxn = self.main.read_txn().unwrap();
        let ids = |side: Vec<LinksEntry>| side.into_iter().map(|entry| entry.addr_id.0).collect();

        LinksDb::open(&self.main)
            .unwrap()
            .entries(&rtxn)
            .unwrap()
            .map(Result::unwrap)
            .map(|(key, value)| {
                (
                    (key.height.0, key.tx_index.0),
                    ids(value.inputs),
                    ids(value.outputs),
                )
            })
            .collect()
    }

    /// Every `threads` row, as (`addr_id`, height, `tx_index`).
    fn threads(&self) -> Vec<(u32, u32, u32)> {
        let rtxn = self.main.read_txn().unwrap();

        ThreadsDb::open(&self.main)
            .unwrap()
            .entries(&rtxn)
            .unwrap()
            .map(Result::unwrap)
            .map(|(key, _)| (key.addr_id.0, key.height.0, key.tx_index.0))
            .collect()
    }

    /// Every `links` row, with amounts: ((height, `tx_index`), inputs,
    /// outputs), each side as (`addr_id`, satoshis).
    fn amounts(&self) -> Vec<AmountsRow> {
        let rtxn = self.main.read_txn().unwrap();
        let side = |side: Vec<LinksEntry>| {
            side.into_iter()
                .map(|entry| (entry.addr_id.0, entry.amount))
                .collect()
        };

        LinksDb::open(&self.main)
            .unwrap()
            .entries(&rtxn)
            .unwrap()
            .map(Result::unwrap)
            .map(|(key, value)| {
                (
                    (key.height.0, key.tx_index.0),
                    side(value.inputs),
                    side(value.outputs),
                )
            })
            .collect()
    }

    /// Every `threads` row, as (`addr_id`, height, `tx_index`, balance).
    fn balances(&self) -> Vec<(u32, u32, u32, u64)> {
        let rtxn = self.main.read_txn().unwrap();

        ThreadsDb::open(&self.main)
            .unwrap()
            .entries(&rtxn)
            .unwrap()
            .map(Result::unwrap)
            .map(|(key, value)| (key.addr_id.0, key.height.0, key.tx_index.0, value.balance))
            .collect()
    }

    fn addr_count(&self) -> u64 {
        let rtxn = self.main.read_txn().unwrap();

        AddrDictDb::open(&self.main).unwrap().len(&rtxn).unwrap()
    }

    fn coin(&self, outpoint: OutPoint) -> Option<AddrId> {
        let rtxn = self.utxo.read_txn().unwrap();

        UtxoDb::open(&self.utxo)
            .unwrap()
            .get(&rtxn, &utxo_key(outpoint))
            .unwrap()
            .map(|coin| coin.addr_id)
    }
}

/// Indexes `blocks` from height `first` in one batch, then commits.
fn index_batch<'a>(
    envs: &'a Envs,
    indexer: &mut Indexer<'a, 'a>,
    first: u32,
    blocks: &[Block],
) -> Result<(), IndexerError> {
    let utxo_db = UtxoDb::open(&envs.utxo).unwrap();
    let mut wtxn = envs.main.write_txn().unwrap();
    let mut utxo_wtxn = envs.utxo.write_txn().unwrap();

    for (height, block) in (first..).zip(blocks) {
        indexer.index_block(
            &PreparedBlock::new(block),
            Height(height),
            &mut wtxn,
            &utxo_wtxn,
        )?;
    }

    indexer.flush(&mut wtxn, &mut utxo_wtxn)?;
    // As the syncer does, so that a rollback knows the map's height.
    let last = first + u32::try_from(blocks.len()).unwrap() - 1;
    utxo_db.set_height(&mut utxo_wtxn, Height(last))?;
    wtxn.commit().unwrap();
    utxo_wtxn.commit().unwrap();

    Ok(())
}

fn utxo_key(outpoint: OutPoint) -> UtxoKey {
    UtxoKey {
        txid: outpoint.txid.to_byte_array(),
        vout: outpoint.vout,
    }
}

/// Block 0 mines a coin. In block 1 the miner pays Alice twice, with an
/// `OP_RETURN` in between, and Alice spends both coins in the next
/// transaction, to Bob and back to herself.
fn chain() -> [Block; 2] {
    let mined = coinbase(0);
    let to_alice = tx(
        &[outpoint(&mined, 1)],
        vec![script(ALICE), op_return(), script(ALICE)],
    );
    let to_bob = tx(
        &[outpoint(&to_alice, 2), outpoint(&to_alice, 0)],
        vec![script(BOB), script(ALICE)],
    );

    [
        block(vec![mined]),
        block(vec![coinbase(1), to_alice, to_bob]),
    ]
}

/// Checks every row the chain should produce.
fn assert_chain_rows(envs: &Envs, blocks: &[Block; 2]) {
    // Ids follow chain order. No OP_RETURN script got one.
    let (miner, alice, bob) = (0, 1, 2);
    assert_eq!(envs.addr_count(), 3);

    let hash = |block: &Block| block.block_hash().to_byte_array();
    assert_eq!(
        envs.blocks(),
        [(0, hash(&blocks[0]), 0, 0), (1, hash(&blocks[1]), 0, 1)]
    );

    // Each side lists an address once.
    assert_eq!(
        envs.links(),
        [
            ((0, 0), vec![], vec![miner]),
            ((1, 0), vec![], vec![miner]),
            ((1, 1), vec![miner], vec![alice]),
            ((1, 2), vec![alice], vec![bob, alice]),
        ]
    );

    // One row per address per transaction, even when it is on both sides.
    assert_eq!(
        envs.threads(),
        [
            (miner, 0, 0),
            (miner, 1, 0),
            (miner, 1, 1),
            (alice, 1, 1),
            (alice, 1, 2),
            (bob, 1, 2),
        ]
    );

    // Only the unspent coins are left.
    let [first, second] = blocks;
    let (new_coinbase, to_alice, to_bob) =
        (&second.txdata[0], &second.txdata[1], &second.txdata[2]);
    assert_eq!(envs.coin(outpoint(new_coinbase, 0)), None, "OP_RETURN");
    assert_eq!(envs.coin(outpoint(new_coinbase, 1)), Some(AddrId(miner)));
    assert_eq!(envs.coin(outpoint(to_bob, 0)), Some(AddrId(bob)));
    assert_eq!(envs.coin(outpoint(to_bob, 1)), Some(AddrId(alice)));
    assert_eq!(envs.coin(outpoint(&first.txdata[0], 1)), None);
    for vout in 0..3 {
        assert_eq!(envs.coin(outpoint(to_alice, vout)), None);
    }
}

#[test]
fn spends_inside_one_batch_never_read_the_disk() {
    let envs = Envs::new();
    let blocks = chain();
    let mut indexer = envs.indexer();

    index_batch(&envs, &mut indexer, 0, &blocks).unwrap();

    assert_chain_rows(&envs, &blocks);
    assert_eq!((indexer.utxo().hits(), indexer.utxo().misses()), (3, 0));
}

#[test]
fn spending_a_flushed_coin_gives_the_same_rows() {
    let envs = Envs::new();
    let blocks = chain();
    let mut indexer = envs.indexer();

    index_batch(&envs, &mut indexer, 0, &blocks[..1]).unwrap();
    assert!(envs.coin(outpoint(&blocks[0].txdata[0], 1)).is_some());
    index_batch(&envs, &mut indexer, 1, &blocks[1..]).unwrap();

    assert_chain_rows(&envs, &blocks);
    assert_eq!((indexer.utxo().hits(), indexer.utxo().misses()), (2, 1));
}

#[test]
fn spending_an_unknown_or_spent_coin_is_an_error() {
    let mined = coinbase(0);
    let coin = outpoint(&mined, 1);
    let unknown = OutPoint::new(mined.compute_txid(), 7);
    let first = block(vec![mined]);
    let spend = |coin| tx(&[coin], vec![script(BOB)]);

    for (missing, txs) in [
        (unknown, vec![coinbase(1), spend(unknown)]),
        (coin, vec![coinbase(1), spend(coin), spend(coin)]),
    ] {
        // Once with the coin still in memory, once with it on disk.
        for batches in [1, 2] {
            let envs = Envs::new();
            let mut indexer = envs.indexer();
            let blocks = [first.clone(), block(txs.clone())];

            let result = if batches == 1 {
                index_batch(&envs, &mut indexer, 0, &blocks)
            } else {
                index_batch(&envs, &mut indexer, 0, &blocks[..1]).unwrap();
                index_batch(&envs, &mut indexer, 1, &blocks[1..])
            };

            assert!(matches!(
                result,
                Err(IndexerError::MissingCoin { height: 1, outpoint }) if outpoint == missing
            ));
        }
    }
}

#[test]
fn a_coin_put_back_after_a_spend_can_be_spent_again() {
    let envs = Envs::new();
    let db = UtxoDb::open(&envs.utxo).unwrap();
    let key = UtxoKey {
        txid: [1; 32],
        vout: 0,
    };
    let value = UtxoValue {
        addr_id: AddrId(1),
        amount: 0,
    };

    let mut wtxn = envs.utxo.write_txn().unwrap();
    db.put(&mut wtxn, &key, &value).unwrap();

    let mut cache = UtxoCache::new(db);
    assert_eq!(cache.take(&wtxn, &key).unwrap(), Some(value));
    cache.insert(key, value);
    assert_eq!(cache.take(&wtxn, &key).unwrap(), Some(value));
    assert_eq!(cache.take(&wtxn, &key).unwrap(), None);

    cache.flush(&mut wtxn).unwrap();
    assert_eq!(db.get(&wtxn, &key).unwrap(), None);
}

#[test]
fn a_transaction_with_only_op_return_outputs_keeps_an_empty_row() {
    let envs = Envs::new();
    let mut indexer = envs.indexer();

    let mined = coinbase(0);
    let burn = tx(&[outpoint(&mined, 1)], vec![op_return()]);
    let blocks = [block(vec![mined]), block(vec![coinbase(1), burn])];
    index_batch(&envs, &mut indexer, 0, &blocks).unwrap();

    assert_eq!(envs.links()[2], ((1, 1), vec![0], vec![]));
    assert_eq!(envs.threads(), [(0, 0, 0), (0, 1, 0), (0, 1, 1)]);
}

#[test]
fn ids_continue_after_a_restart() {
    let envs = Envs::new();
    let blocks = chain();

    index_batch(&envs, &mut envs.indexer(), 0, &blocks[..1]).unwrap();
    index_batch(&envs, &mut envs.indexer(), 1, &blocks[1..]).unwrap();

    assert_chain_rows(&envs, &blocks);
}

#[test]
fn fixture_chain_indexes_only_the_block_rewards() {
    let envs = Envs::new();
    let mut indexer = envs.indexer();

    let mut source = FixtureBlockSource::open(FIXTURE).unwrap();
    let mut blocks = Vec::new();
    while let Some(block) = source.next_block().unwrap() {
        blocks.push(block);
    }

    index_batch(&envs, &mut indexer, 0, &blocks).unwrap();

    // Every block is a lone coinbase. Past genesis it also carries an
    // OP_RETURN witness commitment, which must leave no trace.
    let links = envs.links();
    let mut next_addr_id = 0;
    let mut expected_blocks = Vec::new();
    let mut expected_threads = Vec::new();

    assert_eq!(links.len(), blocks.len());
    for ((height, block), (key, inputs, outputs)) in (0..).zip(&blocks).zip(&links) {
        assert_eq!(*key, (height, 0));
        assert_eq!(*inputs, [0; 0]);
        assert_eq!(outputs.len(), 1);

        expected_blocks.push((
            height,
            block.block_hash().to_byte_array(),
            block.header.time,
            next_addr_id,
        ));
        expected_threads.push((outputs[0], height, 0));
        next_addr_id = next_addr_id.max(outputs[0] + 1);
    }
    expected_threads.sort_unstable();

    assert_eq!(links[0].2, [0], "the genesis address has id 0");
    assert_eq!(envs.blocks(), expected_blocks);
    assert_eq!(envs.threads(), expected_threads);
    assert_eq!(envs.addr_count(), u64::from(next_addr_id));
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

/// The amounts and balances of [`paid_chain`], worked out by hand.
fn assert_paid_rows(envs: &Envs, blocks: &[Block; 3]) {
    let (miner, alice, bob, carol, dave, erin) = (0, 1, 2, 3, 4, 5);

    assert_eq!(
        envs.amounts(),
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
        envs.balances(),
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
        envs.coin(outpoint(&blocks[2].txdata[1], 3)),
        Some(AddrId(erin))
    );
    assert_coins_equal_balances(&envs.main, &envs.utxo);
    let (coins, _) = common::coins_and_balances(&envs.main, &envs.utxo);
    assert_eq!(coins, 14_989_000_000);
}

#[test]
fn balances_match_the_ones_worked_out_by_hand() {
    let blocks = paid_chain();

    // In one batch, one block per batch, and with a new indexer for each
    // block, as after a restart.
    let envs = Envs::new();
    index_batch(&envs, &mut envs.indexer(), 0, &blocks).unwrap();
    assert_paid_rows(&envs, &blocks);

    let envs = Envs::new();
    let mut indexer = envs.indexer();
    for (height, block) in (0..).zip(&blocks) {
        index_batch(&envs, &mut indexer, height, std::slice::from_ref(block)).unwrap();
    }
    assert_paid_rows(&envs, &blocks);

    let envs = Envs::new();
    for (height, block) in (0..).zip(&blocks) {
        index_batch(
            &envs,
            &mut envs.indexer(),
            height,
            std::slice::from_ref(block),
        )
        .unwrap();
    }
    assert_paid_rows(&envs, &blocks);
}

/// Block 3 repeats the coinbase of block 1 while its coin is unspent, and
/// block 4 spends that coin.
fn repeating_chain() -> [Block; 5] {
    let repeated = coinbase_paying(77, vec![(script(MINER), REWARD)]);
    let spend = tx_paying(&[outpoint(&repeated, 0)], vec![(script(ALICE), REWARD)]);

    [
        block(vec![coinbase_paying(0, vec![(script(MINER), REWARD)])]),
        block(vec![repeated.clone()]),
        block(vec![coinbase_paying(2, vec![(script(MINER), REWARD)])]),
        block(vec![repeated]),
        block(vec![
            coinbase_paying(4, vec![(script(MINER), REWARD)]),
            spend,
        ]),
    ]
}

fn assert_repeating_rows(envs: &Envs, blocks: &[Block; 5]) {
    let (miner, alice) = (0, 1);

    // The lost coin is the input of the repeat, so the amounts explain
    // the balance.
    assert_eq!(
        envs.amounts()[3],
        ((3, 0), vec![(miner, REWARD)], vec![(miner, REWARD)])
    );
    assert_eq!(
        envs.balances(),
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
    assert_eq!(envs.coin(outpoint(&blocks[1].txdata[0], 0)), None);
    assert_coins_equal_balances(&envs.main, &envs.utxo);

    // The repeat changes nothing that a rollback would have to undo.
    let rtxn = envs.main.read_txn().unwrap();
    let undo = UndoDb::open(&envs.main)
        .unwrap()
        .get(&rtxn, Height(3))
        .unwrap()
        .unwrap();
    assert!(undo.created.is_empty() && undo.spent.is_empty());
}

#[test]
fn a_repeated_coinbase_takes_the_lost_coin_from_the_balance() {
    let blocks = repeating_chain();

    for batches in [&[5][..], &[3, 2], &[1, 1, 1, 1, 1], &[4, 1]] {
        let envs = Envs::new();
        let mut indexer = envs.indexer();
        let mut height = 0;
        for &len in batches {
            index_batch(
                &envs,
                &mut indexer,
                height,
                &blocks[height as usize..][..len],
            )
            .unwrap();
            height += u32::try_from(len).unwrap();
        }
        assert_repeating_rows(&envs, &blocks);
    }
}

#[test]
fn a_rollback_across_a_repeated_coinbase_keeps_the_earlier_coin() {
    let blocks = repeating_chain();

    for to in [2, 3] {
        let envs = Envs::new();
        index_batch(&envs, &mut envs.indexer(), 0, &blocks).unwrap();

        rollback::roll_back(&envs.main, &envs.utxo, Height(to)).unwrap();
        assert_eq!(
            envs.coin(outpoint(&blocks[1].txdata[0], 0)),
            Some(AddrId(0))
        );
        assert_coins_equal_balances(&envs.main, &envs.utxo);
        assert_eq!(
            envs.balances().last(),
            Some(&(0, to, 0, 3 * REWARD)),
            "the miner's balance at the new tip"
        );

        let next = to + 1;
        index_batch(&envs, &mut envs.indexer(), next, &blocks[next as usize..]).unwrap();
        assert_repeating_rows(&envs, &blocks);
    }
}

#[test]
fn a_balance_that_would_go_below_zero_is_an_error() {
    let envs = Envs::new();
    let mined = coinbase_paying(0, vec![(script(MINER), REWARD)]);
    let spend = tx_paying(&[outpoint(&mined, 0)], vec![(script(ALICE), REWARD)]);
    index_batch(&envs, &mut envs.indexer(), 0, &[block(vec![mined])]).unwrap();

    // A damaged row: the miner's balance no longer covers its coin.
    let threads = ThreadsDb::open(&envs.main).unwrap();
    let mut wtxn = envs.main.write_txn().unwrap();
    let row = ThreadsKey {
        addr_id: AddrId(0),
        height: Height(0),
        tx_index: codec::primitives::TxIndex(0),
    };
    threads
        .put(&mut wtxn, &row, &ThreadsValue { balance: 1 })
        .unwrap();
    wtxn.commit().unwrap();
    assert_eq!(ThreadsValue { balance: 1 }.encode(), 1_u64.to_be_bytes());

    let result = index_batch(
        &envs,
        &mut envs.indexer(),
        1,
        &[block(vec![coinbase(1), spend])],
    );
    assert!(matches!(
        result,
        Err(IndexerError::NegativeBalance {
            height: 1,
            addr_id: 0
        })
    ));
}
