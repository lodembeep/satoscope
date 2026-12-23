mod common;

use std::convert::Infallible;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::Duration;

use bitcoin::{Block, BlockHash};
use codec::primitives::Height;
use common::{
    assert_coins_equal_balances, assert_rollups_are_complete, assert_rollups_match_links, block,
    coinbase, op_return, outpoint, rollup_rows, script, tx, tx_paying,
};
use heed::types::Bytes;
use heed::{CommitOrAbort, Env};
use index::blocks::BlocksDb;
use index::utxo::UtxoDb;
use index::utxo_cache::UtxoCache;
use ingest::block_source::BlockSource;
use ingest::indexer::{Indexer, IndexerError};
use ingest::memory::{Memory, save_price};
use ingest::prepare::PreparedBlock;
use ingest::rollback;
use ingest::sync::{ResumeError, SyncError, Syncer};

const CHILD_DIR: &str = "SATOSCOPE_TEST_SYNC_DIR";
const COMMIT_LINE: &str = "committed height ";

struct SliceSource<'a>(std::slice::Iter<'a, Block>);

impl BlockSource for SliceSource<'_> {
    type Error = Infallible;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        Ok(self.0.next().cloned())
    }
}

/// Each block pays a new address and one of a few old ones. A later block
/// spends one of the coins, and the same block spends the other half the
/// time.
fn chain(len: u32) -> Vec<Block> {
    fork(&[], len, 0)
}

/// `chain` continued from `prefix` up to `len` blocks, with coinbases that
/// differ by `salt`. The new blocks spend some of the coins that the blocks
/// of another branch from the same prefix also spend.
fn fork(prefix: &[Block], len: u32, salt: u32) -> Vec<Block> {
    let mut blocks: Vec<Block> = prefix.to_vec();
    let start = u32::try_from(prefix.len()).unwrap();

    for height in start..len {
        let mut txs = vec![coinbase(height + salt)];

        if let Some(previous) = blocks.last() {
            // The amounts differ, so that a balance off by one coin shows.
            let pay = tx_paying(
                &[outpoint(&previous.txdata[0], 1)],
                vec![
                    (script(&height.to_be_bytes()), u64::from(height) * 3 + 1),
                    (op_return(), 5),
                    (script(&[u8::try_from(height % 7).unwrap()]), 1_000),
                ],
            );

            if height % 2 == 0 {
                txs.push(pay.clone());
                txs.push(tx(&[outpoint(&pay, 0)], vec![script(b"shop")]));
            } else {
                txs.push(pay);
            }

            if let Some(older) = blocks
                .len()
                .checked_sub(9)
                .and_then(|i| blocks[i].txdata.get(1))
            {
                txs.push(tx(&[outpoint(older, 2)], vec![script(b"old")]));
            }
        }

        let mut block = block(txs);
        block.header.time = time(height);
        blocks.push(block);
    }

    blocks
}

