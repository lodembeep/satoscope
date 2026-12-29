//! The grouping the list names (#27), and the rebuild of the next one on a
//! thread of its own.
//!
//! A rebuild takes its memory from the sync's address cache alone, which
//! nothing waits on: the system's part is the room a day being written grows
//! into. It is prepared first, which lowers the cache's share, and started
//! once the sync says its cache is that small, so the total never passes the
//! limit. If the share does not hold it, it is refused. The save after it is
//! done names it in the list, and deletes the folder of the one before.
//! Dropping the writer stops it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use codec::coinjoin::{DEFAULT_COINJOIN_MIN, FILTER_VERSION};
use codec::primitives::Height;
use codec::records::rollups::Day;
use logs::{LogError, Section, Snapshot};

use crate::Error;
use crate::background::Job;
use crate::clusters::{self, Built, GroupFiles, Groups, GroupsError, Target};

/// The part of the grouping in the list.
pub(crate) const CLUSTERS: u8 = 4;

/// The folder of the groupings.
pub(crate) const FOLDER: &str = "clusters";

/// The wait before a rebuild that a reorg stopped starts over.
const RETRY: Duration = Duration::from_millis(100);

/// The grouping a list names. [`clusters::Groups`] reads its files, in
/// the folder `clusters` of the engine's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listed {
    /// The last block grouped.
    pub through: Height,

    /// The version of the rule that made it.
    pub rule: u32,

    /// The `CoinJoin` limit it was made with.
    pub coinjoin_min: u32,

    /// Its files.
    pub files: GroupFiles,
}

impl Listed {
    fn encode(self) -> Vec<u8> {
        let files = self.files;
        [
            &files.number.to_be_bytes()[..],
            &self.through.0.to_be_bytes(),
            &self.rule.to_be_bytes(),
            &self.coinjoin_min.to_be_bytes(),
            &files.addresses.to_be_bytes(),
            &files.members.to_be_bytes(),
            // No day is u32::MAX.
            &files.covered.map_or(u32::MAX, |day| day.0).to_be_bytes(),
            &files.day_rows.to_be_bytes(),
        ]
        .concat()
    }

    /// The grouping the sections of a list name, if they name one.
    pub(crate) fn of(sections: &[Section]) -> Result<Option<Self>, GroupsError> {
        let Some(section) = sections.iter().find(|section| section.part == CLUSTERS) else {
            return Ok(None);
        };
        let Some((number, rest)) = section.bytes.split_first_chunk() else {
            return Err(GroupsError::Entry);
        };
        let (fields, extra) = rest.as_chunks();
        let ([through, rule, limit, addresses, members, covered, high, low], []) = (fields, extra)
        else {
            return Err(GroupsError::Entry);
        };

        Ok(Some(Self {
            through: Height(u32::from_be_bytes(*through)),
            rule: u32::from_be_bytes(*rule),
            coinjoin_min: u32::from_be_bytes(*limit),
            files: GroupFiles {
                number: u64::from_be_bytes(*number),
                addresses: u32::from_be_bytes(*addresses),
                members: u32::from_be_bytes(*members),
                covered: Some(u32::from_be_bytes(*covered))
                    .filter(|&day| day != u32::MAX)
                    .map(Day),
                day_rows: u64::from(u32::from_be_bytes(*high)) << 32
                    | u64::from(u32::from_be_bytes(*low)),
            },
        }))
    }
}

/// What a save writes of the grouping.
pub(crate) struct Named {
    bytes: Vec<u8>,

    /// The folder of the grouping this one replaces, to delete once the
    /// list is written.
    replaced: Option<PathBuf>,
}

impl Named {
    /// Its section. It needs no log of its own, so it asks for the blocks
    /// the coins ask for, and none older is kept for it.
    pub(crate) fn section(&self, replay_from: u32) -> Section {
        Section {
            part: CLUSTERS,
            replay_from,
            keep_id: None,
            bytes: self.bytes.clone(),
        }
    }

