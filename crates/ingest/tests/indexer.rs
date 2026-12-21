use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::pow::CompactTarget;
use bitcoin::transaction::Version as TxVersion;
use bitcoin::{
    Amount, Block, BlockHash, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxMerkleNode,
    TxOut, Witness,
};
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::addr_out::{AddrOutKey, AddrOutValue, SpentAt};
use codec::records::tx_edges::{EdgeInput, TxEdgesKey, TxEdgesValue};
use codec::records::utxo::{UtxoKey, UtxoValue};
use heed::Env;
use index::addr_dict::AddrDictDb;
use index::addr_out::AddrOutDb;
use index::addr_rev::AddrRevDb;
use index::tx_edges::TxEdgesDb;
use index::utxo::UtxoDb;
use index::utxo_cache::UtxoCache;
use ingest::block_source::{BlockSource, FixtureBlockSource};
use ingest::indexer::{Indexer, IndexerError, Interner};
use tempfile::TempDir;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/regtest-chain.hex");

const MINER: &[u8] = b"miner";
const ALICE: &[u8] = b"alice";
const BOB: &[u8] = b"bob";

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

    fn interner(&self) -> Interner<'_> {
        let addr_dict = AddrDictDb::open(&self.main).unwrap();
        let addr_rev = AddrRevDb::open(&self.main).unwrap();

        Interner::open(&self.main, addr_dict, addr_rev).unwrap()
    }

    fn indexer(&self) -> Indexer<'_, '_> {
        Indexer::new(
            self.interner(),
            AddrOutDb::open(&self.main).unwrap(),
            TxEdgesDb::open(&self.main).unwrap(),
            UtxoCache::new(UtxoDb::open(&self.utxo).unwrap()),
        )
    }

    fn edges(&self, height: u32, tx_index: u32) -> TxEdgesValue {
        let rtxn = self.main.read_txn().unwrap();
        let key = TxEdgesKey {
            height: Height(height),
            tx_index: TxIndex(tx_index),
        };

        TxEdgesDb::open(&self.main)
            .unwrap()
            .get(&rtxn, &key)
            .unwrap()
            .expect("missing tx_edges row")
    }

    fn addr_out(&self, addr_id: AddrId, height: u32, tx_index: u32, vout: u32) -> AddrOutValue {
        let rtxn = self.main.read_txn().unwrap();
        let key = AddrOutKey {
            addr_id,
            height: Height(height),
            tx_index: TxIndex(tx_index),
            vout,
        };

        AddrOutDb::open(&self.main)
            .unwrap()
            .get(&rtxn, &key)
            .unwrap()
            .expect("missing addr_out row")
    }

    fn coin(&self, outpoint: OutPoint) -> Option<UtxoValue> {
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

fn spent(coinbase: bool, height: u32, tx_index: u32, vin: u32) -> AddrOutValue {
    AddrOutValue {
        coinbase,
        spent_at: Some(SpentAt {
            height: Height(height),
            tx_index: TxIndex(tx_index),
            vin,
        }),
    }
}

fn input(addr_id: AddrId, height: u32, tx_index: u32, vout: u32) -> EdgeInput {
    EdgeInput {
        addr_id,
        prev_height: Height(height),
        prev_tx_index: TxIndex(tx_index),
        prev_vout: vout,
    }
}

/// Block 0 mines a coin. Block 1 pays it to Alice twice, with an
/// `OP_RETURN` in between, and spends both of her coins to Bob in the next
/// transaction.
fn chain() -> [Block; 2] {
    let mined = coinbase(0);
    let to_alice = tx(
        &[outpoint(&mined, 1)],
        vec![script(ALICE), op_return(), script(ALICE)],
    );
    let to_bob = tx(
        &[outpoint(&to_alice, 2), outpoint(&to_alice, 0)],
        vec![script(BOB)],
    );

    [
        block(vec![mined]),
        block(vec![coinbase(1), to_alice, to_bob]),
    ]
}

/// Checks every row the chain should produce.
fn assert_chain_rows(envs: &Envs, blocks: &[Block; 2]) {
    let (miner, alice, bob) = (AddrId(0), AddrId(1), AddrId(2));

    for height in 0..2 {
        let edges = envs.edges(height, 0);
        assert_eq!(edges.inputs, []);
        assert_eq!(edges.outputs, [miner], "OP_RETURN must not be listed");
    }

    let to_alice = envs.edges(1, 1);
    assert_eq!(to_alice.inputs, [input(miner, 0, 0, 1)]);
    assert_eq!(to_alice.outputs, [alice, alice]);

    let to_bob = envs.edges(1, 2);
    assert_eq!(
        to_bob.inputs,
        [input(alice, 1, 1, 2), input(alice, 1, 1, 0)]
    );
    assert_eq!(to_bob.outputs, [bob]);

    assert_eq!(envs.addr_out(miner, 0, 0, 1), spent(true, 1, 1, 0));
    assert_eq!(envs.addr_out(alice, 1, 1, 2), spent(false, 1, 2, 0));
    assert_eq!(envs.addr_out(alice, 1, 1, 0), spent(false, 1, 2, 1));
    assert!(envs.addr_out(miner, 1, 0, 1).spent_at.is_none());
    assert!(envs.addr_out(bob, 1, 2, 0).spent_at.is_none());

    // Only the three addresses have an id: no OP_RETURN script got one.
    let rtxn = envs.main.read_txn().unwrap();
    let addr_rev = AddrRevDb::open(&envs.main).unwrap();
    assert_eq!(addr_rev.max_addr_id(&rtxn).unwrap(), Some(bob));

    // Only the unspent coins are left.
    let [first, second] = blocks;
    let (new_coinbase, to_alice, to_bob) =
        (&second.txdata[0], &second.txdata[1], &second.txdata[2]);
    assert!(envs.coin(outpoint(new_coinbase, 0)).is_none(), "OP_RETURN");
    assert!(envs.coin(outpoint(new_coinbase, 1)).is_some());
    assert!(envs.coin(outpoint(to_bob, 0)).is_some());
    assert!(envs.coin(outpoint(&first.txdata[0], 1)).is_none());
    for vout in 0..3 {
        assert!(envs.coin(outpoint(to_alice, vout)).is_none());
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
        height: Height(1),
        tx_index: TxIndex(0),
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
    for height in 0..u32::try_from(blocks.len()).unwrap() {
        let edges = envs.edges(height, 0);
        assert_eq!(edges.inputs, []);
        assert_eq!(edges.outputs.len(), 1, "height {height}");

        let out = envs.addr_out(edges.outputs[0], height, 0, 0);
        assert!(out.coinbase);
        assert!(out.spent_at.is_none());
    }
}

#[test]
fn interner_dedupes_repeated_scripts() {
    let envs = Envs::new();
    let mut interner = envs.interner();

    let script_a = b"script a".as_slice();
    let script_b = b"script b".as_slice();

    let mut wtxn = envs.main.write_txn().unwrap();

    let a1 = interner.intern(&mut wtxn, script_a).unwrap();
    let b1 = interner.intern(&mut wtxn, script_b).unwrap();
    let a2 = interner.intern(&mut wtxn, script_a).unwrap();

    wtxn.commit().unwrap();

    assert_eq!(a1, a2, "the same script should reuse its addr_id");
    assert_ne!(a1, b1, "different scripts should get different addr_ids");

    // A fresh interner, opened against the same env, should resume the
    // counter rather than reassign an addr_id already on disk.
    let mut second_interner = envs.interner();

    let mut wtxn = envs.main.write_txn().unwrap();
    let a3 = second_interner.intern(&mut wtxn, script_a).unwrap();
    let c1 = second_interner
        .intern(&mut wtxn, b"script c".as_slice())
        .unwrap();
    wtxn.commit().unwrap();

    assert_eq!(a1, a3, "a script already on disk should keep its addr_id");
    assert_ne!(c1, a1);
    assert_ne!(c1, b1);
}