/// About four blocks a day from the genesis time. Every fifth block goes
/// back in time, and four days have no block after height 150.
fn time(height: u32) -> u32 {
    let mut time = 1_231_006_505 + height * 20_000;
    if height % 5 == 4 {
        time -= 30_000;
    }
    if height >= 150 {
        time += 5 * 86_400;
    }
    time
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

/// Syncs `blocks` into `dir`, resuming from whatever is there. Returns the
/// height of every commit.
fn sync(dir: &Path, blocks: &[Block], batch_txs: usize) -> Vec<u32> {
    let stop = AtomicBool::new(false);
    sync_until(dir, blocks, batch_txs, &stop, |_| {})
}

fn sync_until(
    dir: &Path,
    blocks: &[Block],
    batch_txs: usize,
    stop: &AtomicBool,
    on_commit: impl FnMut(Height),
) -> Vec<u32> {
    sync_with(dir, blocks, batch_txs, stop, Memory::default(), on_commit)
}

fn sync_with(
    dir: &Path,
    blocks: &[Block],
    batch_txs: usize,
    stop: &AtomicBool,
    memory: Memory,
    mut on_commit: impl FnMut(Height),
) -> Vec<u32> {
    let (main, utxo) = open(dir);
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();

    let syncer = Syncer::open(&main, &utxo, memory).unwrap();
    let start = blocks.len() - syncer.missing(&hashes).unwrap().len();
    let mut source = SliceSource(blocks[start..].iter());

    let mut commits = Vec::new();
    syncer
        .run(&mut source, batch_txs, stop, |height, _| {
            commits.push(height.0);
            assert_rollups_are_complete(&main);
            // While blocks are only replayed into the UTXO map after a
            // crash, the index is ahead of it.
            if index_tip(&main) == height.0 {
                assert_coins_equal_balances(&main, &utxo);
            }
            on_commit(height);
        })
        .unwrap();

    commits
}

fn index_tip(main: &Env) -> u32 {
    let rtxn = main.read_txn().unwrap();
    BlocksDb::open(main)
        .unwrap()
        .last(&rtxn)
        .unwrap()
        .map_or(0, |(key, _)| key.height.0)
}

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

fn table(env: &Env, name: &str) -> Rows {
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

/// The tables the rollup sweep writes, which can be empty on short chains
/// and depend on the highest tip reached.
const DERIVED: [&str; 4] = ["day_rollups", "addr_flags", "day_edges", "big_edge_txs"];

/// Every row of every table of both environments.
fn rows(dir: &Path) -> Vec<(&'static str, Rows)> {
    let rows = all_rows(dir);

    // Short chains have no day that is old enough for the rollups yet.
    assert!(
        rows.iter()
            .all(|(name, rows)| !rows.is_empty() || DERIVED.contains(name))
    );
    rows
}

/// [`rows`], some of which may be empty.
fn all_rows(dir: &Path) -> Vec<(&'static str, Rows)> {
    let (main, utxo) = open(dir);

    let mut rows: Vec<_> = [
        "blocks",
        "addr_dict",
        "links",
        "threads",
        "undo",
        "day_rollups",
        "addr_flags",
        "day_edges",
        "big_edge_txs",
        "metadata",
    ]
    .map(|name| (name, table(&main, name)))
    .into();
    rows.extend(["utxo", "state"].map(|name| (name, table(&utxo, name))));
    rows
}

/// Rows of an uninterrupted run in a single batch.
fn clean_rows(blocks: &[Block]) -> Vec<(&'static str, Rows)> {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(sync(dir.path(), blocks, usize::MAX).len(), 1);
    rows(dir.path())
}

#[test]
fn batch_size_and_restarts_do_not_change_the_rows() {
    let blocks = chain(40);
    let dir = tempfile::tempdir().unwrap();

    assert_eq!(sync(dir.path(), &blocks[..1], 1), [0]);
    assert!(sync(dir.path(), &blocks[..25], 10).len() > 2);
    assert!(sync(dir.path(), &blocks[..25], 10).is_empty(), "up to date");
    sync(dir.path(), &blocks, 1);

    assert_eq!(rows(dir.path()), clean_rows(&blocks));
}

#[test]
fn the_lookups_ahead_of_the_writer_change_no_row() {
    let blocks = chain(40);
    let dir = tempfile::tempdir().unwrap();

    // The indexer alone, without the syncer's lookups ahead of it.
    {
        let (main, utxo_env) = open(dir.path());
        let utxo = UtxoDb::open(&utxo_env).unwrap();
        let mut indexer = Indexer::open(&main, UtxoCache::new(utxo), Memory::default()).unwrap();
        let mut wtxn = main.write_txn().unwrap();
        let mut utxo_wtxn = utxo_env.write_txn().unwrap();
        for (height, block) in (0..).zip(&blocks) {
            let block = PreparedBlock::new(block);
            indexer
                .index_block(&block, Height(height), &mut wtxn, &utxo_wtxn)
                .unwrap();
        }
        indexer.flush(&mut wtxn, &mut utxo_wtxn).unwrap();
        utxo.set_height(&mut utxo_wtxn, Height(39)).unwrap();
        wtxn.commit().unwrap();
        utxo_wtxn.commit().unwrap();
    }

    assert_eq!(rows(dir.path()), clean_rows(&blocks));
}

#[test]
fn the_writer_tells_which_block_it_is_on() {
    let blocks = chain(10);
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    let syncer = Syncer::open(&main, &utxo, Memory::default()).unwrap();
    let writing = syncer.writing();
    let stop = AtomicBool::new(false);

    let mut seen = Vec::new();
    syncer
        .run(&mut SliceSource(blocks.iter()), 1, &stop, |height, _| {
            let now = writing.now();
            assert!(!now.saving, "the save is over");
            seen.push((height.0, now.height, now.done == now.txs));
        })
        .unwrap();

    let expected: Vec<_> = (0..10).map(|height| (height, height, true)).collect();
    assert_eq!(seen, expected);
    assert_eq!(
        writing.now().txs,
        u32::try_from(blocks[9].txdata.len()).unwrap()
    );
}

#[test]
fn stop_commits_the_blocks_done_so_far() {
    let blocks = chain(40);
    let dir = tempfile::tempdir().unwrap();
    let stop = AtomicBool::new(false);

    let commits = sync_until(dir.path(), &blocks, 10, &stop, |_| {
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(commits.len(), 1);
    assert_eq!(
        rows(dir.path()),
        clean_rows(&blocks[..=commits[0] as usize])
    );

    sync(dir.path(), &blocks, 10);
    assert_eq!(rows(dir.path()), clean_rows(&blocks));
}

#[test]
fn a_source_that_fails_after_stop_is_not_an_error() {
    let blocks = chain(40);
    let dir = tempfile::tempdir().unwrap();

    {
        let (main, utxo) = open(dir.path());
        let stop = AtomicBool::new(false);
        let mut source = CutSource(blocks[..25].iter(), &stop);
        Syncer::open(&main, &utxo, Memory::default())
            .unwrap()
            .run(&mut source, usize::MAX, &stop, |_, _| {})
            .unwrap();
    }

    sync(dir.path(), &blocks, 10);
    assert_eq!(rows(dir.path()), clean_rows(&blocks));
}

#[test]
fn a_crash_between_the_two_commits_is_repaired() {
    let blocks = chain(40);

    // The UTXO map one batch behind, and with nothing committed at all.
    for committed in [0, 20] {
        let dir = tempfile::tempdir().unwrap();
        let utxo = dir.path().join("utxo");
        let saved = dir.path().join("saved");

        // Putting the UTXO map of an earlier run next to the finished index
        // is what a crash between the two commits leaves behind.
        sync(dir.path(), &blocks[..committed], usize::MAX);
        fs::create_dir(&saved).unwrap();
        fs::copy(utxo.join("data.mdb"), saved.join("data.mdb")).unwrap();
        sync(dir.path(), &blocks[..30], usize::MAX);
        fs::remove_dir_all(&utxo).unwrap();
        fs::rename(&saved, &utxo).unwrap();

        sync(dir.path(), &blocks, 10);
        assert_eq!(rows(dir.path()), clean_rows(&blocks));
    }
}

/// Yields its blocks, then fails.
struct FailingSource<'a>(std::slice::Iter<'a, Block>);

impl BlockSource for FailingSource<'_> {
    type Error = std::io::Error;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        match self.0.next() {
            Some(block) => Ok(Some(block.clone())),
            None => Err(std::io::Error::other("connection lost")),
        }
    }
}

/// Yields its blocks, then sets the stop flag and fails, like a connection
/// cut by Ctrl+C.
struct CutSource<'a>(std::slice::Iter<'a, Block>, &'a AtomicBool);

impl BlockSource for CutSource<'_> {
    type Error = std::io::Error;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        if let Some(block) = self.0.next() {
            return Ok(Some(block.clone()));
        }

        self.1.store(true, Ordering::Relaxed);
        Err(std::io::Error::other("connection cut"))
    }
}