    /// Deletes what it replaced. A reader that has the files open goes on
    /// reading them.
    pub(crate) fn delete_replaced(self) -> io::Result<()> {
        match self.replaced.map(fs::remove_dir_all) {
            Some(Err(error)) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}

/// A rebuild that has its memory set aside and is not started.
struct Plan {
    saved: Snapshot,
    target: Target,
    ram_bytes: u64,
}

/// Tells a rebuild to stop, on demand or when dropped.
struct Stop(Arc<AtomicBool>);

impl Stop {
    fn set(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    fn told(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        self.set();
    }
}

/// A rebuild under way.
struct Rebuild {
    // Before the job, whose drop waits for the thread.
    stop: Stop,
    job: Job<Result<Built, GroupsError>>,
    target: Target,
    ram_bytes: u64,
}

/// The writer's side of the groupings of a folder.
pub(crate) struct Grouping {
    /// The folder of the engine.
    dir: PathBuf,

    /// The one the last save named, or the save under way names.
    listed: Option<Listed>,

    /// Built, for the next save to name.
    ready: Option<Listed>,

    planned: Option<Plan>,

    running: Option<Rebuild>,

    /// The number the next one gets.
    next: u64,

    /// What the last rebuild made, or why it made nothing, until asked.
    done: Option<Result<Built, Error>>,

    /// Holds the next rebuild until it is told to go.
    #[cfg(test)]
    pub(crate) gate: Option<std::sync::mpsc::Receiver<()>>,

    /// Holds the next rebuild once its files are written, whatever it is
    /// told: it says it is there, and waits.
    #[cfg(test)]
    pub(crate) end: Option<EndGate>,

    /// Holds the next rebuild each time it is about to count days, the same
    /// way, until the other end is dropped.
    #[cfg(test)]
    pub(crate) days: Option<EndGate>,
}

/// The two ends of [`Grouping::end`].
#[cfg(test)]
pub(crate) type EndGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

impl Grouping {
    /// The groupings of the engine's folder, whose list has `sections`.
    /// Deletes the folders of those it does not name, which a crash or a
    /// failed rebuild left.
    pub(crate) fn open(dir: &Path, sections: &[Section]) -> Result<Self, Error> {
        let listed = Listed::of(sections)?;
        let keep = listed.map(|listed| listed.files.number.to_string());
        match fs::read_dir(dir.join(FOLDER)) {
            Ok(folders) => {
                for folder in folders {
                    let folder = folder?;
                    if folder.file_name().to_str() != keep.as_deref() {
                        fs::remove_dir_all(folder.path())?;
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        Ok(Self {
            dir: dir.to_path_buf(),
            listed,
            ready: None,
            planned: None,
            running: None,
            next: listed.map_or(1, |listed| listed.files.number + 1),
            done: None,
            #[cfg(test)]
            gate: None,
            #[cfg(test)]
            end: None,
            #[cfg(test)]
            days: None,
        })
    }

    /// The memory set aside for the rebuild prepared or under way, or 0.
    pub(crate) fn bytes(&self) -> u64 {
        let planned = self.planned.as_ref().map(|plan| plan.ram_bytes);
        let running = self.running.as_ref().map(|running| running.ram_bytes);

        planned.or(running).unwrap_or(0)
    }

    pub(crate) fn planned(&self) -> bool {
        self.planned.is_some()
    }

    /// The `CoinJoin` limit of the groups the last save named, or the
    /// default if there are none.
    pub(crate) fn coinjoin_min(&self) -> u32 {
        self.listed
            .map_or(DEFAULT_COINJOIN_MIN, |listed| listed.coinjoin_min)
    }

    /// The `CoinJoin` limit of the groups listed, if there are any.
    pub(crate) fn grouped_coinjoin_min(&self) -> Option<u32> {
        self.listed.map(|listed| listed.coinjoin_min)
    }

    /// The `CoinJoin` limit of the grouping prepared, under way or waiting
    /// for a save, if there is one. One told to stop is not.
    pub(crate) fn pending_coinjoin_min(&self) -> Option<u32> {
        let planned = self.planned.as_ref().map(|plan| plan.target.coinjoin_min);
        let running = self
            .running
            .as_ref()
            .filter(|running| !running.stop.told())
            .map(|running| running.target.coinjoin_min);
        let ready = self.ready.map(|ready| ready.coinjoin_min);

        planned.or(running).or(ready)
    }

    /// Whether a grouping is under way or waits for a save to name it, so
    /// that no other can be prepared.
    pub(crate) fn busy(&self) -> bool {
        self.running.is_some() || self.ready.is_some()
    }

    /// Prepares to group what is `saved`, taking half of the `cache` bytes
    /// there are, or what it needs if that is more. Says whether one is
    /// prepared: not if there is nothing to do. Not to be called while
    /// [`Grouping::busy`].
    pub(crate) fn plan(
        &mut self,
        saved: Snapshot,
        cache: u64,
        coinjoin_min: u32,
    ) -> Result<bool, Error> {
        if let Some(plan) = &mut self.planned {
            plan.target.coinjoin_min = coinjoin_min;
            return Ok(true);
        }
        let Some(through) = clusters::highest(saved.blocks()) else {
            return Ok(false);
        };
        // Days written since the grouping was made count too.
        let covered = clusters::covered(&saved, through)?;
        let done = |listed: Listed| {
            listed.through >= through
                && listed.rule == FILTER_VERSION
                && listed.coinjoin_min == coinjoin_min
                && listed.files.covered >= covered
        };
        if self.listed.is_some_and(done) {
            return Ok(false);
        }
        let addresses = clusters::addresses_through(&saved, through)?;
        let needed = clusters::ram_needed(addresses);
        if cache < needed {
            return Err(GroupsError::TooLittle {
                addresses,
                needed,
                ram: cache,
            }
            .into());
        }
        self.planned = Some(Plan {
            saved,
            target: Target {
                through,
                addresses,
                coinjoin_min,
            },
            ram_bytes: (cache / 2).max(needed),
        });

        Ok(true)
    }

    /// Starts what is prepared, and returns the last block it takes.
    pub(crate) fn start(&mut self) -> Option<Height> {
        let Plan {
            saved,
            target,
            ram_bytes,
        } = self.planned.take()?;
        let (dir, number) = (self.dir.clone(), self.next);
        let stop = Arc::new(AtomicBool::new(false));
        let told = Arc::clone(&stop);
        #[cfg(test)]
        let gate = self.gate.take();
        #[cfg(test)]
        let end = self.end.take();
        #[cfg(test)]
        let days = self.days.take();
        let job = Job::start(move || {
            #[cfg(test)]
            if let Some((there, go)) = days {
                clusters::BEFORE_DAYS.set(Some(Box::new(move || {
                    if there.send(()).is_ok() {
                        let _ = go.recv();
                    }
                })));
            }
            #[cfg(test)]
            if let Some(gate) = gate {
                use std::sync::mpsc::TryRecvError;
                while gate.try_recv() == Err(TryRecvError::Empty) && !told.load(Ordering::Relaxed) {
                    thread::yield_now();
                }
            }
            let written = build_through(saved, &dir, target, number, ram_bytes, &told);
            #[cfg(test)]
            if let Some((there, go)) = end {
                let _ = there.send(());
                let _ = go.recv();
            }
            Ok(settle(written, &dir, number, &told))
        });
        self.running = Some(Rebuild {
            stop: Stop(stop),
            job,
            target,
            ram_bytes,
        });
        self.next += 1;

        Some(target.through)
    }

    /// Gives up what is prepared, and says whether there was something.
    pub(crate) fn give_up_plan(&mut self) -> bool {
        self.planned.take().is_some()
    }

    /// Gives up what is prepared, and tells the rebuild under way to stop.
    /// That one keeps its memory until it is collected.
    pub(crate) fn give_up(&mut self) {
        if self.give_up_plan() {
            self.done = Some(Err(GroupsError::Stopped.into()));
        }
        if let Some(running) = &self.running {
            running.stop.set();
        }
    }

    /// Whether a rebuild's thread is not done.
    pub(crate) fn runs(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|running| !running.job.is_done())
    }

    /// Takes in the rebuild if it is done, or waits for it if `wait`.
    pub(crate) fn collect(&mut self, wait: bool) {
        let Some(running) = self
            .running
            .take_if(|running| wait || running.job.is_done())
        else {
            return;
        };
        let Rebuild {
            stop: _stop,
            job,
            target,
            ..
        } = running;
        let built = job.wait().and_then(|built| built.map_err(Error::from));
        if let Ok(built) = &built {
            self.ready = Some(Listed {
                through: target.through,
                rule: FILTER_VERSION,
                coinjoin_min: target.coinjoin_min,
                files: built.files,
            });
        }
        self.done = Some(built);
    }

    /// What the last rebuild made, once.
    pub(crate) fn take_done(&mut self) -> Option<Result<Built, Error>> {
        self.done.take()
    }

    /// Why the last rebuild made nothing, once, if it did.
    pub(crate) fn take_failure(&mut self) -> Result<(), Error> {
        match self.done.take_if(|done| done.is_err()) {
            Some(Err(error)) => Err(error),
            _ => Ok(()),
        }
    }

    /// What the save that begins now writes, which names the one that is
    /// ready. `None` while there never was a grouping.
    pub(crate) fn name(&mut self) -> Option<Named> {
        let mut replaced = None;
        if let Some(ready) = self.ready.take() {
            // Naming one that is not there would delete the one before for
            // nothing. Its files are only opened, not read.
            match Groups::open(&self.dir.join(FOLDER), ready.files) {
                Ok(_) => {
                    let folder = |listed: Listed| {
                        let number = listed.files.number.to_string();
                        self.dir.join(FOLDER).join(number)
                    };
                    replaced = self.listed.replace(ready).map(folder);
                }
                Err(error) => self.done = Some(Err(error.into())),
            }
        }

        self.listed.map(|listed| Named {
            bytes: listed.encode(),
            replaced,
        })
    }
}

/// Writes grouping `number` of `target`, whose last block no reorg reaches: one
/// that cuts the logs meanwhile only makes it start over on what is saved
/// then.
fn build_through(
    mut saved: Snapshot,
    dir: &Path,
    target: Target,
    number: u64,
    ram_bytes: u64,
    stop: &AtomicBool,
) -> Result<Built, GroupsError> {
    let folder = dir.join(FOLDER);
    loop {
        let built = clusters::group(&saved, target, &folder, number, ram_bytes, stop);
        match built {
            Err(GroupsError::Logs(LogError::Reorged)) => {
                thread::sleep(RETRY);
                saved = Snapshot::open(dir)?;
            }
            built => return built,
        }
    }
}

/// What a rebuild gives: what it wrote, unless it failed or was told to
/// stop, which also deletes its folder. `stop` is read once, so that a stop
/// that comes late cannot delete the folder and leave it to be named.
fn settle(
    written: Result<Built, GroupsError>,
    dir: &Path,
    number: u64,
    stop: &AtomicBool,
) -> Result<Built, GroupsError> {
    let written = if stop.load(Ordering::Relaxed) {
        Err(GroupsError::Stopped)
    } else {
        written
    };
    if written.is_err() {
        // If this fails, the next open deletes it.
        let _ = fs::remove_dir_all(dir.join(FOLDER).join(number.to_string()));
    }

    written
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use codec::records::links::{LinksEntry, LinksValue};

    use crate::clusters::Groups;
    use crate::{AddrId, Block, Engine, Preparation, Reader};

    use super::*;

    const RAM: u64 = 1 << 30;

    fn entry(id: u32, amount: u64) -> LinksEntry {
        LinksEntry {
            addr_id: AddrId(id),
            amount,
        }
    }

    /// Appends blocks up to a chain of `blocks`. Block `h` pays two new
    /// addresses, `2h` and `2h + 1`, 10 each, and spends 5 of each of the
    /// first ones of the two blocks before together, unless 7 divides `h`.
    /// So the first addresses group in sevens, and the second ones stay
    /// alone.
    fn grow(engine: &mut Engine, blocks: u32) {
        while engine.tip().unwrap().map_or(0, |tip| tip.0 + 1) < blocks {
            let height = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
            let first = engine.next_addr_id().unwrap().0;
            let mut links = vec![LinksValue {
                inputs: Vec::new(),
                outputs: vec![entry(first, 10), entry(first + 1, 10)],
            }];
            if height >= 2 && !height.is_multiple_of(7) {
                let inputs = vec![entry(2 * height - 4, 5), entry(2 * height - 2, 5)];
                links.push(LinksValue {
                    inputs,
                    outputs: vec![entry(first + 1, 10)],
                });
            }
            let mut hashes = [[0; 32]; 2];
            for (hash, id) in hashes.iter_mut().zip(first..) {
                hash[..4].copy_from_slice(&id.to_be_bytes());
            }
            engine
                .append(Block {
                    hash: hashes[0],
                    header_time: if height < 200 {
                        height
                    } else {
                        86_400 + height
                    },
                    bits: 0,
                    links: &links,
                    sources: &vec![Vec::new(); links.len()],
                    new_addresses: &hashes,
                    created: &[],
                    spent: &[],
                })
                .unwrap();
        }
    }

    /// The grouping the folder's list names, with its files open.
    fn named(dir: &Path) -> Option<(Listed, Groups)> {
        let listed = Listed::of(Snapshot::open(dir).unwrap().sections()).unwrap()?;
        let groups = Groups::open(&dir.join(FOLDER), listed.files).unwrap();

        Some((listed, groups))
    }

    /// Says that a grouping goes through `through` and is what [`grow`]
    /// makes.
    fn check((listed, groups): &(Listed, Groups), through: u32) {
        check_groups(*listed, groups, through);
    }

    /// [`check`] of a grouping held elsewhere.
    fn check_groups(listed: Listed, groups: &Groups, through: u32) {
        assert_eq!(listed.through, Height(through));
        assert_eq!(listed.rule, FILTER_VERSION);
        assert_eq!(listed.files.addresses, 2 * (through + 1));
        // Block 6 is the first to start a group of its own, and each join of
        // the first addresses of two blocks is in the block after them.
        let group = |block: u32| {
            if block < 6 {
                0
            } else {
                (block - 6) / 7 * 7 + 6
            }
        };
        for block in 0..through {
            let found = groups.group_of(AddrId(2 * block)).unwrap();
            assert_eq!(found, AddrId(2 * group(block)), "block {block}");
            let alone = AddrId(2 * block + 1);
            assert_eq!(groups.group_of(alone).unwrap(), alone, "block {block}");
        }
    }

    /// The numbers of the folders of groupings there are.
    fn folders(dir: &Path) -> Vec<String> {
        let Ok(found) = fs::read_dir(dir.join(FOLDER)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = found
            .map(|folder| folder.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort_unstable();

        names
    }

    /// The first call: what the cache may hold, if a grouping is prepared.
    fn prepare(engine: &mut Engine, limit: u32) -> Option<u64> {
        match engine.prepare_grouping(limit).unwrap() {
            Preparation::Prepared(most) => Some(most),
            Preparation::UpToDate | Preparation::Busy => None,
        }
    }

    /// Both calls, the cache shrunk as asked.
    fn start(engine: &mut Engine) -> Option<Height> {
        let most = prepare(engine, engine.coinjoin_min())?;
        engine.start_grouping(most).unwrap()
    }

    /// Groups what is saved, and names it with a save.
    fn group(engine: &mut Engine) -> Option<Height> {
        let through = start(engine);
        engine.finish_grouping().unwrap();
        engine.save().unwrap();

        through
    }

    #[test]
    fn a_save_names_a_grouping_and_deletes_the_one_before() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        grow(&mut engine, 101);
        engine.save().unwrap();
        assert_eq!(start(&mut engine), None);

        grow(&mut engine, 150);
        engine.save().unwrap();
        // More blocks, in memory only, do not move the last block.
        grow(&mut engine, 170);
        assert_eq!(start(&mut engine), Some(Height(48)));
        let built = engine.finish_grouping().unwrap().unwrap();
        assert!(engine.finish_grouping().unwrap().is_none());
        // It waits for a save, and nothing else starts meanwhile.
        assert_eq!(start(&mut engine), None);
        assert!(named(dir.path()).is_none());
        engine.save().unwrap();

        let first = named(dir.path()).unwrap();
        check(&first, 48);
        assert_eq!(first.0.files, built.files);
        assert_eq!(folders(dir.path()), ["1"]);

        assert_eq!(group(&mut engine), Some(Height(68)));
        assert_eq!(folders(dir.path()), ["2"]);
        // What was open stays readable, and the list names the new one.
        check(&first, 48);
        check(&named(dir.path()).unwrap(), 68);
        // Nothing is left to group, and the saves go on naming it.
        assert_eq!(start(&mut engine), None);
        engine.save().unwrap();
        check(&named(dir.path()).unwrap(), 68);

        // It asks for no block the coins do not.
        let sections = engine.logs.sections().to_vec();
        let from = |part| {
            let section = sections.iter().find(|section| section.part == part);
            section.map(|section| (section.replay_from, section.keep_id))
        };
        assert_eq!(from(CLUSTERS), from(crate::unspent::COINS));

        // What a crash leaves unnamed is deleted on open.
        drop(engine);
        fs::create_dir(dir.path().join(FOLDER).join("3")).unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        assert_eq!(folders(dir.path()), ["2"]);
        grow(&mut engine, 200);
        engine.save().unwrap();
        assert_eq!(group(&mut engine), Some(Height(98)));
        assert_eq!(folders(dir.path()), ["3"]);
        check(&named(dir.path()).unwrap(), 98);
    }

    #[test]
    fn a_reorg_during_a_rebuild_makes_it_start_over() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        grow(&mut engine, 250);
        engine.save().unwrap();

        let (go, gate) = mpsc::channel();
        engine.grouping.gate = Some(gate);
        assert_eq!(start(&mut engine), Some(Height(148)));
        // Two reorgs, down to the last block grouped, as deep as they can
        // ever go. The view the rebuild holds reads no more.
        engine.cut_to(Height(200)).unwrap();
        engine.cut_to(Height(148)).unwrap();
        go.send(()).unwrap();
        let built = engine.finish_grouping().unwrap().unwrap();
        assert_eq!(built.files.addresses, 298);

        engine.save().unwrap();
        check(&named(dir.path()).unwrap(), 148);
    }

    #[test]
    fn a_reorg_while_days_are_counted_makes_it_start_over() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        grow(&mut engine, 350);
        engine.save().unwrap();
        // What a power cut between two tries leaves, under the number the
        // next grouping takes.
        drop(engine);
        let left = dir.path().join(FOLDER).join("1");
        fs::create_dir_all(&left).unwrap();
        fs::write(left.join("roots"), [0; 100]).unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();

        let (there, arrived) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        engine.grouping.days = Some((there, wait));
        assert_eq!(start(&mut engine), Some(Height(248)));
        // A reorg while it counts, and another while the one that started
        // over counts. Both find the files of the grouping half written.
        for last in [300, 248] {
            if arrived.recv().is_ok() {
                engine.cut_to(Height(last)).unwrap();
                go.send(()).unwrap();
            }
        }
        drop(go);
        let built = engine.finish_grouping().unwrap().unwrap();
        // The third try counted, and finished.
        assert_eq!(arrived.try_iter().count(), 1);
        assert_eq!(built.files.covered, Some(Day(0)));
        assert!(built.files.day_rows > 0);

        engine.save().unwrap();
        check(&named(dir.path()).unwrap(), 248);
        assert_eq!(folders(dir.path()), ["1"]);
    }

    #[test]
    fn too_little_spare_memory_refuses_the_grouping_and_not_the_blocks() {
        let dir = tempfile::tempdir().unwrap();
        // Barely more than the engine takes by itself.
        let mut engine = Engine::open(dir.path(), 417_000_000).unwrap();
        grow(&mut engine, 150);
        engine.save().unwrap();

        assert!(matches!(
            engine.prepare_grouping(DEFAULT_COINJOIN_MIN),
            Err(Error::Grouping(GroupsError::TooLittle { .. }))
        ));
        assert!(engine.finish_grouping().unwrap().is_none());
        grow(&mut engine, 160);
        engine.save().unwrap();
        assert_eq!(folders(dir.path()), [""; 0]);
    }

    #[test]
    fn a_rebuild_beside_a_slow_merge_keeps_no_block_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        engine.merger.hold = true;
        grow(&mut engine, 150);
        // A run a save, until merges are due.
        for blocks in 151..159 {
            grow(&mut engine, blocks);
            engine.save().unwrap();
        }
        engine.merger.slow = Duration::from_secs(3);
        let stores = engine.tables.stores().unwrap();
        engine
            .merger
            .start(stores, &mut engine.unspent.store)
            .unwrap();
        let cache = engine.shares().address_cache;
        assert!(start(&mut engine).is_some());
        assert!(engine.shares().address_cache < cache);
        assert!(!engine.merger.is_idle(), "the merge is to run beside it");
        for blocks in 159..170 {
            grow(&mut engine, blocks);
            engine.save().unwrap();
        }
        engine.finish_grouping().unwrap();
        engine.save().unwrap();
        let waits = engine.waits();
        assert_eq!((waits.memory.count, waits.merges.count), (0, 0));
        check(&named(dir.path()).unwrap(), 56);
    }

    #[test]
    fn a_grouping_starts_only_once_the_cache_is_shrunk() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        grow(&mut engine, 150);
        engine.save().unwrap();
        let before = *engine.shares();

        let most = prepare(&mut engine, DEFAULT_COINJOIN_MIN).unwrap();
        assert_eq!(engine.shares().address_cache, most);
        assert!(most < before.address_cache);
        // What a day being written may grow into is left alone.
        assert_eq!(engine.shares().system, before.system);
        assert!(matches!(
            engine.start_grouping(most + 1),
            Err(Error::Grouping(GroupsError::CacheNotShrunk { .. }))
        ));
        // Saves go on beside it, and keep the loan.
        grow(&mut engine, 160);
        engine.save().unwrap();
        assert!(engine.shares().address_cache < before.address_cache);

        // One that is never started is an error, and gives the cache back.
        assert!(matches!(
            engine.finish_grouping(),
            Err(Error::Grouping(GroupsError::NotStarted))
        ));
        assert!(engine.shares().address_cache > most);
        assert_eq!(engine.start_grouping(0).unwrap(), None);
        assert!(start(&mut engine).is_some());
        engine.finish_grouping().unwrap().unwrap();
    }

    #[test]
    fn a_day_grows_beside_a_rebuild_without_waiting_for_it() {
        let dir = tempfile::tempdir().unwrap();
        // A limit whose address cache is small, though not the days' room.
        let mut engine = Engine::open(dir.path(), 600_000_000).unwrap();
        grow(&mut engine, 150);
        engine.save().unwrap();
        assert!(engine.shares().address_cache < 80_000_000);

        let (go, gate) = mpsc::channel();
        engine.grouping.gate = Some(gate);
        let system = engine.shares().system;
        assert!(start(&mut engine).is_some());
        assert_eq!(engine.shares().system, system);
        let waits = engine.days.waits().ram;
        // Past the first day, which closes and is written while the second
        // grows.
        grow(&mut engine, 600);
        assert_eq!(engine.days.waits().ram, waits);
        go.send(()).unwrap();
        engine.finish_grouping().unwrap();
    }

    #[test]
    fn dropping_the_writer_stops_a_rebuild_and_lists_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        grow(&mut engine, 150);
        engine.save().unwrap();

        // Held until it is told to stop.
        let (go, gate) = mpsc::channel();
        engine.grouping.gate = Some(gate);
        assert!(start(&mut engine).is_some());
        drop(engine);
        drop(go);

        assert!(named(dir.path()).is_none());
        assert_eq!(folders(dir.path()), [""; 0]);
    }

    /// An engine with a grouping listed, and the next one started and held
    /// with its files written. Returns what lets it end.
    fn held_at_its_end(dir: &Path) -> (Engine, mpsc::Sender<()>) {
        let mut engine = Engine::open(dir, RAM).unwrap();
        grow(&mut engine, 150);
        engine.save().unwrap();
        group(&mut engine);
        grow(&mut engine, 180);
        engine.save().unwrap();

        let (there, arrived) = mpsc::channel();
        let (go, wait) = mpsc::channel();
        engine.grouping.end = Some((there, wait));
        assert!(start(&mut engine).is_some());
        arrived.recv().unwrap();
        assert_eq!(folders(dir), ["1", "2"]);

        (engine, go)
    }

    #[test]
    fn a_stop_that_comes_as_it_ends_keeps_the_grouping_before() {
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, go) = held_at_its_end(dir.path());

        engine.grouping.give_up();
        go.send(()).unwrap();
        assert!(matches!(
            engine.finish_grouping(),
            Err(Error::Grouping(GroupsError::Stopped))
        ));
        engine.save().unwrap();
        drop(engine);

        let engine = Engine::open(dir.path(), RAM).unwrap();
        check(&named(dir.path()).unwrap(), 48);
        assert_eq!(folders(dir.path()), ["1"]);
        drop(engine);
    }

    #[test]
    fn a_save_names_only_a_grouping_whose_files_are_there() {
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, go) = held_at_its_end(dir.path());
        go.send(()).unwrap();
        engine.finish_grouping().unwrap().unwrap();
        fs::remove_dir_all(dir.path().join(FOLDER).join("2")).unwrap();

        engine.save().unwrap();
        check(&named(dir.path()).unwrap(), 48);
        assert!(matches!(
            engine.prepare_grouping(DEFAULT_COINJOIN_MIN),
            Err(Error::Grouping(GroupsError::Gone { number: 2 }))
        ));
    }

