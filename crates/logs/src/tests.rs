//! The logs against a model kept in memory, with small segment files.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksEntry, LinksValue};
use codec::records::rollups::{Day, DayRollupValue, RollupMark};
use codec::records::utxo::{UtxoKey, UtxoValue};
use faults::{Change, Fault};
use tempfile::TempDir;

use crate::frames::{List, Marks, encode_coins, encode_day, encode_day_links, encode_links};
use crate::{Block, BlockRecord, DayLinks, DayRecord, LogError, Logs, Section, Snapshot};

/// Small enough for a few blocks to fill several segments.
const SEGMENT: u64 = 256;

struct Model {
    hash: [u8; 32],
    links: Vec<LinksValue>,
    new_addresses: Vec<[u8; 32]>,
    created: Vec<(UtxoKey, UtxoValue)>,
    spent: Vec<(UtxoKey, UtxoValue)>,
}

impl Model {
    /// A block of `txs` transactions, different for every `seed`.
    fn new(seed: u8, txs: usize) -> Self {
        let entry = |id: usize| LinksEntry {
            addr_id: AddrId(u32::try_from(id).unwrap()),
            amount: u64::from(seed) * 1_000 + id as u64,
        };
        let coin = |n: u8| {
            (
                UtxoKey {
                    txid: [seed; 32],
                    vout: u32::from(n),
                },
                UtxoValue {
                    addr_id: AddrId(u32::from(n)),
                    amount: u64::from(seed) + u64::from(n),
                },
            )
        };

        Self {
            hash: [seed; 32],
            links: (0..txs)
                .map(|tx| LinksValue {
                    inputs: (0..tx % 3).map(entry).collect(),
                    outputs: (0..=tx % 2).map(entry).collect(),
                })
                .collect(),
            new_addresses: (0..seed % 4).map(|n| [seed ^ n; 32]).collect(),
            created: (0..=seed % 5).map(coin).collect(),
            spent: (0..seed % 3).map(coin).collect(),
        }
    }

    fn block(&self) -> Block<'_> {
        Block {
            hash: self.hash,
            header_time: u32::from(self.hash[0]),
            bits: 0x1d00_ffff,
            links: &self.links,
            new_addresses: &self.new_addresses,
            created: &self.created,
            spent: &self.spent,
        }
    }
}

/// Blocks on both sides of the chunk size, one of them empty.
fn chain() -> Vec<Model> {
    (1..)
        .zip([1, 63, 64, 65, 129, 0, 3, 2])
        .map(|(seed, txs)| Model::new(seed, txs))
        .collect()
}

/// A small block, all of which follows from `seed`, the byte of its hash.
fn seeded(seed: u8) -> Model {
    Model::new(seed, usize::from(seed % 3) + 1)
}

/// The block at `height` of a branch of a long chain of small blocks.
fn on_branch(height: u32, branch: u32) -> Model {
    seeded(u8::try_from((height + 7 * branch) % 250).unwrap() + 1)
}

/// The block at `height` of the first branch.
fn small(height: u32) -> Model {
    on_branch(height, 0)
}

fn long_chain(blocks: u32) -> Vec<Model> {
    (0..blocks).map(small).collect()
}

fn append(logs: &mut Logs, models: &[Model]) {
    for model in models {
        logs.append(model.block()).unwrap();
    }
}

fn logs_of(models: &[Model]) -> (TempDir, Logs) {
    let dir = tempfile::tempdir().unwrap();
    let mut logs = Logs::create_with(dir.path(), SEGMENT).unwrap();
    append(&mut logs, models);
    logs.commit(&[]).unwrap();

    (dir, logs)
}

fn open(dir: &Path) -> Result<Logs, LogError> {
    Logs::open_with(dir, SEGMENT)
}

fn section(part: u8, replay_from: u32, keep_id: impl Into<Option<u32>>) -> Section {
    Section {
        part,
        replay_from,
        keep_id: keep_id.into(),
        bytes: vec![part; 3],
    }
}

fn first_addr_id(models: &[Model], height: usize) -> u32 {
    let new: usize = models[..height]
        .iter()
        .map(|model| model.new_addresses.len())
        .sum();

    u32::try_from(new).unwrap()
}

/// Reads the first blocks of the logs, those of `models`, and returns the
/// first error.
fn read_blocks(logs: &Snapshot, models: &[Model]) -> Result<(), LogError> {
    let mut first_id = 0;

    for (height, model) in (0..).map(Height).zip(models) {
        let record = logs.block(height)?.unwrap();
        assert_eq!(record.hash, model.hash);
        assert_eq!(record.header_time, u32::from(model.hash[0]));
        assert_eq!(record.bits, 0x1d00_ffff);
        assert_eq!(record.first_addr_id, AddrId(first_id));
        first_id += u32::try_from(model.new_addresses.len()).unwrap();

        assert_eq!(logs.links_block(height)?.unwrap(), model.links);
        for (tx, row) in (0..).map(TxIndex).zip(&model.links) {
            assert_eq!(logs.links(height, tx)?.as_ref(), Some(row));
        }
        let past = TxIndex(u32::try_from(model.links.len()).unwrap());
        assert_eq!(logs.links(height, past)?, None);

        assert_eq!(logs.new_addresses(height)?.unwrap(), model.new_addresses);
        let coins = logs.coins(height)?.unwrap();
        assert_eq!(coins.created, model.created);
        assert_eq!(coins.spent, model.spent);
    }

    Ok(())
}

/// [`read_blocks`], for logs that hold those blocks and no more.
fn read_all(logs: &Snapshot, models: &[Model]) -> Result<(), LogError> {
    read_blocks(logs, models)?;

    let above = Height(u32::try_from(models.len()).unwrap());
    assert_eq!(logs.blocks(), above.0);
    assert_eq!(logs.addresses(), first_addr_id(models, models.len()));
    assert_eq!(logs.block(above)?, None);
    assert_eq!(logs.links_block(above)?, None);
    assert_eq!(logs.links(above, TxIndex(0))?, None);
    assert_eq!(logs.coins(above)?, None);
    assert_eq!(logs.new_addresses(above)?, None);

    Ok(())
}

/// Every file of the logs and its bytes.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();

    for sub in ["", "addrs", "coins"] {
        for entry in fs::read_dir(dir.join(sub)).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let name = path.strip_prefix(dir).unwrap().to_path_buf();
                files.insert(name, fs::read(&path).unwrap());
            }
        }
    }

    files
}

fn restore(dir: &Path, saved: &BTreeMap<PathBuf, Vec<u8>>) {
    for name in files(dir).keys() {
        fs::remove_file(dir.join(name)).unwrap();
    }
    for (name, bytes) in saved {
        fs::write(dir.join(name), bytes).unwrap();
    }
}

fn frame(day: u32, last_height: u32) -> DayRecord {
    DayRecord {
        day: Day(day),
        last_height: Height(last_height),
        rows: (0..day % 4)
            .map(|n| {
                (
                    AddrId(n * 7),
                    DayRollupValue {
                        as_input: day,
                        as_output: n,
                    },
                )
            })
            .collect(),
        miners: vec![AddrId(day), AddrId(day + 1)],
    }
}

