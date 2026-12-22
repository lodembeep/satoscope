//! The expected answers of the test chains against the LMDB index, which is
//! what proves them before the engine is compared with them.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::atomic::AtomicBool;

use bitcoin::{Block, BlockHash};
use codec::primitives::Height;
use codec::records::addr_dict::AddrDictKey;
use heed::Env;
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
