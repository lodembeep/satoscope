//! The index is the same bytes however it was built (#30).
//!
//! One build runs in this process, in one go, with the defaults and every
//! core. The other runs in child processes with one thread for the
//! parallel work, one block in each queue, saves of a few transactions, a
//! tiny address cache, a crash between the two commits of a save, a reorg,
//! stops at several heights, and the day rollups, tags and edges deleted
//! and caught up again, killed part way. Both are grouped once at the same
//! tip, and every table of both environments must hash the same.

mod common;

use std::collections::HashSet;
use std::convert::Infallible;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use bitcoin::{Block, BlockHash, OutPoint, Transaction, Txid};
use codec::primitives::Height;
use common::{
    assert_coins_equal_balances, assert_rollups_match_links, block, coinbase, script, tx,
};
use heed::types::Bytes;
use heed::{CommitOrAbort, Env};
use index::digest::{self, TableDigest};
use ingest::block_source::BlockSource;
use ingest::clusters::{Regrouped, regroup};
use ingest::coinjoin::DEFAULT_COINJOIN_MIN;
use ingest::memory::Memory;
use ingest::rollback;
use ingest::sync::Syncer;

/// Blocks in the chain.
const LEN: u32 = 600;

/// Blocks of the branch that the reorg replaces.
const SIDE: u32 = 40;

/// Memory for the grouping.
const LIMIT: u64 = 1 << 30;

const CHILD_DIR: &str = "SATOSCOPE_TEST_DETERMINISM_DIR";
const CHILD_STEP: &str = "SATOSCOPE_TEST_DETERMINISM_STEP";

/// The tables the sweep writes, which the catch-up makes again.
const DERIVED: [&str; 4] = ["day_rollups", "addr_flags", "day_edges", "big_edge_txs"];

struct SliceSource<'a>(std::slice::Iter<'a, Block>);

impl BlockSource for SliceSource<'_> {
    type Error = Infallible;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        Ok(self.0.next().cloned())
    }
}

/// An hour between blocks, so the chain spans weeks, and every seventh
/// block two hours back in time.
fn chain() -> Vec<Block> {
    let mut blocks = common::random_chain(LEN, 11);
    for (height, block) in (0..).zip(&mut blocks) {
        let mut time = 1_231_006_505 + height * 3_600;
        if height % 7 == 6 {
            time -= 7_200;
        }
        block.header.time = time;
    }
    blocks
}

/// The blocks the reorg replaces: at each height of the real chain's
/// blocks, the transactions that spend coins made before the fork, kept to
/// those coins and paying new scripts. The branch reuses the address ids
/// and spends the coins that the real blocks then take, so a rollback that
/// leaves an address or loses a spent coin changes a table.
fn side_branch(blocks: &[Block]) -> Vec<Block> {
    let fork = (LEN - SIDE - 40) as usize;
    let before: HashSet<Txid> = blocks[..fork]
        .iter()
        .flat_map(|block| block.txdata.iter().map(Transaction::compute_txid))
        .collect();
    (fork..fork + SIDE as usize)
        .map(|height| {
            let real = &blocks[height];
            let mut txs = vec![coinbase(u32::try_from(height).unwrap() + 1_000_000)];
            for (index, spend) in real.txdata.iter().skip(1).enumerate() {
                let inputs: Vec<OutPoint> = spend
                    .input
                    .iter()
                    .map(|input| input.previous_output)
                    .filter(|coin| before.contains(&coin.txid))
                    .collect();
                if !inputs.is_empty() {
                    let new = [
                        b's',
                        u8::try_from(height % 251).unwrap(),
                        u8::try_from(index).unwrap(),
                    ];
                    txs.push(tx(&inputs, vec![script(&new)]));
                }
            }
            let mut side = block(txs);
            side.header.time = real.header.time + 60;
            side
        })
        .collect()
}

fn open(dir: &Path) -> (Env, Env) {
    let (main, utxo) = (dir.join("main"), dir.join("utxo"));
    fs::create_dir_all(&main).unwrap();
    fs::create_dir_all(&utxo).unwrap();
    (
        index::open_env(main).unwrap(),
        index::utxo::open_env(utxo).unwrap(),
    )
}

/// The defaults, with transactions of more than 4 links kept as big ones,
/// so that `big_edge_txs` has rows. Both builds use it: the bound decides
/// which table a transaction's links go to.
fn edges() -> Memory {
    Memory::default().with_edge_bound(4)
}