#[test]
fn everything_appended_reads_back_before_and_after_opening_again() {
    let chain = chain();
    let (dir, logs) = logs_of(&chain);
    read_all(&logs, &chain).unwrap();
    read_all(&logs.snapshot(), &chain).unwrap();

    drop(logs);
    let logs = open(dir.path()).unwrap();
    read_all(&logs, &chain).unwrap();

    // The segment files were put to use.
    let names = files(dir.path());
    for log in ["addrs", "coins"] {
        let segments = names.keys().filter(|name| name.starts_with(log)).count();
        assert!(segments > 1, "{log}");
    }
}

#[test]
fn a_range_of_links_stops_at_the_last_block() {
    let chain = chain();
    let (_dir, logs) = logs_of(&chain);

    let rows: Vec<_> = logs.links_range(5..100).map(Result::unwrap).collect();

    let expected: Vec<_> = (5..)
        .map(Height)
        .zip(chain[5..].iter().map(|model| model.links.clone()))
        .collect();
    assert_eq!(rows, expected);
    assert_eq!(logs.links_range(100..200).count(), 0);
}

#[test]
fn what_is_not_committed_is_gone_after_opening_again() {
    let chain = chain();
    let (expected, _) = logs_of(&chain[..3]);
    let (dir, mut logs) = logs_of(&chain[..3]);
    append(&mut logs, &chain[3..]);
    read_all(&logs, &chain).unwrap();
    read_all(&logs.snapshot(), &chain[..3]).unwrap();
    drop(logs);
    // A write that stopped half way, and a list that was not renamed.
    for (name, mut bytes) in files(dir.path()) {
        if name != Path::new("list") && name != Path::new("lock") {
            bytes.extend([0xab; 7]);
            fs::write(dir.path().join(name), bytes).unwrap();
        }
    }
    // Only the last file of a log can have such a tail.
    for log in ["addrs", "coins"] {
        let names: Vec<_> = files(dir.path())
            .into_keys()
            .filter(|name| name.starts_with(log))
            .collect();
        for name in &names[..names.len() - 1] {
            let path = dir.path().join(name);
            let bytes = fs::read(&path).unwrap();
            fs::write(path, &bytes[..bytes.len() - 7]).unwrap();
        }
    }
    fs::write(dir.path().join("list.tmp"), b"half a list").unwrap();

    let logs = open(dir.path()).unwrap();

    read_all(&logs, &chain[..3]).unwrap();
    assert_eq!(files(dir.path()), files(expected.path()));
}

#[test]
fn a_reorg_stopped_after_the_rename_is_finished_when_opened() {
    let chain = chain();
    let (dir, mut logs) = logs_of(&chain);
    let long = files(dir.path());
    logs.cut_to(Height(2), &[]).unwrap();
    let cut = files(dir.path());
    drop(logs);
    // The new list, beside logs that were not cut yet.
    let mut stopped = long.clone();
    stopped.insert("list".into(), cut[Path::new("list")].clone());
    restore(dir.path(), &stopped);

    let logs = open(dir.path()).unwrap();

    read_all(&logs, &chain[..3]).unwrap();
    assert_eq!(files(dir.path()), cut);
}

#[test]
fn cutting_back_then_appending_is_as_if_nothing_was_cut() {
    let chain = chain();
    let (expected, _) = logs_of(&chain);

    // Every height to cut to, with other blocks above it.
    for keep in 1..chain.len() {
        let (dir, mut logs) = logs_of(&chain[..keep]);
        append(&mut logs, &[Model::new(90, 70), Model::new(91, 5)]);
        logs.commit(&[]).unwrap();

        let last = Height(u32::try_from(keep - 1).unwrap());
        logs.cut_to(last, &[]).unwrap();
        read_all(&logs, &chain[..keep]).unwrap();
        read_all(&logs.snapshot(), &chain[..keep]).unwrap();

        append(&mut logs, &chain[keep..]);
        logs.commit(&[]).unwrap();
        read_all(&logs, &chain).unwrap();
        // The list alone tells: it counts the cut.
        let logged = |dir: &Path| {
            let mut logged = files(dir);
            logged.remove(Path::new("list"));
            logged
        };
        assert_eq!(logged(dir.path()), logged(expected.path()), "cut to {keep}");
    }
}

#[test]
fn a_snapshot_stays_as_it_is_until_a_reorg() {
    let chain = chain();
    let (_dir, mut logs) = logs_of(&chain[..4]);
    let early = logs.snapshot();

    append(&mut logs, &chain[4..]);
    logs.commit(&[section(1, 3, 2)]).unwrap();
    read_all(&early, &chain[..4]).unwrap();
    assert_eq!(early.sections(), []);
    let late = logs.snapshot();
    read_all(&late, &chain).unwrap();
    assert_eq!(late.sections(), [section(1, 3, 2)]);

    logs.cut_to(Height(5), &[section(1, 3, 2)]).unwrap();
    for stale in [&early, &late] {
        assert!(matches!(
            stale.links_block(Height(0)),
            Err(LogError::Reorged)
        ));
        assert!(matches!(stale.block(Height(0)), Err(LogError::Reorged)));
    }
    read_all(&logs.snapshot(), &chain[..6]).unwrap();
}

#[test]
fn a_cut_that_is_not_allowed_changes_nothing() {
    let chain = long_chain(260);
    let (dir, mut logs) = logs_of(&chain);
    let before = files(dir.path());
    let ids = logs.addresses();

    assert!(matches!(
        logs.cut_to(Height(260), &[]),
        Err(LogError::NoBlock { height: 260 })
    ));
    assert!(matches!(
        logs.cut_to(Height(158), &[]),
        Err(LogError::TooDeep { height: 158 })
    ));
    for held in [section(1, 251, 0), section(1, 0, ids)] {
        assert!(matches!(
            logs.cut_to(Height(249), &[held]),
            Err(LogError::PartRefusesCut { part: 1, .. })
        ));
    }
    assert!(matches!(
        logs.commit(&[section(1, 261, 0)]),
        Err(LogError::Section { .. })
    ));
    assert!(matches!(
        logs.commit(&[section(1, 0, ids + 1)]),
        Err(LogError::Section { .. })
    ));
    assert!(matches!(
        logs.commit(&[section(1, 0, 0), section(1, 0, 0)]),
        Err(LogError::Section { .. })
    ));

    assert_eq!(files(dir.path()), before);
    read_all(&logs, &chain).unwrap();
    // The deepest cut that is allowed.
    logs.cut_to(Height(159), &[]).unwrap();
    read_all(&logs, &chain[..160]).unwrap();
}

