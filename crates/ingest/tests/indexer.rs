use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::pow::CompactTarget;
use bitcoin::transaction::Version as TxVersion;
use bitcoin::{
    Amount, Block, BlockHash, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxMerkleNode,
    TxOut, Witness,
};
use codec::primitives::{AddrId, Height};
use codec::records::utxo::UtxoKey;
use heed::Env;
use index::addr_dict::AddrDictDb;
use index::blocks::BlocksDb;
use index::links::LinksDb;
use index::threads::ThreadsDb;
use index::utxo::UtxoDb;
use index::utxo_cache::UtxoCache;
use ingest::block_source::{BlockSource, FixtureBlockSource};
use ingest::indexer::{Indexer, IndexerError};
use tempfile::TempDir;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/regtest-chain.hex");

const MINER: &[u8] = b"miner";
const ALICE: &[u8] = b"alice";
const BOB: &[u8] = b"bob";

/// A `links` row: ((height, `tx_index`), inputs, outputs).
type LinksRow = ((u32, u32), Vec<u32>, Vec<u32>);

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

        Indexer::open(&self.main, utxo).unwrap()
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
        let ids = |side: Vec<AddrId>| side.into_iter().map(|id| id.0).collect();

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
            .map(|key| (key.addr_id.0, key.height.0, key.tx_index.0))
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
    }
}

/// Indexes `blocks` from height `first` in one batch, then commits.
fn index_batch<'a>(
    envs: &'a Envs,
    indexer: &mut Indexer<'a, 'a>,
    first: u32,
    blocks: &[Block],
) -> Result<(), IndexerError> {
    let mut wtxn = envs.main.write_txn().unwrap();
    let mut utxo_wtxn = envs.utxo.write_txn().unwrap();

    for (height, block) in (first..).zip(blocks) {
        indexer.index_block(block, Height(height), &mut wtxn, &utxo_wtxn)?;
    }

    indexer.flush(&mut wtxn, &mut utxo_wtxn)?;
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

fn script(bytes: &[u8]) -> ScriptBuf {
    ScriptBuf::from_bytes(bytes.to_vec())
}

fn op_return() -> ScriptBuf {
    ScriptBuf::new_op_return(b"satoscope")
}

fn tx(inputs: &[OutPoint], outputs: Vec<ScriptBuf>) -> Transaction {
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
fn coinbase(height: u32) -> Transaction {
    let mut tx = tx(&[OutPoint::null()], vec![op_return(), script(MINER)]);
    tx.input[0].script_sig = script(&height.to_be_bytes());
    tx
}

fn block(txdata: Vec<Transaction>) -> Block {
    Block {
        header: Header {
            version: Version::ONE,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::all_zeros(),
            time: 0,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        },
        txdata,
    }
}

fn outpoint(tx: &Transaction, vout: u32) -> OutPoint {
    OutPoint::new(tx.compute_txid(), vout)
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
    let value = AddrId(1);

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
