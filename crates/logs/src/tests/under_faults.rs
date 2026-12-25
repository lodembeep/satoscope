//! The logs under crashes, refused writes and a full disk. Only on Linux,
//! where the `faults` crate works.

use std::collections::BTreeSet;
use std::io::ErrorKind;

use faults::{Change, Fault};

use super::*;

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
    let mut command = child("under_faults::child_under_faults");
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