#[test]
fn days_are_written_once_out_of_reach_and_stop_a_cut() {
    let chain = long_chain(260);
    let (dir, mut logs) = logs_of(&chain);

    // 158 is 101 below the tip, 159.
    assert!(matches!(
        logs.append_day(&frame(10, 159)),
        Err(LogError::Day(_))
    ));
    logs.append_day(&frame(7, 100)).unwrap();
    logs.append_day(&frame(10, 158)).unwrap();
    for late in [frame(10, 170), frame(11, 158)] {
        assert!(matches!(logs.append_day(&late), Err(LogError::Day(_))));
    }
    assert!(logs.snapshot().rollup_mark().is_none());
    assert!(!logs.snapshot().is_miner(AddrId(7)));
    logs.commit(&[]).unwrap();

    let check = |logs: &Snapshot| {
        assert_eq!(
            logs.rollup_mark(),
            Some(RollupMark {
                day: Day(10),
                height: Height(158)
            })
        );
        assert_eq!(logs.day(Day(7)).unwrap(), Some(frame(7, 100)));
        assert_eq!(logs.day(Day(8)).unwrap(), None);
        let days: Vec<_> = logs.days(Day(8)..Day(20)).map(Result::unwrap).collect();
        assert_eq!(days, [frame(10, 158)]);
        assert!(logs.is_miner(AddrId(7)) && logs.is_miner(AddrId(11)));
        assert!(!logs.is_miner(AddrId(9)));
        assert!(logs.ram_bytes() > 0);
    };
    check(&logs.snapshot());
    drop(logs);
    let mut logs = open(dir.path()).unwrap();
    check(&logs);

    // A day that is not committed goes away with the next opening.
    append(&mut logs, &long_chain(300)[260..]);
    logs.append_day(&frame(12, 180)).unwrap();
    drop(logs);
    let mut logs = open(dir.path()).unwrap();
    check(&logs);

    // The first reorg leaves the days, and a second one cannot reach them.
    logs.cut_to(Height(159), &[]).unwrap();
    check(&logs);
    assert!(matches!(
        logs.cut_to(Height(158), &[]),
        Err(LogError::BelowDays { to: 158, mark: 158 })
    ));
}

#[test]
fn only_what_no_part_needs_is_deleted() {
    let chain = long_chain(300);
    let (dir, mut logs) = logs_of(&chain);
    let all = files(dir.path());

    // No section says what it needs: nothing goes.
    logs.commit(&[]).unwrap();
    logs.commit(&[section(1, 0, None)]).unwrap();
    assert_eq!(
        files(dir.path()).keys().collect::<Vec<_>>(),
        all.keys().collect::<Vec<_>>()
    );

    let keep = first_addr_id(&chain, 120);
    let old = logs.snapshot();
    logs.commit(&[section(1, 250, keep), section(2, 150, None)])
        .unwrap();
    assert!(files(dir.path()).len() < all.len());

    let check = |logs: &Snapshot| {
        // The coin log reaches back to the lowest replay, the address log
        // to the lowest id.
        for (height, model) in chain.iter().enumerate().skip(120) {
            let height = Height(u32::try_from(height).unwrap());
            assert_eq!(
                logs.new_addresses(height).unwrap().unwrap(),
                model.new_addresses
            );
            if height.0 >= 150 {
                assert_eq!(logs.coins(height).unwrap().unwrap().created, model.created);
            }
        }
        assert!(matches!(
            logs.coins(Height(0)),
            Err(LogError::NotKept { .. })
        ));
        assert!(matches!(
            logs.new_addresses(Height(1)),
            Err(LogError::NotKept { .. })
        ));
        assert_eq!(
            logs.links_block(Height(0)).unwrap().unwrap(),
            chain[0].links
        );
    };
    check(&logs);
    // A snapshot from before still reads what was deleted.
    read_all(&old, &chain).unwrap();
    drop(old);
    drop(logs);
    let mut logs = open(dir.path()).unwrap();
    check(&logs);

    // The last 100 blocks stay, whatever the sections say.
    let ids = logs.addresses();
    logs.commit(&[section(1, 300, ids), section(2, 300, None)])
        .unwrap();
    for height in 200..300 {
        logs.coins(Height(height)).unwrap().unwrap();
        logs.new_addresses(Height(height)).unwrap().unwrap();
    }
    assert!(logs.coins(Height(150)).is_err());
}

#[test]
fn a_log_shorter_than_the_list_says_is_refused_and_nothing_changes() {
    let chain = long_chain(120);
    let (dir, mut logs) = logs_of(&chain);
    logs.append_day(&frame(3, 10)).unwrap();
    logs.commit(&[]).unwrap();
    drop(logs);
    let whole = files(dir.path());

    for (name, bytes) in &whole {
        if name == Path::new("list") || name == Path::new("lock") {
            continue;
        }
        let path = dir.path().join(name);
        fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        let before = files(dir.path());

        let error = open(dir.path()).unwrap_err();

        assert!(matches!(error, LogError::TooShort { .. }), "{error}");
        assert_eq!(files(dir.path()), before, "{}", name.display());
        fs::write(&path, bytes).unwrap();
    }

    // A segment that is gone, not only shorter.
    let first = dir.path().join("coins").join(format!("{:020}.log", 0));
    fs::remove_file(first).unwrap();
    assert!(matches!(open(dir.path()), Err(LogError::TooShort { .. })));
}

#[test]
fn every_changed_byte_is_noticed() {
    let mut chain: Vec<_> = (1..)
        .zip([65, 2, 1])
        .map(|(seed, txs)| Model::new(seed, txs))
        .collect();
    chain.extend(long_chain(110));
    let (dir, mut logs) = logs_of(&chain[..3]);
    append(&mut logs, &chain[3..]);
    logs.append_day(&frame(3, 1)).unwrap();
    logs.append_day(&frame(6, 11)).unwrap();
    logs.commit(&[section(1, 0, 0)]).unwrap();
    // Past the first three blocks, only the last one is read here, so the
    // bytes to change are those of these three.
    let fourth = logs.block(Height(3)).unwrap().unwrap();
    let ends = [
        ("blocks.log", 3 * 68),
        ("links.log", fourth.links_offset),
        ("coins/00000000000000000000.log", fourth.coins_offset),
        (
            "addrs/00000000000000000000.log",
            u64::from(fourth.first_addr_id.0) * 32,
        ),
        ("days.log", u64::MAX),
        ("list", u64::MAX),
    ];
    drop(logs);
    let read = |logs: Logs| {
        for day in logs.days(Day(0)..Day(100)) {
            day?;
        }
        read_blocks(&logs, &chain[..3])
    };

    for (name, bytes) in files(dir.path()) {
        let path = dir.path().join(&name);
        let end = ends
            .iter()
            .find(|(log, _)| name == Path::new(log))
            .map_or(0, |&(_, end)| end);
        let checked = bytes.len().min(usize::try_from(end).unwrap_or(usize::MAX));
        for at in 0..checked {
            let mut changed = bytes.clone();
            changed[at] ^= 0x10;
            fs::write(&path, &changed).unwrap();

            let result = open(dir.path()).and_then(read);

            assert!(
                matches!(result, Err(LogError::Damaged { .. })),
                "{} byte {at}: {result:?}",
                name.display()
            );
        }
        fs::write(&path, &bytes).unwrap();
    }
}

#[test]
fn logs_without_a_list_are_refused_and_so_is_creating_over_logs() {
    let (dir, logs) = logs_of(&chain());
    drop(logs);
    let before = files(dir.path());

    let error = Logs::create(dir.path()).unwrap_err();
    assert!(matches!(error, LogError::AlreadyExists(_)), "{error}");
    assert_eq!(files(dir.path()), before);

    fs::remove_file(dir.path().join("list")).unwrap();
    let before = files(dir.path());
    assert!(matches!(open(dir.path()), Err(LogError::NoList(_))));
    assert!(matches!(
        Logs::create(dir.path()),
        Err(LogError::AlreadyExists(_))
    ));
    assert_eq!(files(dir.path()), before);
}