    /// All the engine counts against its limit: the shares, and what a
    /// grouping holds.
    fn counted(engine: &Engine) -> u64 {
        let shares = engine.shares();
        let parts = [
            shares.sync,
            shares.layers,
            shares.logs,
            shares.day_slice,
            shares.readers,
            shares.coins,
            shares.history,
            shares.addresses,
            shares.buffers,
            shares.address_cache,
            shares.system,
        ];

        parts.iter().sum::<u64>() + engine.grouping.bytes()
    }

    #[test]
    fn what_a_rebuild_holds_is_counted_until_its_thread_has_ended() {
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, go) = held_at_its_end(dir.path());
        let loan = engine.grouping.bytes();
        assert!(counted(&engine) <= RAM);

        // As if a new split left the cache half of the loan.
        engine.split.address_cache = loan / 2;
        engine.split.system = loan;
        engine.refit();
        // Told to stop, and not ended: all of the loan is still counted,
        // the rest of it from the system's part.
        assert_eq!(engine.grouping.bytes(), loan);
        assert_eq!(engine.shares().address_cache, 0);
        assert_eq!(engine.shares().system, loan - (loan - loan / 2));
        assert!(counted(&engine) <= RAM);

        go.send(()).unwrap();
        assert!(matches!(
            engine.finish_grouping(),
            Err(Error::Grouping(GroupsError::Stopped))
        ));
        assert_eq!(engine.grouping.bytes(), 0);
        assert_eq!(engine.shares().address_cache, loan / 2);
    }

    #[test]
    fn a_split_with_no_room_for_a_rebuild_waits_for_it_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let (mut engine, go) = held_at_its_end(dir.path());

        engine.split.address_cache = 0;
        engine.split.system = 0;
        let ends = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            go.send(()).unwrap();
        });
        engine.refit();
        assert_eq!(engine.grouping.bytes(), 0);
        ends.join().unwrap();
    }

    /// Says that the reader's grouping is what [`grow`] makes.
    fn held(reader: &Reader, through: u32) {
        let (listed, groups) = reader.grouping().unwrap().unwrap();
        check_groups(listed, groups, through);
    }

    #[test]
    fn a_reader_holds_the_grouping_it_opened_until_it_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        grow(&mut engine, 150);
        engine.save().unwrap();
        let mut reader = Reader::open(dir.path(), RAM).unwrap();
        assert!(reader.grouping().unwrap().is_none());

        group(&mut engine);
        reader.refresh().unwrap();
        held(&reader, 48);
        let other = Reader::open(dir.path(), RAM).unwrap();

        grow(&mut engine, 180);
        engine.save().unwrap();
        group(&mut engine);
        // The files are deleted, and still read.
        assert_eq!(folders(dir.path()), ["2"]);
        held(&other, 48);
        reader.refresh().unwrap();
        held(&reader, 78);
    }

    /// The group of each of the addresses 0, 1 and 2.
    fn first_three(dir: &Path) -> [u32; 3] {
        let (_, groups) = named(dir).unwrap();

        [0, 1, 2].map(|id| groups.group_of(AddrId(id)).unwrap().0)
    }

    #[test]
    fn a_grouping_made_by_another_rule_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        grow(&mut engine, 150);
        engine.save().unwrap();
        assert_eq!(group(&mut engine), Some(Height(48)));
        assert_eq!(start(&mut engine), None);

        // As a program with the next rule would find what this one made.
        let listed = engine.grouping.listed.as_mut().unwrap();
        listed.rule = FILTER_VERSION + 1;

        assert_eq!(group(&mut engine), Some(Height(48)));
        check(&named(dir.path()).unwrap(), 48);
        assert_eq!(folders(dir.path()), ["2"]);
    }

    #[test]
    fn another_limit_groups_the_same_blocks_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        // Three addresses are spent together into three outputs of one
        // value: a likely CoinJoin at a limit of 3, and not at 5.
        let coinbase = |id| LinksValue {
            inputs: Vec::new(),
            outputs: vec![entry(id, 50)],
        };
        let mixed = LinksValue {
            inputs: vec![entry(0, 10), entry(1, 10), entry(2, 10)],
            outputs: vec![entry(3, 10), entry(4, 10), entry(5, 10)],
        };
        for height in 0..110 {
            let links = match height {
                0 => vec![LinksValue {
                    inputs: Vec::new(),
                    outputs: vec![entry(0, 10), entry(1, 10), entry(2, 10)],
                }],
                1 => vec![coinbase(3), mixed.clone()],
                _ => vec![coinbase(3)],
            };
            let new: &[[u8; 32]] = match height {
                0 => &[[1; 32], [2; 32], [3; 32]],
                1 => &[[4; 32], [5; 32], [6; 32]],
                _ => &[],
            };
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&u32::to_be_bytes(height));
            engine
                .append(Block {
                    hash,
                    header_time: height,
                    bits: 0,
                    links: &links,
                    sources: &vec![Vec::new(); links.len()],
                    new_addresses: new,
                    created: &[],
                    spent: &[],
                })
                .unwrap();
        }
        engine.save().unwrap();

        assert_eq!(engine.coinjoin_min(), DEFAULT_COINJOIN_MIN);
        group(&mut engine).unwrap();
        assert_eq!(first_three(dir.path()), [0, 0, 0]);

        // Nothing new is saved: the limit alone makes it group again. While
        // it does, the groups one can read keep theirs, and asking for that
        // one again is told apart from having nothing to do.
        assert_eq!(engine.pending_coinjoin_min(), None);
        let most = prepare(&mut engine, 3).unwrap();
        engine.start_grouping(most).unwrap().unwrap();
        let again = engine.prepare_grouping(DEFAULT_COINJOIN_MIN).unwrap();
        assert_eq!(again, Preparation::Busy);
        assert_eq!(engine.coinjoin_min(), DEFAULT_COINJOIN_MIN);
        assert_eq!(engine.pending_coinjoin_min(), Some(3));
        engine.finish_grouping().unwrap().unwrap();
        let again = engine.prepare_grouping(DEFAULT_COINJOIN_MIN).unwrap();
        assert_eq!(again, Preparation::Busy);
        assert_eq!(engine.coinjoin_min(), DEFAULT_COINJOIN_MIN);
        assert_eq!(engine.pending_coinjoin_min(), Some(3));
        assert_eq!(first_three(dir.path()), [0, 0, 0]);
        engine.save().unwrap();
        assert_eq!(engine.coinjoin_min(), 3);
        assert_eq!(engine.pending_coinjoin_min(), None);
        assert_eq!(first_three(dir.path()), [0, 1, 2]);
        assert_eq!(named(dir.path()).unwrap().0.coinjoin_min, 3);
        assert_eq!(engine.prepare_grouping(3).unwrap(), Preparation::UpToDate);

        for limit in [0, 1] {
            assert!(matches!(
                engine.prepare_grouping(limit),
                Err(Error::Grouping(GroupsError::CoinJoinMinTooSmall(found))) if found == limit
            ));
        }
        engine.save().unwrap();
        assert_eq!(engine.coinjoin_min(), 3);
        assert_eq!(folders(dir.path()), ["2"]);

        // A rebuild that stops before a save names it changes nothing.
        let most = prepare(&mut engine, 5).unwrap();
        engine.start_grouping(most).unwrap().unwrap();
        drop(engine);
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        assert_eq!(engine.coinjoin_min(), 3);
        assert_eq!(folders(dir.path()), ["2"]);
        assert_eq!(first_three(dir.path()), [0, 1, 2]);

        // Asked again after that, it ends at 5.
        let most = prepare(&mut engine, 5).unwrap();
        engine.start_grouping(most).unwrap().unwrap();
        engine.finish_grouping().unwrap().unwrap();
        engine.save().unwrap();
        assert_eq!(first_three(dir.path()), [0, 0, 0]);
    }
}