#[test]
fn a_crash_with_the_utxo_map_further_behind_than_the_undo_records_is_repaired() {
    let blocks = chain(160);
    // A fork above the height of the UTXO map, within the undo records.
    let other = fork(&blocks[..61], 170, 1000);

    for reorg in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let utxo = dir.path().join("utxo");
        let saved = dir.path().join("saved");

        // The UTXO map at height 19, the index at 149 in a single batch:
        // 130 blocks behind, more than the 100 undo records.
        sync(dir.path(), &blocks[..20], usize::MAX);
        fs::create_dir(&saved).unwrap();
        fs::copy(utxo.join("data.mdb"), saved.join("data.mdb")).unwrap();
        sync(dir.path(), &blocks[..150], usize::MAX);
        fs::remove_dir_all(&utxo).unwrap();
        fs::rename(&saved, &utxo).unwrap();

        if reorg {
            roll_back(dir.path(), 60);
            sync(dir.path(), &other, 10);
            assert_eq!(rows(dir.path()), clean_rows(&other));
        } else {
            sync(dir.path(), &blocks, 10);
            assert_eq!(rows(dir.path()), clean_rows(&blocks));
        }
    }
}

#[test]
fn errors_stop_every_stage_and_keep_the_commits() {
    let blocks = chain(200);
    let dir = tempfile::tempdir().unwrap();

    {
        let (main, utxo) = open(dir.path());
        let syncer = Syncer::open(&main, &utxo, Memory::default()).unwrap();
        let mut source = FailingSource(blocks[..150].iter());
        let result = syncer.run(&mut source, 10, &AtomicBool::new(false), |_, _| {});
        assert!(matches!(result, Err(SyncError::Source(_))));

        // A gap in the chain, with more blocks behind it than the queues hold.
        let syncer = Syncer::open(&main, &utxo, Memory::default()).unwrap();
        let mut source = SliceSource(blocks[160..].iter());
        let result = syncer.run(&mut source, 10, &AtomicBool::new(false), |_, _| {});
        assert!(matches!(
            result,
            Err(SyncError::Indexer(IndexerError::MissingCoin { .. }))
        ));
    }

    sync(dir.path(), &blocks, 10);
    assert_eq!(rows(dir.path()), clean_rows(&blocks));
}

#[test]
fn databases_that_do_not_fit_are_rejected() {
    let blocks = chain(10);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, usize::MAX);

    let (main, utxo) = open(dir.path());
    let mut hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
    let syncer = Syncer::open(&main, &utxo, Memory::default()).unwrap();

    assert_eq!(syncer.missing(&hashes).unwrap(), []);
    assert!(matches!(
        syncer.missing(&hashes[..9]),
        Err(ResumeError::TipNotOnChain { height: 9 })
    ));
    hashes[9] = hashes[8];
    assert!(matches!(
        syncer.missing(&hashes),
        Err(ResumeError::TipNotOnChain { height: 9 })
    ));

    // A finished UTXO map next to an empty index.
    let empty = tempfile::tempdir().unwrap();
    let empty = index::open_env(empty.path()).unwrap();
    assert!(matches!(
        Syncer::open(&empty, &utxo, Memory::default()),
        Err(ResumeError::UtxoAhead)
    ));
}

/// Every row but the undo records, which a rollback keeps from further back
/// than a run that never went higher.
/// [`rows`] but the ones that depend on how high the tip has been: the
/// undo records, and the day rollups with their mark in `metadata`, which
/// a rollback leaves as they were.
fn rows_but_undo(dir: &Path) -> Vec<(&'static str, Rows)> {
    rows(dir)
        .into_iter()
        .filter(|(name, _)| *name != "undo" && !DERIVED.contains(name))
        .map(|(name, rows)| {
            let rows = rows
                .into_iter()
                .filter(|(key, _)| name != "metadata" || key != b"rollups_through")
                .collect();
            (name, rows)
        })
        .collect()
}