#[test]
fn a_cut_in_the_middle_of_a_read_throws_the_read_away() {
    let chain = chain();
    // The bytes are read, then the cut lands.
    let (_dir, mut logs) = logs_of(&chain);
    let snapshot = logs.snapshot();
    let result = snapshot.read(|| {
        let rows = snapshot.rows(Height(6));
        assert!(rows.is_ok());
        logs.cut_to(Height(3), &[]).unwrap();
        rows
    });
    assert!(matches!(result, Err(LogError::Reorged)), "{result:?}");

    // The cut lands, then the bytes are read: the files are short, which
    // is not damage.
    let (_dir, mut logs) = logs_of(&chain);
    let snapshot = logs.snapshot();
    let result = snapshot.read(|| {
        logs.cut_to(Height(3), &[]).unwrap();
        let rows = snapshot.rows(Height(6));
        assert!(matches!(rows, Err(LogError::Damaged { .. })), "{rows:?}");
        rows
    });
    assert!(matches!(result, Err(LogError::Reorged)), "{result:?}");

    // Another branch is written where the old one was.
    append(&mut logs, &[Model::new(90, 129), Model::new(91, 129)]);
    logs.commit(&[]).unwrap();
    for height in 0..8 {
        let height = Height(height);
        assert!(matches!(
            snapshot.links_block(height),
            Err(LogError::Reorged)
        ));
        assert!(matches!(snapshot.coins(height), Err(LogError::Reorged)));
    }
}

#[test]
fn parts_at_their_furthest_behind_allow_a_reorg_of_the_full_depth() {
    let chain = long_chain(300);
    let (dir, mut logs) = logs_of(&chain);
    // The parts hold the blocks up to 101 below the tip, 299.
    let replay_from = 299 - 100;
    let keep_id = first_addr_id(&chain, 199);
    let held = [section(1, replay_from, keep_id)];
    logs.commit(&held).unwrap();

    // 101 blocks are too many.
    assert!(matches!(
        logs.cut_to(Height(198), &held),
        Err(LogError::TooDeep { height: 198 })
    ));
    // 100 are not.
    logs.cut_to(Height(199), &held).unwrap();
    assert_eq!(logs.blocks(), 200);

    // A second reorg may remove the blocks the part has yet to replay, and
    // no block it holds.
    let before = files(dir.path());
    assert!(matches!(
        logs.cut_to(Height(197), &held),
        Err(LogError::PartRefusesCut { part: 1, .. })
    ));
    assert_eq!(files(dir.path()), before);
    logs.cut_to(Height(198), &held).unwrap();
    assert_eq!(logs.blocks(), 199);
    for height in 150..199 {
        let kept = logs.links_block(Height(height)).unwrap().unwrap();
        assert_eq!(kept, chain[height as usize].links);
    }
}

#[test]
fn a_part_holding_one_address_of_a_removed_block_refuses_the_cut() {
    let chain = chain();
    let (dir, mut logs) = logs_of(&chain);
    // The first id of block 3, the first to be removed.
    let first_removed = first_addr_id(&chain, 3);
    let before = files(dir.path());

    let error = logs
        .cut_to(Height(2), &[section(7, 0, first_removed + 1)])
        .unwrap_err();

    assert!(
        matches!(error, LogError::PartRefusesCut { part: 7, .. }),
        "{error}"
    );
    assert_eq!(files(dir.path()), before);
    logs.cut_to(Height(2), &[section(7, 3, first_removed)])
        .unwrap();
}

#[test]
fn a_second_writer_is_refused_at_once() {
    let (dir, logs) = logs_of(&chain());
    assert!(matches!(open(dir.path()), Err(LogError::InUse(_))));
    assert!(matches!(Logs::create(dir.path()), Err(LogError::InUse(_))));

    // Readers take no lock and hold none.
    let snapshot = logs.snapshot();
    let reader = Snapshot::open_with(dir.path(), SEGMENT).unwrap();
    drop(logs);
    open(dir.path()).unwrap();
    read_all(&snapshot, &chain()).unwrap();
    read_all(&reader, &chain()).unwrap();
}

#[test]
fn a_reader_changes_nothing_and_sees_a_reorg() {
    let chain = chain();
    let (dir, mut logs) = logs_of(&chain[..6]);
    append(&mut logs, &chain[6..]);
    fs::write(dir.path().join("list.tmp"), b"half a list").unwrap();
    let before = files(dir.path());

    let reader = Snapshot::open_with(dir.path(), SEGMENT).unwrap();

    read_all(&reader, &chain[..6]).unwrap();
    assert_eq!(files(dir.path()), before);

    logs.commit(&[]).unwrap();
    read_all(&reader, &chain[..6]).unwrap();
    reader.check().unwrap();
    logs.cut_to(Height(6), &[]).unwrap();
    assert!(matches!(reader.block(Height(0)), Err(LogError::Reorged)));
    assert!(matches!(reader.check(), Err(LogError::Reorged)));
    let reader = Snapshot::open_with(dir.path(), SEGMENT).unwrap();
    read_all(&reader, &chain[..7]).unwrap();
}

#[test]
fn a_file_missing_while_the_list_stands_is_an_error_for_a_reader() {
    let (dir, logs) = logs_of(&long_chain(20));
    drop(logs);
    fs::remove_file(dir.path().join("coins").join(format!("{:020}.log", 0))).unwrap();

    let result = Snapshot::open_with(dir.path(), SEGMENT);

    assert!(
        matches!(result, Err(LogError::TooShort { .. })),
        "{result:?}"
    );
}

#[test]
fn what_is_appended_while_a_save_runs_waits_for_the_next_one() {
    let chain = long_chain(140);
    let (dir, mut logs) = logs_of(&chain[..110]);
    append(&mut logs, &chain[110..120]);
    let job = logs.start_commit().unwrap();

    // All of this lands after the save started.
    append(&mut logs, &chain[120..130]);
    logs.append_day(&frame(3, 5)).unwrap();
    assert!(matches!(logs.start_commit(), Err(LogError::Committing)));
    assert!(matches!(
        logs.cut_to(Height(120), &[]),
        Err(LogError::Committing)
    ));
    assert_eq!(logs.snapshot().blocks(), 110);

    let save = thread::spawn(move || job.run(&[section(1, 120, None)]).unwrap());
    append(&mut logs, &chain[130..]);
    let done = save.join().unwrap();
    // Committed, and a reader in another process already sees it.
    let reader = Snapshot::open_with(dir.path(), SEGMENT).unwrap();
    assert_eq!(reader.blocks(), 120);
    logs.finish_commit(done).unwrap();

    let saved = logs.snapshot();
    assert_eq!(saved.blocks(), 120);
    assert_eq!(saved.rollup_mark(), None);
    assert_eq!(saved.sections(), [section(1, 120, None)]);
    assert_eq!(logs.blocks(), 140);
    assert_eq!(
        logs.links_block(Height(139)).unwrap().unwrap(),
        chain[139].links
    );

    logs.commit(&[section(1, 120, None)]).unwrap();
    drop(logs);
    let logs = open(dir.path()).unwrap();
    assert_eq!(logs.blocks(), 140);
    assert_eq!(logs.day(Day(3)).unwrap(), Some(frame(3, 5)));
    for (height, model) in (0..).map(Height).zip(&chain).skip(100) {
        assert_eq!(logs.links_block(height).unwrap().unwrap(), model.links);
        assert_eq!(logs.coins(height).unwrap().unwrap().created, model.created);
    }
}

