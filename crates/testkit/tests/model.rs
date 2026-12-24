//! The expected answers of the test chains against the LMDB index, which is
//! what proves them before the engine is compared with them.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::atomic::AtomicBool;

use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::pow::CompactTarget;
use bitcoin::transaction::Version as TxVersion;
use bitcoin::{
    Amount, Block, BlockHash, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxMerkleNode,
    TxOut, Witness,
};
use codec::primitives::Height;
use codec::records::addr_dict::AddrDictKey;
use codec::records::edges::{BigEdgeTxKey, EdgeKey, decode_count};
use codec::traits::Decode;
use heed::types::Bytes;
use heed::{CommitOrAbort, Env};
use index::addr_dict::AddrDictDb;
use index::blocks::BlocksDb;
use index::flags::FlagsDb;
use index::links::LinksDb;
use index::rollups::RollupsDb;
use index::threads::ThreadsDb;
use index::utxo::UtxoDb;
use ingest::block_source::BlockSource;
use ingest::memory::Memory;
use ingest::rollback::{self, RollbackError};
use ingest::sync::Syncer;
use testkit::chain::{Expected, Seen, Step, generate};

struct Source<'a>(std::slice::Iter<'a, Block>);

impl BlockSource for Source<'_> {
    type Error = Infallible;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        Ok(self.0.next().cloned())
    }
}

/// Indexes what of `chain` is not indexed yet, the way the sync does.
fn sync(main: &Env, utxo: &Env, chain: &[Block], batch_txs: usize) {
    let syncer = Syncer::open(main, utxo, Memory::default()).unwrap();
    let hashes: Vec<BlockHash> = chain.iter().map(Block::block_hash).collect();
    let missing = syncer.missing(&hashes).unwrap().len();
    let mut source = Source(chain[chain.len() - missing..].iter());

    syncer
        .run(&mut source, batch_txs, &AtomicBool::new(false), |_, _| {})
        .unwrap();
}