type DayRows = Vec<(u32, u32, u32, u32)>;

/// The day rollups, their mark and the miner tags.
fn rollups(main: &Env) -> (DayRows, Rows, Rows) {
    let mark = table(main, "metadata")
        .into_iter()
        .filter(|(key, _)| key == b"rollups_through")
        .collect();
    let derived = ["addr_flags", "day_edges", "big_edge_txs"].map(|name| table(main, name));
    (rollup_rows(main), mark, derived.concat())
}

fn roll_back(dir: &Path, to: u32) {
    let (main, utxo) = open(dir);
    let before = rollups(&main);
    rollback::roll_back(&main, &utxo, Height(to)).unwrap();
    assert_eq!(
        rollups(&main),
        before,
        "a rollback leaves the day rollups and the miner tags"
    );
    assert_rollups_match_links(&main);
    // A UTXO map behind the index after a crash stays behind.
    let utxo_height = {
        let rtxn = utxo.read_txn().unwrap();
        UtxoDb::open(&utxo).unwrap().height(&rtxn).unwrap()
    };
    if utxo_height == Some(Height(index_tip(&main))) {
        assert_coins_equal_balances(&main, &utxo);
    }
}

#[test]
fn rolling_back_then_redoing_gives_the_same_rows() {
    // Longer than the undo records go back, so that old ones are dropped.
    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 10);

    roll_back(dir.path(), 220);
    let clean = tempfile::tempdir().unwrap();
    sync(clean.path(), &blocks[..221], usize::MAX);
    assert_eq!(rows_but_undo(dir.path()), rows_but_undo(clean.path()));

    sync(dir.path(), &blocks, 10);
    assert_eq!(rows(dir.path()), clean_rows(&blocks));
}

#[test]
fn a_rolled_back_branch_is_replaced_by_the_new_one() {
    let blocks = chain(40);
    // The new branch spends coins that the old one spent above the fork.
    let other = fork(&blocks[..31], 45, 1000);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 10);

    roll_back(dir.path(), 30);
    sync(dir.path(), &other, 10);
    assert_eq!(rows(dir.path()), clean_rows(&other));
}

#[test]
fn a_rollback_deeper_than_the_undo_records_changes_nothing() {
    let blocks = chain(150);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 10);
    let before = rows(dir.path());

    let (main, utxo) = open(dir.path());
    assert!(matches!(
        rollback::roll_back(&main, &utxo, Height(40)),
        Err(rollback::RollbackError::TooDeep { height: 49 })
    ));
    drop((main, utxo));
    assert_eq!(rows(dir.path()), before);
}

#[test]
fn a_crash_during_a_rollback_is_finished_on_open() {
    let blocks = chain(40);
    let other = fork(&blocks[..31], 45, 1000);

    // Stopped after step 1, after step 2, and before the UTXO map had the
    // last batch of the index.
    for case in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        sync(dir.path(), &blocks, 10);

        if case == 2 {
            // The UTXO map of a run that stopped at 35.
            let partial = tempfile::tempdir().unwrap();
            sync(partial.path(), &blocks[..36], usize::MAX);
            fs::copy(
                partial.path().join("utxo").join("data.mdb"),
                dir.path().join("utxo").join("data.mdb"),
            )
            .unwrap();
        }

        let (main, utxo) = open(dir.path());
        rollback::start(&main, &utxo, Height(30)).unwrap();
        if case == 1 {
            rollback::finish(&main, &utxo).unwrap();
            // Marked again, as if the crash came before the mark was
            // removed. Starting again changes nothing else.
            rollback::start(&main, &utxo, Height(30)).unwrap();
        }
        drop((main, utxo));

        sync(dir.path(), &other, 10);
        assert_eq!(rows(dir.path()), clean_rows(&other), "case {case}");
    }
}

/// Runs in the child process of the test below, and does nothing otherwise.
#[test]
fn killed_child() {
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let stop = AtomicBool::new(false);
        sync_until(Path::new(&dir), &chain(300), 5, &stop, |height| {
            println!("{COMMIT_LINE}{}", height.0);
        });
    }
}

#[test]
fn kill_dash_nine_at_any_point_resumes_cleanly() {
    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    let mut kills = 0;

    // Each child is killed after a few commits, while it works on the next
    // one, so every attempt gets further and the last one finishes.
    for attempt in 0.. {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "killed_child", "--nocapture"])
            .env(CHILD_DIR, dir.path())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();

        let wanted = 1 + attempt % 7;
        // Kept open until the kill, or the child would die of a broken pipe.
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let commits = lines
            .by_ref()
            .filter(|line| line.as_ref().unwrap().contains(COMMIT_LINE))
            .take(wanted)
            .count();

        if commits < wanted {
            assert!(child.wait().unwrap().success(), "the child failed");
            break;
        }

        // Spreads the kills over the work between two commits.
        sleep(Duration::from_micros(300 * (attempt as u64 % 5)));
        child.kill().unwrap();
        child.wait().unwrap();
        kills += 1;
    }

    let (main, utxo) = open(dir.path());
    let tip = BlocksDb::open(&main)
        .unwrap()
        .last(&main.read_txn().unwrap())
        .unwrap()
        .map(|(key, _)| key.height);
    let utxo_height = UtxoDb::open(&utxo)
        .unwrap()
        .height(&utxo.read_txn().unwrap())
        .unwrap();
    assert_eq!((tip, utxo_height), (Some(Height(299)), Some(Height(299))));
    drop((main, utxo));

    println!("killed {kills} times");
    assert!(kills > 10);
    assert_eq!(rows(dir.path()), clean_rows(&blocks));
}