#[test]
fn a_save_that_failed_stays_fatal_until_the_logs_are_opened_again() {
    let chain = chain();
    let (dir, mut logs) = logs_of(&chain[..3]);
    append(&mut logs, &chain[3..]);
    let job = logs.start_commit().unwrap();
    assert!(matches!(
        job.run(&[section(1, 99, None)]),
        Err(LogError::Section { .. })
    ));

    assert!(matches!(logs.start_commit(), Err(LogError::Committing)));
    assert!(matches!(
        logs.cut_to(Height(1), &[]),
        Err(LogError::Committing)
    ));

    drop(logs);
    let mut logs = open(dir.path()).unwrap();
    read_all(&logs, &chain[..3]).unwrap();
    logs.commit(&[]).unwrap();
}

#[test]
fn a_save_or_cut_that_leaves_a_part_out_is_refused_and_named() {
    let chain = long_chain(300);
    let (dir, mut logs) = logs_of(&chain);
    let ids = logs.addresses();
    // Part 2 still replays from far back.
    let both = [section(1, 300, ids), section(2, 150, None)];
    logs.commit(&both).unwrap();
    let before = files(dir.path());
    let one = [section(1, 300, ids), section(3, 300, None)];

    let result = logs.commit(&one);
    assert!(
        matches!(result, Err(LogError::Section { part: 2, .. })),
        "{result:?}"
    );
    let result = logs.cut_to(Height(298), &[section(1, 299, None)]);
    assert!(
        matches!(result, Err(LogError::PartRefusesCut { part: 2, .. })),
        "{result:?}"
    );
    let result = logs.start_commit().unwrap().run(&one);
    assert!(
        matches!(result, Err(LogError::Section { part: 2, .. })),
        "{result:?}"
    );
    drop(logs);
    assert_eq!(files(dir.path()), before);

    let mut logs = open(dir.path()).unwrap();
    // A part the last list did not have is fine.
    logs.commit(&[both[0].clone(), both[1].clone(), one[1].clone()])
        .unwrap();
    assert_eq!(
        logs.coins(Height(150)).unwrap().unwrap().created,
        chain[150].created
    );
}

#[test]
fn a_section_asking_for_what_is_deleted_is_refused_and_named() {
    let chain = long_chain(300);
    let (dir, mut logs) = logs_of(&chain);
    let ids = logs.addresses();
    logs.commit(&[section(4, 300, ids)]).unwrap();
    let before = files(dir.path());

    for behind in [section(4, 0, ids), section(4, 300, 0)] {
        let result = logs.cut_to(Height(298), std::slice::from_ref(&behind));
        assert!(
            matches!(result, Err(LogError::PartRefusesCut { part: 4, .. })),
            "{result:?}"
        );
        let result = logs.start_commit().unwrap().run(&[behind]);
        assert!(
            matches!(result, Err(LogError::Section { part: 4, .. })),
            "{result:?}"
        );
        drop(logs);
        assert_eq!(files(dir.path()), before);
        logs = open(dir.path()).unwrap();
    }
    drop(logs);

    // A list that says so all the same is refused when opened.
    let bytes = fs::read(dir.path().join("list")).unwrap();
    for behind in [section(4, 0, ids), section(4, 300, 0)] {
        let mut list = List::decode(&bytes).unwrap();
        list.sections = vec![behind];
        fs::write(dir.path().join("list"), list.encode().unwrap()).unwrap();
        for result in [
            open(dir.path()).map(drop),
            Snapshot::open_with(dir.path(), SEGMENT).map(drop),
        ] {
            assert!(
                matches!(result, Err(LogError::Section { part: 4, .. })),
                "{result:?}"
            );
        }
    }
}

#[test]
fn a_crash_during_a_save_leaves_the_old_state_or_the_frozen_one() {
    let chain = chain();
    for (renamed, kept) in [(false, 3), (true, 5)] {
        let (expected, _) = logs_of(&chain[..kept]);
        let (dir, mut logs) = logs_of(&chain[..3]);
        append(&mut logs, &chain[3..5]);
        let job = logs.start_commit().unwrap();
        append(&mut logs, &chain[5..]);
        // The process ends before the save writes anything, or right after
        // the rename of the list.
        if renamed {
            job.run(&[]).unwrap();
        } else {
            drop(job);
        }
        drop(logs);

        let logs = open(dir.path()).unwrap();

        read_all(&logs, &chain[..kept]).unwrap();
        assert_eq!(files(dir.path()), files(expected.path()), "{renamed}");
    }
}

#[test]
fn the_new_tip_of_a_full_depth_reorg_may_have_no_coins_left() {
    let mut deleted = 0;

    // The segments fall differently at each length.
    for len in 250..270 {
        let chain = long_chain(len);
        let (dir, mut logs) = logs_of(&chain);
        let ids = logs.addresses();
        logs.commit(&[section(1, len, ids)]).unwrap();
        let last = Height(len - 101);
        // It replays nothing: the coins of the new tip may be gone.
        logs.cut_to(last, &[section(1, last.0 + 1, None)]).unwrap();
        drop(logs);

        let logs = open(dir.path()).unwrap();
        let reader = Snapshot::open_with(dir.path(), SEGMENT).unwrap();

        assert_eq!(logs.blocks(), len - 100);
        assert_eq!(
            reader.links_block(last).unwrap().unwrap(),
            small(last.0).links
        );
        deleted += u32::from(matches!(logs.coins(last), Err(LogError::NotKept { .. })));
    }

    assert!(deleted > 0);
}

/// A process of its own running one of the `child_` tests.
fn child(test: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", &format!("tests::{test}"), "--nocapture"])
        .stdout(Stdio::piped());

    command
}

/// The variables that make [`child_that_reads`] run.
const READER_DIR: &str = "SATOSCOPE_LOGS_READER_DIR";
const STOP_FILE: &str = "SATOSCOPE_LOGS_STOP_FILE";
/// Made by the reader once it has read, so that the writer starts beside it.
const READY_FILE: &str = "SATOSCOPE_LOGS_READY_FILE";

/// Opens the logs and checks what they say against what each hash says must
/// be there.
fn read_once(dir: &Path) -> Result<(), LogError> {
    let logs = Snapshot::open_with(dir, SEGMENT)?;
    let mut next_id = None;

    // The last 80 blocks are never deleted here.
    for height in logs.blocks().saturating_sub(80)..logs.blocks() {
        let height = Height(height);
        let record = logs.block(height)?.unwrap();
        let model = seeded(record.hash[0]);
        assert_eq!(record.hash, model.hash);
        if let Some(next_id) = next_id {
            assert_eq!(record.first_addr_id.0, next_id);
        }
        next_id = Some(record.first_addr_id.0 + u32::try_from(model.new_addresses.len()).unwrap());
        assert_eq!(logs.links_block(height)?.unwrap(), model.links);
        assert_eq!(
            logs.links(height, TxIndex(0))?.as_ref(),
            model.links.first()
        );
        assert_eq!(logs.new_addresses(height)?.unwrap(), model.new_addresses);
        let coins = logs.coins(height)?.unwrap();
        assert_eq!(coins.created, model.created);
        assert_eq!(coins.spent, model.spent);
    }
    for day in logs.days(Day(0)..Day(u32::MAX)) {
        let day = day?;
        assert_eq!(day, frame(day.day.0, day.last_height.0));
    }

    Ok(())
}