/// The memory of the child builds: one block in each queue, saves of a few
/// blocks, an address cache of a few scripts and a catch-up of a few
/// transactions per commit.
fn tiny() -> Memory {
    edges()
        .with_queue_bytes(0)
        .with_save_bytes(2_000)
        .with_cache_generation(4)
        .with_catch_up_txs(5)
}

/// Indexes `blocks` on top of what is there, stopping after the first save
/// that reaches each of `stops` and starting again.
fn sync(main: &Env, utxo: &Env, blocks: &[Block], memory: Memory, batch: usize, stops: &[u32]) {
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
    let mut stops = stops.iter().copied().peekable();
    loop {
        let syncer = Syncer::open(main, utxo, memory).unwrap();
        let start = blocks.len() - syncer.missing(&hashes).unwrap().len();
        if start == blocks.len() {
            return;
        }
        let stop = AtomicBool::new(false);
        let next = stops.next();
        let mut source = SliceSource(blocks[start..].iter());
        syncer
            .run(&mut source, batch, &stop, |height, _| {
                if next.is_some_and(|at| height.0 >= at) {
                    stop.store(true, Ordering::Relaxed);
                }
            })
            .unwrap();
    }
}

/// The index's tip and the UTXO map's height.
fn heights(main: &Env, utxo: &Env) -> (u32, u32) {
    let tip = index::blocks::BlocksDb::open(main)
        .unwrap()
        .last(&main.read_txn().unwrap())
        .unwrap()
        .map_or(0, |(key, _)| key.height.0);
    let coins = index::utxo::UtxoDb::open(utxo)
        .unwrap()
        .height(&utxo.read_txn().unwrap())
        .unwrap()
        .map_or(0, |height| height.0);
    (tip, coins)
}

/// Every table of both environments.
fn digests(main: &Env, utxo: &Env) -> Vec<TableDigest> {
    let mut tables = digest::tables(main).unwrap();
    assert_eq!(tables.len(), index::TABLES as usize, "every table is made");
    tables.extend(digest::tables(utxo).unwrap());
    tables
}

/// Empties the tables the sweep writes and its mark, as if the index were
/// made before them.
fn delete_derived(main: &Env) {
    let open = |name: &str| {
        main.create_databases_and_commit(main.write_txn().unwrap(), |opener, wtxn| {
            opener
                .create_database::<Bytes, Bytes>(wtxn, Some(name))
                .map(CommitOrAbort::<_, ()>::Commit)
        })
        .unwrap()
        .unwrap_commit()
    };
    let derived = DERIVED.map(open);
    let metadata = open("metadata");

    let mut wtxn = main.write_txn().unwrap();
    for db in derived {
        db.clear(&mut wtxn).unwrap();
    }
    metadata.delete(&mut wtxn, b"rollups_through").unwrap();
    metadata.delete(&mut wtxn, b"derived_version").unwrap();
    wtxn.commit().unwrap();
}

/// A step of the child build, run in a process of its own.
#[test]
fn determinism_child() {
    let (Some(dir), Ok(step)) = (std::env::var_os(CHILD_DIR), std::env::var(CHILD_STEP)) else {
        return;
    };
    let (main, utxo) = open(Path::new(&dir));
    let blocks = chain();
    let before_side = (LEN - SIDE - 40) as usize;
    match step.as_str() {
        // Dies between the two commits of the save that reaches block 150.
        "crash" => {
            let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
            let syncer = Syncer::open(&main, &utxo, tiny())
                .unwrap()
                .abort_after_index_commit(150);
            let start = blocks.len() - syncer.missing(&hashes).unwrap().len();
            let mut source = SliceSource(blocks[start..].iter());
            let never = AtomicBool::new(false);
            syncer.run(&mut source, 3, &never, |_, _| {}).unwrap();
            panic!("the save reaching 150 did not abort");
        }
        // Resumes, takes a branch, rolls it back and indexes the chain.
        "reorg" => {
            sync(&main, &utxo, &blocks[..before_side], tiny(), 3, &[200, 260]);
            let mut branch = blocks[..before_side].to_vec();
            let side = side_branch(&blocks);
            let spends: usize = side.iter().map(|side| side.txdata.len() - 1).sum();
            assert!(
                spends > 20,
                "the branch spends coins from before it: {spends}"
            );
            branch.extend(side);
            sync(&main, &utxo, &branch, tiny(), 3, &[]);
            rollback::roll_back(
                &main,
                &utxo,
                Height(u32::try_from(before_side).unwrap() - 1),
            )
            .unwrap();
            sync(&main, &utxo, &blocks, tiny(), 3, &[530, 570]);
        }
        "delete" => delete_derived(&main),
        // Opening the index catches up on what was deleted.
        "catch-up" => drop(Syncer::open(&main, &utxo, tiny()).unwrap()),
        // Dies after a few rounds of the catch-up, each a few days.
        task if task.starts_with("catch-up ") => {
            let rounds = task["catch-up ".len()..].parse().unwrap();
            drop(Syncer::open(&main, &utxo, tiny().abort_after_catch_up(rounds)).unwrap());
        }
        "group" => assert!(matches!(
            regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap(),
            Regrouped::New(..)
        )),
        other => panic!("unknown step {other}"),
    }
}