#[test]
fn day_rollups_cover_the_old_days_and_skip_the_empty_ones() {
    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 50);

    let (main, _utxo) = open(dir.path());
    let rows = rollup_rows(&main);
    let days: std::collections::BTreeSet<u32> = rows.iter().map(|row| row.0).collect();
    let before_gap = (0..150).map(time).max().unwrap() / 86_400;
    let gap = (before_gap + 1..time(150) / 86_400).collect::<Vec<_>>();
    assert!(gap.len() >= 4, "the chain has days with no block");
    assert!(gap.iter().all(|day| !days.contains(day)));
    assert!(days.contains(&(time(150) / 86_400)), "days after the gap");
    assert_rollups_match_links(&main);
}

#[test]
fn an_index_without_day_rollups_gets_them_when_opened() {
    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, usize::MAX);
    let before = rows(dir.path());

    {
        let (main, _utxo) = open(dir.path());
        let (metadata, derived) = derived_tables(&main);
        let mut wtxn = main.write_txn().unwrap();
        for table in derived {
            table.clear(&mut wtxn).unwrap();
        }
        assert!(metadata.delete(&mut wtxn, b"rollups_through").unwrap());
        assert!(metadata.delete(&mut wtxn, b"derived_version").unwrap());
        wtxn.commit().unwrap();
        assert_eq!(rollup_rows(&main), []);
    }

    sync(dir.path(), &blocks, usize::MAX);
    assert_eq!(rows(dir.path()), before);
}

type Table<'env> = heed::Database<'env, Bytes, Bytes>;

/// `metadata` and the [`DERIVED`] tables, to change them by hand.
fn derived_tables(main: &Env) -> (Table<'_>, [Table<'_>; 4]) {
    main.create_databases_and_commit(main.write_txn().unwrap(), |opener, wtxn| {
        let metadata = opener.create_database::<Bytes, Bytes>(wtxn, Some("metadata"))?;
        let mut derived = Vec::new();
        for name in DERIVED {
            derived.push(opener.create_database::<Bytes, Bytes>(wtxn, Some(name))?);
        }
        let derived: [Table<'_>; 4] = derived.try_into().unwrap();
        Ok::<_, heed::Error>(CommitOrAbort::<_, ()>::Commit((metadata, derived)))
    })
    .unwrap()
    .unwrap_commit()
}

#[test]
fn an_index_with_day_rollups_from_another_version_is_refused_and_left_as_it_is() {
    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, usize::MAX);
    {
        // As the miner tags left it: a mark and no version.
        let (main, _utxo) = open(dir.path());
        let (metadata, _) = derived_tables(&main);
        let mut wtxn = main.write_txn().unwrap();
        assert!(metadata.delete(&mut wtxn, b"derived_version").unwrap());
        wtxn.commit().unwrap();
    }
    let before = all_rows(dir.path());

    let (main, utxo) = open(dir.path());
    assert!(matches!(
        Syncer::open(&main, &utxo, Memory::default()),
        Err(ResumeError::Outdated)
    ));
    drop((main, utxo));
    assert_eq!(all_rows(dir.path()), before);
}

#[test]
fn a_second_deep_rollback_is_refused_and_changes_nothing() {
    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 10);

    roll_back(dir.path(), 199);
    let before = all_rows(dir.path());
    let (main, utxo) = open(dir.path());
    assert!(matches!(
        rollback::roll_back(&main, &utxo, Height(150)),
        Err(rollback::RollbackError::TooDeep { height: 199 })
    ));
    drop((main, utxo));
    assert_eq!(all_rows(dir.path()), before);
}

#[test]
fn a_chain_that_grows_again_after_a_deep_rollback_can_reorg_again() {
    let blocks = chain(300);
    let other = fork(&blocks[..200], 320, 1000);
    let last = fork(&other[..230], 330, 2000);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 10);

    roll_back(dir.path(), 199);
    sync(dir.path(), &other, 10);
    roll_back(dir.path(), 229);
    sync(dir.path(), &last, 10);

    assert_eq!(rows(dir.path()), clean_rows(&last));
}

#[test]
fn a_rollback_below_the_day_rollups_is_refused() {
    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, usize::MAX);

    let (main, utxo) = open(dir.path());
    let mark = {
        let rtxn = main.read_txn().unwrap();
        index::rollups::RollupsDb::open(&main)
            .unwrap()
            .mark(&rtxn)
            .unwrap()
            .unwrap()
    };
    // Within the undo records, if the two limits ever stopped matching.
    let rollups = index::rollups::RollupsDb::open(&main).unwrap();
    let mut wtxn = main.write_txn().unwrap();
    rollups
        .set_mark(
            &mut wtxn,
            &codec::records::rollups::RollupMark {
                day: mark.day,
                height: Height(250),
            },
        )
        .unwrap();
    wtxn.commit().unwrap();

    for to in [240, 250] {
        assert!(matches!(
            rollback::roll_back(&main, &utxo, Height(to)),
            Err(rollback::RollbackError::BelowRollups { mark: 250, .. })
        ));
    }
    rollback::roll_back(&main, &utxo, Height(251)).unwrap();
}