/// Run by the test below, in a process of its own.
#[test]
fn child_that_reads() {
    let Some(dir) = std::env::var_os(READER_DIR) else {
        return;
    };
    let stop = PathBuf::from(std::env::var_os(STOP_FILE).unwrap());
    let ready = PathBuf::from(std::env::var_os(READY_FILE).unwrap());
    let started = Instant::now();
    let (mut right, mut reorged) = (0, 0);

    loop {
        // Looked at first, so that the last read comes after the last write.
        let done = stop.exists() || started.elapsed() >= Duration::from_secs(120);
        match read_once(Path::new(&dir)) {
            Ok(()) => right += 1,
            Err(LogError::Reorged | LogError::ListChanged) => reorged += 1,
            Err(error) => panic!("{error}"),
        }
        fs::write(&ready, []).unwrap();
        if done {
            break;
        }
    }

    println!("{right} reads were right, {reorged} were thrown away");
    assert!(right > 0);
}

#[test]
fn a_reader_in_another_process_is_right_or_told_of_the_reorg() {
    let (dir, mut logs) = logs_of(&long_chain(150));
    let beside = tempfile::tempdir().unwrap();
    let stop = beside.path().join("stop");
    let ready = beside.path().join("ready");
    let mut reader = child("child_that_reads")
        .env(READER_DIR, dir.path())
        .env(STOP_FILE, &stop)
        .env(READY_FILE, &ready)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready.exists() && reader.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the reader reads nothing");
        thread::sleep(Duration::from_millis(1));
    }
    let (mut branch, mut day) = (0, 0);
    let append = |logs: &mut Logs, branch, count| {
        for height in logs.blocks()..logs.blocks() + count {
            logs.append(on_branch(height, branch).block()).unwrap();
        }
    };

    for round in 0..200 {
        // A part that is a few blocks behind: files of the coin and address
        // logs go all the time.
        let behind = logs.blocks() - 10;
        let ids = logs.block(Height(behind)).unwrap().unwrap().first_addr_id.0;
        let held = [section(1, behind, ids)];

        append(&mut logs, branch, 3);
        let job = logs.start_commit().unwrap();
        let sections = held.clone();
        let save = thread::spawn(move || job.run(&sections).unwrap());
        append(&mut logs, branch, 2);
        logs.finish_commit(save.join().unwrap()).unwrap();

        if round % 7 == 3 {
            let last = Height(logs.blocks() - 2 - round % 5);
            logs.cut_to(last, &held).unwrap();
            branch += 1;
        }
        if round % 25 == 0 {
            day += 1;
            let counted = logs.blocks() - 102;
            logs.append_day(&frame(day, counted)).unwrap();
        }
    }
    fs::write(&stop, []).unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    while reader.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            reader.kill().unwrap();
            panic!("the reader hangs");
        }
        thread::sleep(Duration::from_millis(10));
    }
    let output = reader.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{said}");
}

/// The variable that makes [`child_that_appends_and_commits`] run.
const CHILD_DIR: &str = "SATOSCOPE_LOGS_CHILD_DIR";

/// Run by the test below, in a process of its own that gets killed.
#[test]
fn child_that_appends_and_commits() {
    let Some(dir) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let mut logs = open(Path::new(&dir)).unwrap();

    // Work enough to be killed in, however many runs came before.
    let end = logs.blocks() + 600;
    while logs.blocks() < end {
        for height in logs.blocks()..logs.blocks() + 3 {
            logs.append(small(height).block()).unwrap();
        }
        let sections = [section(1, logs.blocks(), logs.addresses())];
        let job = logs.start_commit().unwrap();
        let save = thread::spawn(move || job.run(&sections).unwrap());
        // These land while it runs.
        for height in logs.blocks()..logs.blocks() + 2 {
            logs.append(small(height).block()).unwrap();
        }
        logs.finish_commit(save.join().unwrap()).unwrap();
        // Now and then a reorg of one block.
        if logs.blocks().is_multiple_of(9) {
            let last = Height(logs.blocks() - 2);
            let first = logs.block(last).unwrap().unwrap().first_addr_id;
            logs.cut_to(last, &[section(1, last.0, first.0)]).unwrap();
        }
    }
}

#[test]
fn a_process_killed_at_any_moment_leaves_a_committed_state() {
    let (dir, logs) = logs_of(&[]);
    drop(logs);

    let blocks = || loop {
        match Snapshot::open_with(dir.path(), SEGMENT) {
            Ok(snapshot) => break snapshot.blocks(),
            // The child committed again while the files were opened.
            Err(LogError::ListChanged) => {}
            Err(error) => panic!("{error}"),
        }
    };
    for run in 1..40 {
        let before = blocks();
        let mut child = child("child_that_appends_and_commits")
            .env(CHILD_DIR, dir.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // Every other run is killed only after it has committed, however
        // slow the disk is.
        let deadline = Instant::now() + Duration::from_secs(30);
        while run % 2 == 0 && blocks() == before && child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the child commits nothing");
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_millis(3 + run * 7 % 23));
        // It may have finished, but it must not have failed.
        let ended = child.try_wait().unwrap();
        assert!(ended.is_none_or(|status| status.success()), "{ended:?}");
        child.kill().unwrap();
        child.wait().unwrap();

        let logs = open(dir.path()).unwrap();
        for height in logs.blocks().saturating_sub(90)..logs.blocks() {
            let (model, height) = (small(height), Height(height));
            assert_eq!(logs.links_block(height).unwrap().unwrap(), model.links);
            assert_eq!(logs.coins(height).unwrap().unwrap().created, model.created);
            assert_eq!(
                logs.new_addresses(height).unwrap().unwrap(),
                model.new_addresses
            );
        }
    }

    assert!(open(dir.path()).unwrap().blocks() > 0);
}

/// The variable that makes [`child_under_faults`] run.
const FAULTS_DIR: &str = "SATOSCOPE_LOGS_FAULTS_DIR";

/// The blocks in the logs at each commit of [`saves_and_a_reorg`], the one it
/// starts from first. No two are alike.
const COMMITS: [u32; 5] = [110, 113, 115, 111, 114];

/// The sections of a part that is ten blocks behind.
fn behind(logs: &Logs) -> [Section; 1] {
    let height = logs.blocks() - 10;
    let first = logs.block(Height(height)).unwrap().unwrap().first_addr_id;

    [section(1, height, first.0)]
}

/// The variable that keeps blocks from landing while a save runs.
const NONE_LATE: &str = "SATOSCOPE_LOGS_FAULTS_NONE_LATE";

/// What the logs of the scenario should hold: the branch of the block at
/// each height, and whether the day is written.
#[derive(Clone)]
struct Held {
    branches: Vec<u32>,
    day: bool,
}

/// What the scenario has done so far.
struct Scenario {
    logs: Logs,
    /// What the calls that succeeded have appended and cut.
    appended: Held,
    /// What was appended when the last save that succeeded started.
    saved: Held,
    /// Whether blocks land while a save runs.
    late: bool,
    /// The blocks a reorg under way leaves.
    cutting: Option<usize>,
}

impl Scenario {
    fn append(&mut self, heights: std::ops::Range<u32>, branch: u32) -> Result<(), LogError> {
        for height in heights {
            self.logs.append(on_branch(height, branch).block())?;
            self.appended.branches.push(branch);
        }

        Ok(())
    }