/// Runs `step` of the child build in `dir`, with one thread for the
/// parallel work, and tells whether it ended well.
fn child(dir: &Path, step: &str) -> std::process::Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "determinism_child", "--nocapture"])
        .env(CHILD_DIR, dir)
        .env(CHILD_STEP, step)
        .env("RAYON_NUM_THREADS", "1")
        .spawn()
        .unwrap()
}

fn run_child(dir: &Path, step: &str) -> bool {
    child(dir, step).wait().unwrap().success()
}

#[test]
fn an_index_is_the_same_bytes_however_it_is_built() {
    if std::env::var_os(CHILD_DIR).is_some() {
        return;
    }
    let blocks = chain();

    // In one go, with the defaults, checked against brute force.
    let plain = tempfile::tempdir().unwrap();
    let (main, utxo) = open(plain.path());
    sync(&main, &utxo, &blocks, edges(), usize::MAX, &[]);
    assert_rollups_match_links(&main);
    assert_coins_equal_balances(&main, &utxo);
    assert!(matches!(
        regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap(),
        Regrouped::New(..)
    ));
    let expected = digests(&main, &utxo);
    let empty: Vec<&str> = expected
        .iter()
        .filter(|table| table.rows == 0)
        .map(|table| table.name.as_str())
        .collect();
    assert_eq!(empty, Vec::<&str>::new(), "every table has rows");
    drop((main, utxo));

    // In pieces.
    let pieces = tempfile::tempdir().unwrap();
    assert!(
        !run_child(pieces.path(), "crash"),
        "the crash step must die"
    );
    let (main, utxo) = open(pieces.path());
    let (tip, coins) = heights(&main, &utxo);
    assert!(
        tip >= 150 && coins < tip,
        "died between the commits: {tip}, {coins}"
    );
    drop((main, utxo));
    assert!(run_child(pieces.path(), "reorg"));
    assert!(run_child(pieces.path(), "delete"));
    let (main, utxo) = open(pieces.path());
    let emptied: Vec<u64> = digests(&main, &utxo)
        .into_iter()
        .filter(|table| DERIVED.contains(&table.name.as_str()))
        .map(|table| table.rows)
        .collect();
    assert_eq!(emptied, [0; 4]);
    drop((main, utxo));
    // Stopped part way through the catch-up a few times, each resuming
    // where the last stopped. One stop at least leaves some days counted
    // but not all.
    let full = |tables: &[TableDigest]| {
        tables
            .iter()
            .find(|table| table.name == "day_rollups")
            .unwrap()
            .rows
    };
    let all_days = full(&expected);
    let mut part_way = 0;
    for rounds in [1, 3, 8] {
        run_child(pieces.path(), &format!("catch-up {rounds}"));
        let (main, utxo) = open(pieces.path());
        let days = full(&digests(&main, &utxo));
        drop((main, utxo));
        if days > 0 && days < all_days {
            part_way += 1;
        }
    }
    assert!(part_way > 0, "no stop left the catch-up part way");
    assert!(run_child(pieces.path(), "catch-up"));
    assert!(run_child(pieces.path(), "group"));

    let (main, utxo) = open(pieces.path());
    let built = digests(&main, &utxo);
    let names = |tables: &[TableDigest]| tables.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(&built), names(&expected));
    for (built, expected) in built.iter().zip(&expected) {
        assert_eq!(built, expected, "table {}", expected.name);
    }
    assert_eq!(digest::all(&built), digest::all(&expected));
}