#[test]
fn a_repeated_coinbase_is_no_input_in_the_day_rollups() {
    // Only coinbases, the one of block 3 repeating the one of block 1
    // while its coin is unspent.
    let mut blocks: Vec<Block> = (0..240)
        .map(|height| block(vec![coinbase(height)]))
        .collect();
    blocks[3] = blocks[1].clone();
    for (height, block) in (0..).zip(&mut blocks) {
        block.header.time = time(height);
    }
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 7);

    let (main, _utxo) = open(dir.path());
    let rows = rollup_rows(&main);
    assert_ne!(rows, []);
    assert!(rows.iter().all(|&(_, _, as_input, _)| as_input == 0));
    let first_day = time(0) / 86_400;
    let miner_outputs: u32 = rows
        .iter()
        .filter(|row| row.0 == first_day)
        .map(|row| row.3)
        .sum();
    let first_day_blocks = (0..240).filter(|&h| time(h) / 86_400 == first_day).count();
    assert_eq!(miner_outputs as usize, first_day_blocks);
    // The repeated coinbase pays the same address: it is tagged once.
    assert_ne!(table(&main, "addr_flags"), []);
}

/// Each week, month and year must be the sum of its days, for every
/// address.
fn assert_levels_add_up(main: &Env) {
    use codec::records::rollups::{Day, Level};
    use std::collections::BTreeMap;

    let days = rollup_rows(main);
    let rollups = index::rollups::RollupsDb::open(main).unwrap();
    let rtxn = main.read_txn().unwrap();
    let (Some(first), Some(last)) = (days.first(), days.last()) else {
        return;
    };

    for level in [Level::Day, Level::Week, Level::Month, Level::Year] {
        let mut seen = 0;
        let mut day = Day(first.0);
        while day.0 <= last.0 {
            let bucket = rollups.bucket(&rtxn, level, day).unwrap();
            assert_eq!(bucket.start, level.start(day));
            let mut expected: BTreeMap<u32, (u32, u32)> = BTreeMap::new();
            for row in days
                .iter()
                .filter(|row| bucket.start.0 <= row.0 && row.0 < bucket.next.0)
            {
                let sum = expected.entry(row.1).or_default();
                sum.0 += row.2;
                sum.1 += row.3;
                seen += 1;
            }
            let rows: Vec<_> = bucket
                .rows
                .iter()
                .map(|(id, value)| (id.0, (value.as_input, value.as_output)))
                .collect();
            assert_eq!(
                rows,
                expected.into_iter().collect::<Vec<_>>(),
                "{level:?} {day:?}"
            );
            day = bucket.next;
        }
        assert_eq!(
            seen,
            days.len(),
            "every day row is in one bucket of {level:?}"
        );
    }
}

#[test]
fn weeks_months_and_years_are_the_sum_of_their_days() {
    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 50);

    let (main, _utxo) = open(dir.path());
    assert_ne!(rollup_rows(&main), []);
    assert_levels_add_up(&main);
}

#[test]
fn a_bucket_ending_in_days_with_no_block_is_complete_once_a_block_follows() {
    use codec::records::rollups::{Day, Level};

    // At this tip the last day written is the one before the gap, and the
    // block after it, 150, is on the first day after the gap.
    let blocks = chain(251);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 50);

    let (main, _utxo) = open(dir.path());
    let rollups = index::rollups::RollupsDb::open(&main).unwrap();
    let rtxn = main.read_txn().unwrap();
    let mark = rollups.mark(&rtxn).unwrap().unwrap();
    assert_eq!(mark.height, Height(149));
    let after_gap = Day(time(150) / 86_400);
    assert!(after_gap.0 > mark.day.0 + 1, "a gap after the mark");

    let complete = |level, day| rollups.bucket(&rtxn, level, day).unwrap().complete;
    assert!(complete(Level::Day, mark.day));
    assert!(
        complete(Level::Day, Day(after_gap.0 - 1)),
        "a day in the gap"
    );
    assert!(!complete(Level::Day, after_gap));
    assert!(!complete(Level::Year, mark.day), "the year goes on");
    assert_eq!(
        rollups
            .bucket(&rtxn, Level::Day, Day(after_gap.0 - 1))
            .unwrap()
            .rows,
        []
    );
    drop(rtxn);
    assert_levels_add_up(&main);
}

/// What the edges read, day by day, with the rollups and the tags.
fn edges_read(main: &Env) -> (DayRows, DayRows, Rows) {
    use codec::records::rollups::{Day, Level};

    let days = rollup_rows(main);
    let edges = index::edges::EdgesDb::open(main).unwrap();
    let rtxn = main.read_txn().unwrap();
    let mut read = Vec::new();
    let distinct: std::collections::BTreeSet<u32> = days.iter().map(|row| row.0).collect();
    for day in distinct {
        let bucket = edges.bucket(&rtxn, Level::Day, Day(day)).unwrap();
        read.extend(
            bucket
                .rows
                .into_iter()
                .map(|((from, to), count)| (day, from.0, to.0, count)),
        );
    }
    drop(rtxn);
    (read, days, table(main, "addr_flags"))
}