    /// Two saves, the second with blocks landing while it runs, a reorg and
    /// a save of the new branch.
    fn run(&mut self) -> Result<(), LogError> {
        self.append(110..113, 0)?;
        self.logs.append_day(&frame(3, 5))?;
        self.appended.day = true;
        let held = behind(&self.logs);
        self.logs.commit(&held)?;
        self.saved = self.appended.clone();

        self.append(113..115, 0)?;
        let held = behind(&self.logs);
        let job = self.logs.start_commit()?;
        let frozen = self.appended.clone();
        if self.late {
            self.append(115..117, 0)?;
        }
        let done = job.run(&held)?;
        self.logs.finish_commit(done)?;
        self.saved = frozen;

        self.cutting = Some(111);
        self.logs.cut_to(Height(110), &held)?;
        self.cutting = None;
        self.appended.branches.truncate(111);
        self.saved = self.appended.clone();

        self.append(111..114, 1)?;
        self.logs.commit(&held)?;
        self.saved = self.appended.clone();

        Ok(())
    }
}

/// Every read of `logs` answers as `held`, or says it cannot.
fn right_or_refused(logs: &Snapshot, held: &Held) {
    let blocks = u32::try_from(held.branches.len()).unwrap();
    assert_eq!(logs.blocks(), blocks);

    for height in blocks - 40..blocks {
        let model = on_branch(height, held.branches[height as usize]);
        let height = Height(height);
        if let Ok(record) = logs.block(height) {
            assert_eq!(record.unwrap().hash, model.hash, "{height:?}");
        }
        if let Ok(links) = logs.links_block(height) {
            assert_eq!(links.unwrap(), model.links, "{height:?}");
        }
        if let Ok(row) = logs.links(height, TxIndex(0)) {
            assert_eq!(row.as_ref(), model.links.first(), "{height:?}");
        }
        if let Ok(coins) = logs.coins(height) {
            assert_eq!(coins.unwrap().created, model.created, "{height:?}");
        }
        if let Ok(hashes) = logs.new_addresses(height) {
            assert_eq!(hashes.unwrap(), model.new_addresses, "{height:?}");
        }
    }
    if let Ok(day) = logs.day(Day(3)) {
        assert_eq!(day, held.day.then(|| frame(3, 5)));
    }
}

/// Run by the tests below, with faults injected.
#[test]
fn child_under_faults() {
    let Some(dir) = std::env::var_os(FAULTS_DIR) else {
        return;
    };
    // 5 is the input/output error of a refused change.
    let injected = |error: &std::io::Error| {
        error.kind() == ErrorKind::StorageFull || error.raw_os_error() == Some(5)
    };
    let logs = match open(Path::new(&dir)) {
        Err(LogError::Io(error)) if injected(&error) => return,
        logs => logs.unwrap(),
    };
    let start = Held {
        branches: vec![0; COMMITS[0] as usize],
        day: false,
    };
    let mut scenario = Scenario {
        logs,
        appended: start.clone(),
        saved: start,
        late: std::env::var_os(NONE_LATE).is_none(),
        cutting: None,
    };

    match scenario.run() {
        Ok(()) => {}
        Err(LogError::Io(error)) if injected(&error) => {}
        Err(error) => panic!("{error}"),
    }
    // Right after the failure, before anything is opened again. A reorg that
    // failed may have been committed before it did.
    if let Some(cut) = scenario.cutting
        && scenario.logs.blocks() as usize == cut
    {
        scenario.appended.branches.truncate(cut);
    }
    right_or_refused(&scenario.logs, &scenario.appended);
    right_or_refused(&scenario.logs.snapshot(), &scenario.saved);
}

/// Runs the scenario on a copy of `saved` with a fault, and returns the copy.
fn faulty(saved: &BTreeMap<PathBuf, Vec<u8>>, fault: Fault, late: bool) -> (TempDir, faults::Run) {
    let dir = tempfile::tempdir().unwrap();
    for sub in ["addrs", "coins"] {
        fs::create_dir(dir.path().join(sub)).unwrap();
    }
    for (name, bytes) in saved {
        fs::write(dir.path().join(name), bytes).unwrap();
    }
    let mut command = child("child_under_faults");
    command.env(FAULTS_DIR, dir.path());
    if !late {
        command.env(NONE_LATE, "1");
    }
    let run = faults::run(dir.path(), fault, &mut command);
    assert!(run.stopped() || run.status.success(), "{}", run.output);

    (dir, run)
}

/// Which commit of the scenario the logs hold, after checking that they hold
/// it whole, for a reader and then for a writer that goes on.
fn commit_held(dir: &Path) -> usize {
    let check = |logs: &Snapshot| {
        let blocks = logs.blocks();
        let commit = COMMITS.iter().position(|&held| held == blocks).unwrap();
        for height in blocks - 40..blocks {
            let branch = u32::from(commit == 4 && height > 110);
            let model = on_branch(height, branch);
            let height = Height(height);
            assert_eq!(logs.links_block(height).unwrap().unwrap(), model.links);
            assert_eq!(logs.coins(height).unwrap().unwrap().created, model.created);
            assert_eq!(
                logs.new_addresses(height).unwrap().unwrap(),
                model.new_addresses
            );
        }
        let day = (commit > 0).then(|| frame(3, 5));
        assert_eq!(logs.day(Day(3)).unwrap(), day);

        commit
    };

    let read = check(&Snapshot::open_with(dir, SEGMENT).unwrap());
    let mut logs = open(dir).unwrap();
    assert_eq!(check(&logs), read);
    logs.append(small(logs.blocks()).block()).unwrap();
    let held = logs.sections().to_vec();
    logs.commit(&held).unwrap();

    read
}

fn saved_start() -> BTreeMap<PathBuf, Vec<u8>> {
    let (dir, logs) = logs_of(&long_chain(COMMITS[0]));
    drop(logs);

    files(dir.path())
}

#[test]
fn a_save_and_a_reorg_sync_in_the_order_a_power_cut_needs() {
    // What lands while a save runs is left for the next one to sync, which
    // the check cannot tell apart, so nothing does here.
    let (dir, run) = faulty(&saved_start(), Fault::None, false);

    run.assert_synced_around("list");
    assert_eq!(commit_held(dir.path()), 4);
}

/// Notes the call a fault came at, and the folder or file it was under.
fn note_hit(hits: &mut BTreeSet<(String, String)>, dir: &Path, run: &faults::Run) {
    if let Some((call, file)) = &run.hit {
        let file = file.strip_prefix(dir.canonicalize().unwrap()).unwrap();
        // Nothing is first of the logs' own folder, which is synced too.
        let first = file.components().next().map_or(".".into(), |part| {
            part.as_os_str().to_string_lossy().into_owned()
        });
        hits.insert((call.clone(), first));
    }
}

/// The segments of 256 bytes roll and are deleted in the scenario, and a
/// fault came at both.
fn assert_segments_hit(hits: &BTreeSet<(String, String)>) {
    for folder in ["addrs", "coins"] {
        for call in ["create", "delete"] {
            let hit = (call.to_owned(), folder.to_owned());
            assert!(hits.contains(&hit), "{hit:?} is not in {hits:?}");
        }
    }
}