/// Every row of a table of the index, by name.
fn table(env: &Env, name: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let wtxn = env.write_txn().unwrap();
    let db = env
        .create_databases_and_commit(wtxn, |opener, wtxn| {
            opener
                .create_database::<Bytes, Bytes>(wtxn, Some(name))
                .map(CommitOrAbort::<_, ()>::Commit)
        })
        .unwrap()
        .unwrap_commit();

    let rtxn = env.read_txn().unwrap();
    db.iter(&rtxn)
        .unwrap()
        .map(|entry| entry.map(|(key, value)| (key.to_vec(), value.to_vec())))
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Panics unless the links counted per day are what `expected` says, up to
/// the block `mark`.
fn check_edges(main: &Env, expected: &Expected, mark: Option<u32>) {
    let counts: BTreeMap<_, _> = table(main, index::edges::DB_NAME)
        .iter()
        .map(|(key, value)| {
            let key = EdgeKey::decode(key).unwrap();
            let count = decode_count(value).unwrap();
            ((key.day.0, key.from.0, key.to.0), count)
        })
        .collect();
    let big: BTreeSet<_> = table(main, index::edges::BIG_DB_NAME)
        .iter()
        .map(|(key, _)| {
            let key = BigEdgeTxKey::decode(key).unwrap();
            (key.day.0, key.tx.height.0, key.tx.tx_index.0)
        })
        .collect();
    let wanted = mark.map_or_else(Default::default, |mark| expected.edges(mark));
    assert_eq!(counts, wanted.counts, "links per day");
    assert_eq!(big, wanted.big, "big transactions");
}

/// Panics unless every row of the index is what `expected` says.
fn check(main: &Env, utxo: &Env, expected: &Expected) {
    let blocks_db = BlocksDb::open(main).unwrap();
    let links_db = LinksDb::open(main).unwrap();
    let threads_db = ThreadsDb::open(main).unwrap();
    let addr_dict = AddrDictDb::open(main).unwrap();
    let rollups_db = RollupsDb::open(main).unwrap();
    let flags_db = FlagsDb::open(main).unwrap();
    let utxo_db = UtxoDb::open(utxo).unwrap();
    let rtxn = main.read_txn().unwrap();

    let blocks: Vec<_> = blocks_db
        .entries(&rtxn)
        .unwrap()
        .map(Result::unwrap)
        .map(|(key, value)| {
            let row = (value.hash, value.header_time, value.first_addr_id.0);
            (key.height.0, row)
        })
        .collect();
    let wanted: Vec<_> = (0..)
        .zip(&expected.blocks)
        .map(|(height, block)| {
            let row = (block.hash, block.header_time, block.first_addr_id);
            (height, row)
        })
        .collect();
    assert_eq!(blocks, wanted, "blocks");

    let links: Vec<_> = links_db
        .entries(&rtxn)
        .unwrap()
        .map(Result::unwrap)
        .map(|(key, value)| ((key.height.0, key.tx_index.0), value))
        .collect();
    let wanted: Vec<_> = (0..)
        .zip(&expected.blocks)
        .flat_map(|(height, block)| {
            (0..)
                .zip(&block.links)
                .map(move |(tx_index, row)| ((height, tx_index), row.clone()))
        })
        .collect();
    assert_eq!(links, wanted, "links");

    assert_eq!(
        addr_dict.len(&rtxn).unwrap(),
        expected.addresses.len() as u64,
        "addresses"
    );
    for (addr_id, &script_hash) in (0..).zip(&expected.addresses) {
        let found = addr_dict.get(&rtxn, &AddrDictKey { script_hash }).unwrap();
        assert_eq!(found.map(|value| value.addr_id.0), Some(addr_id), "address");
    }

    let history: BTreeMap<_, _> = threads_db
        .entries(&rtxn)
        .unwrap()
        .map(Result::unwrap)
        .map(|(key, value)| {
            let key = (key.addr_id.0, key.height.0, key.tx_index.0);
            (key, value.balance)
        })
        .collect();
    assert_eq!(history, expected.history, "history and balances");

    let utxo_txn = utxo.read_txn().unwrap();
    let coins: BTreeMap<_, _> = utxo_db
        .coins(&utxo_txn)
        .unwrap()
        .map(Result::unwrap)
        .map(|(key, value)| ((key.txid, key.vout), (value.addr_id.0, value.amount)))
        .collect();
    assert_eq!(coins, expected.coins, "coins");

    // A rollback keeps what was counted while the tip was higher.
    let mark = rollups_db.mark(&rtxn).unwrap().map(|mark| mark.height.0);
    assert!(
        mark >= expected.closed(),
        "the rollup mark {mark:?} is behind {:?}",
        expected.closed()
    );
    let rollups: BTreeMap<_, _> = rollups_db
        .entries(&rtxn)
        .unwrap()
        .map(Result::unwrap)
        .map(|(key, value)| {
            let key = (key.day.0, key.addr_id.0);
            (key, (value.as_input, value.as_output))
        })
        .collect();
    let miners: BTreeSet<_> = flags_db
        .entries(&rtxn)
        .unwrap()
        .map(|row| row.unwrap().0.0)
        .collect();
    assert_eq!(
        rollups,
        mark.map_or_else(BTreeMap::new, |mark| expected.rollups(mark)),
        "day rollups"
    );
    assert_eq!(
        miners,
        mark.map_or_else(BTreeSet::new, |mark| expected.miners(mark)),
        "miners"
    );
    drop(rtxn);
    check_edges(main, expected, mark);
}

/// Runs one seed through the index and returns what came up.
fn run(seed: u64) -> Seen {
    let (steps, came_up) = generate(seed);
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let main = index::open_env(dirs[0].path()).unwrap();
    let utxo = index::utxo::open_env(dirs[1].path()).unwrap();
    // Saves of one seed are tiny, of another large.
    let batch_txs = [1, 20, 500][usize::try_from(seed % 3).unwrap()];
    let mut chain = Vec::new();

    for step in steps {
        match step {
            Step::Block(block) => chain.push(block),
            Step::Reorg(depth) => {
                sync(&main, &utxo, &chain, batch_txs);
                check(&main, &utxo, &Expected::of(&chain));

                chain.truncate(chain.len() - depth);
                let last = Height(u32::try_from(chain.len() - 1).unwrap());
                rollback::roll_back(&main, &utxo, last).unwrap();
                check(&main, &utxo, &Expected::of(&chain));
            }
            Step::Refused(depth) => {
                sync(&main, &utxo, &chain, batch_txs);
                let last = Height(u32::try_from(chain.len() - 1 - depth).unwrap());
                let refused = rollback::roll_back(&main, &utxo, last);
                assert!(
                    matches!(refused, Err(RollbackError::TooDeep { .. })),
                    "{depth} blocks: {refused:?}"
                );
                check(&main, &utxo, &Expected::of(&chain));
            }
        }
    }
    sync(&main, &utxo, &chain, batch_txs);
    check(&main, &utxo, &Expected::of(&chain));

    came_up
}

#[test]
fn the_expected_answers_are_those_of_the_lmdb_index() {
    let mut total = Seen::default();
    for seed in 0..6 {
        let seen = run(seed);
        total.repeated_coinbases += seen.repeated_coinbases;
        total.spends_in_the_same_block += seen.spends_in_the_same_block;
        total.change_to_an_input_address += seen.change_to_an_input_address;
        total.an_address_paid_twice += seen.an_address_paid_twice;
        total.op_returns += seen.op_returns;
        total.zero_values += seen.zero_values;
        total.mined_again += seen.mined_again;
        total.reorgs_in_a_row += seen.reorgs_in_a_row;
        total.refused_reorgs += seen.refused_reorgs;
    }

    // A chain that lacks one of the hard cases would prove nothing about it.
    assert!(total.repeated_coinbases > 10, "{total:?}");
    assert!(total.spends_in_the_same_block > 100, "{total:?}");
    assert!(total.change_to_an_input_address > 100, "{total:?}");
    assert!(total.an_address_paid_twice > 100, "{total:?}");
    assert!(total.op_returns > 100, "{total:?}");
    assert!(total.zero_values > 100, "{total:?}");
    assert!(total.mined_again > 10, "{total:?}");
    assert!(total.reorgs_in_a_row > 5, "{total:?}");
    assert_eq!(total.refused_reorgs, 6, "{total:?}");
}

/// A block of `txs` on `prev`, `time` seconds after 1970.
fn block(prev: BlockHash, time: u32, txdata: Vec<Transaction>) -> Block {
    let txids: Vec<u8> = txdata
        .iter()
        .flat_map(|tx| tx.compute_txid().to_byte_array())
        .collect();

    Block {
        header: Header {
            version: Version::ONE,
            prev_blockhash: prev,
            merkle_root: TxMerkleNode::hash(&txids),
            time,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        },
        txdata,
    }
}

/// A transaction that spends `inputs` and pays the addresses `to`.
fn transaction(inputs: Vec<OutPoint>, to: std::ops::Range<u32>) -> Transaction {
    Transaction {
        version: TxVersion::TWO,
        lock_time: LockTime::ZERO,
        input: inputs
            .into_iter()
            .map(|previous_output| TxIn {
                previous_output,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            })
            .collect(),
        output: to
            .map(|address| TxOut {
                value: Amount::from_sat(1),
                script_pubkey: ScriptBuf::from_bytes(address.to_be_bytes().to_vec()),
            })
            .collect(),
    }
}

/// The random chains have no transaction with more links than are counted.
#[test]
fn a_big_transaction_is_listed_as_the_lmdb_index_lists_it() {
    let coinbase = |height: u32, to| {
        let mut tx = transaction(vec![OutPoint::null()], to);
        tx.input[0].script_sig = ScriptBuf::from_bytes(height.to_be_bytes().to_vec());
        tx
    };
    let first = block(BlockHash::all_zeros(), 86_400, vec![coinbase(0, 0..101)]);
    let paid = first.txdata[0].compute_txid();
    // 101 inputs and 100 outputs of other addresses: 10,100 links. And one
    // of 2 links beside it.
    let spent = (0..101).map(|vout| OutPoint { txid: paid, vout }).collect();
    let big = transaction(spent, 1_000..1_100);
    let change = OutPoint {
        txid: big.compute_txid(),
        vout: 0,
    };
    let small = transaction(vec![change], 2_000..2_002);
    let mut chain = vec![first];
    chain.push(block(
        chain[0].block_hash(),
        86_400,
        vec![coinbase(1, 0..1), big, small],
    ));
    // The next day, far enough on that the first is out of reach.
    for height in 2..104 {
        let prev = chain[chain.len() - 1].block_hash();
        chain.push(block(prev, 2 * 86_400, vec![coinbase(height, 0..1)]));
    }

    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let main = index::open_env(dirs[0].path()).unwrap();
    let utxo = index::utxo::open_env(dirs[1].path()).unwrap();
    sync(&main, &utxo, &chain, 500);

    let expected = Expected::of(&chain);
    let wanted = expected.edges(1);
    assert_eq!((wanted.big.len(), wanted.counts.len()), (1, 2));
    assert_eq!(expected.closed(), Some(1));
    check(&main, &utxo, &expected);
}