#[test]
fn the_edges_read_the_same_for_any_bound_and_any_slice() {
    let blocks = chain(300);
    let stop = AtomicBool::new(false);
    let read = |memory: Memory| {
        let dir = tempfile::tempdir().unwrap();
        sync_with(dir.path(), &blocks, 50, &stop, memory, |_| {});
        let (main, _utxo) = open(dir.path());
        (edges_read(&main), table(&main, "big_edge_txs"))
    };

    let (plain, no_big) = read(Memory::default());
    assert_ne!(plain.0, [], "the chain has links");
    assert_eq!(no_big, []);
    for bound in [0, 1, 2] {
        for slice in [1, 2, usize::MAX] {
            let memory = Memory::default()
                .with_edge_bound(bound)
                .with_edge_slice_pairs(slice);
            let (edges, big) = read(memory);
            assert_eq!(edges, plain, "bound {bound}, slice {slice}");
            if bound == 0 {
                assert_ne!(big, [], "every spend is big");
            }
        }
    }
}

#[test]
fn queues_of_one_block_give_the_same_index() {
    let blocks = chain(300);
    let stop = AtomicBool::new(false);
    let index = |memory: Memory, batch_txs| {
        let dir = tempfile::tempdir().unwrap();
        sync_with(dir.path(), &blocks, batch_txs, &stop, memory, |_| {});
        rows(dir.path())
    };

    let plain = index(Memory::default(), 50);
    // Every queue lets in one block at a time, and saves are small.
    assert_eq!(index(Memory::default().with_queue_bytes(1), 3), plain);
    assert_eq!(index(Memory::default().with_queue_bytes(0), 50), plain);
}

#[test]
fn a_save_ends_before_a_block_that_would_pass_its_bytes() {
    let blocks = chain(300);
    let stop = AtomicBool::new(false);
    let index = |memory: Memory| {
        let dir = tempfile::tempdir().unwrap();
        let commits = sync_with(dir.path(), &blocks, usize::MAX, &stop, memory, |_| {});
        (rows(dir.path()), commits)
    };

    let (plain, one_save) = index(Memory::default());
    assert_eq!(one_save.len(), 1, "no target: the count alone ends a save");

    // Too few bytes for any block: every block is a save of its own.
    let (rows, commits) = index(Memory::default().with_save_bytes(1));
    assert_eq!(rows, plain);
    let every: Vec<u32> = (0..300).collect();
    assert_eq!(commits, every);

    // Room for a few blocks: a save holds more than one, none is skipped.
    let (rows, commits) = index(Memory::default().with_save_bytes(20_000));
    assert_eq!(rows, plain);
    assert!(
        commits.len() > 1 && commits.len() < 300,
        "{} saves",
        commits.len()
    );
    assert_eq!(commits.last(), Some(&299));
    // None goes past its bytes.
    let price = |block: &Block| -> u64 {
        PreparedBlock::new(block)
            .txs
            .iter()
            .map(|tx| save_price(tx.inputs.len() as u64, tx.outputs.len() as u64))
            .sum()
    };
    let mut first = 0;
    for &last in &commits {
        let bytes: u64 = blocks[first..=last as usize].iter().map(price).sum();
        assert!(bytes <= 20_000, "blocks {first} to {last}: {bytes}");
        first = last as usize + 1;
    }
}

#[test]
fn a_sweep_stopped_between_two_slices_is_redone() {
    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    let stop = AtomicBool::new(false);
    let memory = Memory::default()
        .with_edge_slice_pairs(1)
        .with_edge_bound(1);
    sync_with(dir.path(), &blocks, 50, &stop, memory, |_| {});
    let (main, utxo) = open(dir.path());
    let before = edges_read(&main);
    let tables = || DERIVED.map(|name| table(&main, name));
    let full = tables();

    // As if the sweep stopped after the first slices of the days after an
    // earlier mark: their rollups and the mark are not written, but some
    // of their edges and big transactions are.
    let rollups = index::rollups::RollupsDb::open(&main).unwrap();
    let rtxn = main.read_txn().unwrap();
    let mark = rollups.mark(&rtxn).unwrap().unwrap();
    drop(rtxn);
    let back = rollup_rows(&main)
        .iter()
        .map(|row| row.0)
        .filter(|&day| day < mark.day.0)
        .max()
        .unwrap();
    let back_height = {
        let blocks_db = BlocksDb::open(&main).unwrap();
        let rtxn = main.read_txn().unwrap();
        let mut previous = None;
        let mut last = 0;
        for row in blocks_db.entries(&rtxn).unwrap() {
            let (key, value) = row.unwrap();
            let day = codec::records::rollups::Day::of_block(previous, value.header_time);
            previous = Some(day);
            if day.0 == back {
                last = key.height.0;
            }
        }
        last
    };
    {
        let (metadata, [day_rollups, _, day_edges, _]) = derived_tables(&main);
        let mut wtxn = main.write_txn().unwrap();
        let later = (back + 1).to_be_bytes();
        day_rollups
            .delete_range(
                &mut wtxn,
                &(
                    std::ops::Bound::Included(&later[..]),
                    std::ops::Bound::Unbounded,
                ),
            )
            .unwrap();
        // Half of the edge rows of those days are gone, the rest stay.
        let keys: Vec<Vec<u8>> = day_edges
            .range(
                &wtxn,
                &(
                    std::ops::Bound::Included(&later[..]),
                    std::ops::Bound::Unbounded,
                ),
            )
            .unwrap()
            .map(|row| row.unwrap().0.to_vec())
            .collect();
        assert!(keys.len() > 1);
        for key in keys.iter().skip(keys.len() / 2) {
            day_edges.delete(&mut wtxn, key).unwrap();
        }
        let mut mark = [0; 8];
        mark[..4].copy_from_slice(&back.to_be_bytes());
        mark[4..].copy_from_slice(&back_height.to_be_bytes());
        metadata.put(&mut wtxn, b"rollups_through", &mark).unwrap();
        wtxn.commit().unwrap();
    }
    assert_ne!(tables(), full);
    drop((main, utxo));

    // Opening the index sweeps again, and the next saves check it.
    sync_with(dir.path(), &blocks, 50, &stop, memory, |_| {});
    let (main, _utxo) = open(dir.path());
    assert_eq!(edges_read(&main), before);
    assert_rollups_are_complete(&main);
    assert_eq!(DERIVED.map(|name| table(&main, name)), full);
}