#[test]
fn stopped_before_any_disk_change_the_logs_hold_a_commit() {
    let saved = saved_start();
    let mut held = 0;
    let mut hits = BTreeSet::new();

    for change in 1.. {
        let (dir, run) = faulty(&saved, Fault::StopBefore(change), true);
        note_hit(&mut hits, dir.path(), &run);
        let commit = commit_held(dir.path());
        // Later stops never leave an earlier commit.
        assert!(commit >= held, "change {change}");
        held = commit;
        if !run.stopped() {
            break;
        }
    }

    assert_eq!(held, 4);
    assert_segments_hit(&hits);
}

#[test]
fn a_refused_disk_change_leaves_a_commit_and_no_wrong_answer() {
    let saved = saved_start();
    let mut held = 0;
    let mut hits = BTreeSet::new();

    for change in 1.. {
        let (dir, run) = faulty(&saved, Fault::Refuse(change), true);
        note_hit(&mut hits, dir.path(), &run);
        let commit = commit_held(dir.path());
        assert!(commit >= held, "change {change}");
        held = commit;
        if !run.changes.contains(&Change::Refused) {
            break;
        }
    }

    assert_eq!(held, 4);
    assert_segments_hit(&hits);
}

#[test]
fn a_disk_that_fills_leaves_a_commit() {
    let saved = saved_start();
    let mut held = 0;

    // Every eleventh byte falls in each file and each kind of write.
    for room in (0..).step_by(11) {
        let (dir, run) = faulty(&saved, Fault::DiskFull(room), true);
        let commit = commit_held(dir.path());
        assert!(commit >= held, "room {room}");
        held = commit;
        if !run.changes.contains(&Change::Full) {
            break;
        }
    }

    assert_eq!(held, 4);
}

/// The bytes written in hex, spaces and new lines aside.
fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| u8::try_from(c.to_digit(16).unwrap()).unwrap())
        .collect();

    digits
        .chunks(2)
        .map(|pair| pair[0] << 4 | pair[1])
        .collect()
}

// The tests below write the examples of `docs/engine-file-formats.md` and
// compare them with bytes copied from the document into the tests. So a change
// of a format in the code fails here. A change of the document alone goes
// unnoticed: nothing reads it.

#[test]
fn the_list_of_the_format_document() {
    // The section of a table with one file, the example of its section 3.2.
    let table = hex("01 00000019 0000000000000001 00000001
                     00000000 00000001 00000000 00000001
                     0000000000000000 0000000000000065 2c6f7ac2");
    let list = List {
        marks: Marks {
            blocks: 8,
            links_len: 62,
            coins_len: 60,
            addresses: 1,
            days_len: 60,
        },
        cuts: 1,
        coins_start: 0,
        addrs_start: 0,
        sections: vec![Section {
            part: 1,
            replay_from: 3,
            keep_id: None,
            bytes: table.clone(),
        }],
    };
    let mut wanted = hex("5341544f4c495354 00000002 0000000000000001
                          00000008
                          000000000000003e
                          0000000000000000
                          000000000000003c
                          00000000 00000001
                          000000000000003c
                          00000001
                          01 00000003 00 00000000 00000035");
    wanted.extend(table);
    wanted.extend(hex("0229f61a"));

    assert_eq!(list.encode().unwrap(), wanted);
}

#[test]
fn the_list_of_empty_logs_of_the_format_document() {
    let mut wanted = hex("5341544f4c495354 00000002");
    wanted.resize(68, 0);
    wanted.extend(hex("79f3a925"));

    let dir = tempfile::tempdir().unwrap();
    drop(Logs::create(dir.path()).unwrap());

    assert_eq!(fs::read(dir.path().join("list")).unwrap(), wanted);
}

#[test]
fn a_list_of_the_format_before_is_refused_by_name() {
    // The empty list of format 1, whole and with its checksum right.
    let mut old = hex("5341544f4c495354 00000001");
    old.resize(68, 0);
    old.extend(hex("f2882e8c"));

    let dir = tempfile::tempdir().unwrap();
    drop(Logs::create(dir.path()).unwrap());
    fs::write(dir.path().join("list"), old).unwrap();

    let Err(error) = Snapshot::open(dir.path()) else {
        panic!("an old list was read");
    };
    let told = error.to_string();
    assert!(told.contains("a list of another format"), "{told}");
}

#[test]
fn the_block_record_of_the_format_document() {
    let record = BlockRecord {
        hash: [0x11; 32],
        header_time: 1_700_000_000,
        bits: 0x1d00_ffff,
        first_addr_id: AddrId(5),
        links_offset: 1200,
        coins_offset: 3000,
        addr_checksum: 0xaabb_ccdd,
    };
    let mut wanted = vec![0x11; 32];
    wanted.extend(hex("6553f100 1d00ffff 00000005 00000000000004b0
                       0000000000000bb8 aabbccdd d01bd075"));

    assert_eq!(record.encode(Height(7)).to_vec(), wanted);
}

#[test]
fn the_links_frame_of_the_format_document() {
    let entry = |addr_id, amount| LinksEntry {
        addr_id: AddrId(addr_id),
        amount,
    };
    let rows = [
        LinksValue {
            inputs: Vec::new(),
            outputs: vec![entry(1, 50)],
        },
        LinksValue {
            inputs: vec![entry(1, 20)],
            outputs: vec![entry(2, 15)],
        },
    ];
    let wanted = hex("00000002
                      0000003e
                      00b95289
                      10 00000000 00000001 0000000000000032
                      1c 00000001 00000001 0000000000000014
                         00000002 000000000000000f
                      f8376fed");

    assert_eq!(encode_links(Height(7), &rows).unwrap(), wanted);
}

#[test]
fn the_coin_frame_of_the_format_document() {
    let coin = (
        UtxoKey {
            txid: [0xaa; 32],
            vout: 0,
        },
        UtxoValue {
            addr_id: AddrId(1),
            amount: 50,
        },
    );
    let mut wanted = hex("00000001 00000000");
    wanted.extend([0xaa; 32]);
    wanted.extend(hex("00000000 00000001 0000000000000032 e4a6a690"));

    assert_eq!(encode_coins(Height(7), &[coin], &[]).unwrap(), wanted);
}

#[test]
fn the_day_frames_of_the_format_document() {
    let value = DayRollupValue {
        as_input: 0,
        as_output: 1,
    };
    let record = DayRecord {
        day: Day(20_000),
        last_height: Height(700),
        rows: vec![(AddrId(1), value)],
        miners: vec![AddrId(1)],
    };
    let edges = DayLinks::Edges(vec![(AddrId(1), AddrId(2), 3), (AddrId(2), AddrId(5), 1)]);
    let big = DayLinks::Big(vec![(Height(650), TxIndex(4))]);
    let wanted = hex("00004e20 000002bc 03 00 00000018 034be3e7
                      00000001 00000002 00000003
                      00000002 00000005 00000001 499441dc
                      00004e20 000002bc 04 00 00000008 955cd825
                      0000028a 00000004 1962c65b
                      00004e20 000002bc 01 00 0000000c 0f031354
                      00000001 00000000 00000001 b945d9a8
                      00004e20 000002bc 02 01 00000004 8977efed
                      00000001 fd24441d");

    let frames: Vec<u8> = [
        encode_day_links(record.day, record.last_height, &edges),
        encode_day_links(record.day, record.last_height, &big),
        encode_day(&record),
    ]
    .into_iter()
    .flat_map(Option::unwrap)
    .collect();

    assert_eq!(frames, wanted);
}