#[test]
fn edges_of_weeks_months_and_years_are_the_sum_of_their_days() {
    use codec::records::rollups::{Day, Level};
    use std::collections::BTreeMap;

    let blocks = chain(300);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks, 50);
    let (main, _utxo) = open(dir.path());
    let (days, _, _) = edges_read(&main);
    let edges = index::edges::EdgesDb::open(&main).unwrap();
    let rtxn = main.read_txn().unwrap();
    let (Some(first), Some(last)) = (days.first(), days.last()) else {
        panic!("the chain has links");
    };

    for level in [Level::Week, Level::Month, Level::Year] {
        let mut seen = 0;
        let mut day = Day(first.0);
        while day.0 <= last.0 {
            let bucket = edges.bucket(&rtxn, level, day).unwrap();
            let mut expected: BTreeMap<(u32, u32), u32> = BTreeMap::new();
            for row in days
                .iter()
                .filter(|row| bucket.start.0 <= row.0 && row.0 < bucket.next.0)
            {
                *expected.entry((row.1, row.2)).or_default() += row.3;
                seen += 1;
            }
            let rows: Vec<_> = bucket
                .rows
                .iter()
                .map(|&((from, to), count)| ((from.0, to.0), count))
                .collect();
            assert_eq!(
                rows,
                expected.into_iter().collect::<Vec<_>>(),
                "{level:?} {day:?}"
            );
            day = bucket.next;
        }
        assert_eq!(
            seen,
            days.len(),
            "every day row is in one bucket of {level:?}"
        );
    }
}

/// How a run of [`a_run_ends_with_any_queue_budget`] ends.
#[derive(Clone, Copy, Debug)]
enum Ending {
    SourceFails,
    WriterFails,
    StopAfterFirstSave,
}

/// Runs `blocks` to `ending` with queues of `queue_bytes` and saves of
/// `batch_txs` transactions and of `save_bytes`.
fn end_run(ending: Ending, memory: Memory, batch_txs: usize, blocks: &[Block]) {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    let syncer = Syncer::open(&main, &utxo, memory).unwrap();
    let stop = AtomicBool::new(false);
    match ending {
        Ending::SourceFails => {
            let mut source = FailingSource(blocks[..150].iter());
            let result = syncer.run(&mut source, batch_txs, &stop, |_, _| {});
            assert!(matches!(result, Err(SyncError::Source(_))), "{result:?}");
        }
        Ending::WriterFails => {
            // A gap, with more blocks behind it than the queues hold.
            let mut source = SliceSource(blocks[10..].iter());
            let result = syncer.run(&mut source, batch_txs, &stop, |_, _| {});
            assert!(
                matches!(
                    result,
                    Err(SyncError::Indexer(IndexerError::MissingCoin { .. }))
                ),
                "{result:?}"
            );
        }
        Ending::StopAfterFirstSave => {
            let mut source = SliceSource(blocks.iter());
            let mut saves = 0;
            syncer
                .run(&mut source, batch_txs, &stop, |_, _| {
                    saves += 1;
                    stop.store(true, Ordering::Relaxed);
                })
                .unwrap();
            assert_eq!(saves, 1);
        }
    }
}

#[test]
fn a_run_ends_with_any_queue_budget() {
    let blocks = chain(300);
    for ending in [
        Ending::SourceFails,
        Ending::WriterFails,
        Ending::StopAfterFirstSave,
    ] {
        for queue_bytes in [0, 1, 20_000] {
            for (batch_txs, save_bytes) in [(3, u64::MAX), (50, u64::MAX), (usize::MAX, 1)] {
                let memory = Memory::default()
                    .with_queue_bytes(queue_bytes)
                    .with_save_bytes(save_bytes);
                let (done, ended) = std::sync::mpsc::channel();
                let blocks = blocks.clone();
                std::thread::spawn(move || {
                    end_run(ending, memory, batch_txs, &blocks);
                    done.send(()).unwrap();
                });
                ended
                    .recv_timeout(Duration::from_secs(60))
                    .unwrap_or_else(|_| {
                        panic!("{ending:?}, queues {queue_bytes}, saves {batch_txs}: stood still or failed")
                    });
            }
        }
    }
}
