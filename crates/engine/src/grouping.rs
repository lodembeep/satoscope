//! The grouping the list names (#27), and the rebuild of the next one on a
//! thread of its own.
//!
//! A rebuild takes its memory from the parts of the limit that nothing has
//! reserved, the address cache and what is left to the system, so the blocks
//! never wait for it. If they do not hold it, it is refused. The save after
//! it is done names it in the list, and deletes the folder of the one before.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use codec::coinjoin::FILTER_VERSION;
use codec::primitives::Height;
use logs::{LogError, Section, Snapshot};

use crate::Error;
use crate::background::Job;
use crate::clusters::{self, Built, GroupFiles, GroupsError};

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
            &files.addresses.to_be_bytes(),
            &files.members.to_be_bytes(),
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
        let ([through, rule, addresses, members], []) = (fields, extra) else {
            return Err(GroupsError::Entry);
        };

        Ok(Some(Self {
            through: Height(u32::from_be_bytes(*through)),
            rule: u32::from_be_bytes(*rule),
            files: GroupFiles {
                number: u64::from_be_bytes(*number),
                addresses: u32::from_be_bytes(*addresses),
                members: u32::from_be_bytes(*members),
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

/// A rebuild under way.
struct Rebuild {
    job: Job<Result<Built, GroupsError>>,
    through: Height,
}

/// The writer's side of the groupings of a folder.
pub(crate) struct Grouping {
    /// The folder of the engine.
    dir: PathBuf,

    /// The one the last save named, or the save under way names.
    listed: Option<Listed>,

    /// Built, for the next save to name.
    ready: Option<Listed>,

    running: Option<Rebuild>,

    /// The memory the rebuild may take while it runs.
    bytes: u64,

    /// The number the next one gets.
    next: u64,

    /// What the last rebuild made, or why it made nothing, until asked.
    done: Option<Result<Built, Error>>,

    /// Holds the next rebuild until it is told to go.
    #[cfg(test)]
    pub(crate) gate: Option<std::sync::mpsc::Receiver<()>>,
}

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
            running: None,
            bytes: 0,
            next: listed.map_or(1, |listed| listed.files.number + 1),
            done: None,
            #[cfg(test)]
            gate: None,
        })
    }

    /// The memory the rebuild under way may take, or 0.
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Starts to group what is `saved`, in half of `spare` bytes of memory
    /// or what it needs if that is more, and returns the last block it takes. `None` if there is nothing to do or
    /// one is not yet named by a save.
    pub(crate) fn start(&mut self, saved: Snapshot, spare: u64) -> Result<Option<Height>, Error> {
        if self.running.is_some() || self.ready.is_some() {
            return Ok(None);
        }
        let Some(through) = clusters::highest(saved.blocks()) else {
            return Ok(None);
        };
        let done = |listed: Listed| listed.through >= through && listed.rule == FILTER_VERSION;
        if self.listed.is_some_and(done) {
            return Ok(None);
        }
        let addresses = clusters::addresses_through(&saved, through)?;
        let needed = clusters::ram_needed(addresses);
        if spare < needed {
            return Err(GroupsError::TooLittle {
                addresses,
                needed,
                ram: spare,
            }
            .into());
        }

        let ram_bytes = (spare / 2).max(needed);
        let (dir, number) = (self.dir.clone(), self.next);
        #[cfg(test)]
        let gate = self.gate.take();
        let job = Job::start(move || {
            #[cfg(test)]
            if let Some(gate) = gate {
                let _ = gate.recv();
            }
            Ok(rebuild(saved, &dir, through, addresses, number, ram_bytes))
        });
        self.running = Some(Rebuild { job, through });
        self.bytes = ram_bytes;
        self.next += 1;

        Ok(Some(through))
    }

    /// Takes in the rebuild if it is done, or waits for it if `wait`.
    pub(crate) fn collect(&mut self, wait: bool) {
        let Some(running) = self
            .running
            .take_if(|running| wait || running.job.is_done())
        else {
            return;
        };
        self.bytes = 0;
        let built = running
            .job
            .wait()
            .and_then(|built| built.map_err(Error::from));
        if let Ok(built) = &built {
            self.ready = Some(Listed {
                through: running.through,
                rule: FILTER_VERSION,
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
            let folder = |listed: Listed| {
                let number = listed.files.number.to_string();
                self.dir.join(FOLDER).join(number)
            };
            replaced = self.listed.replace(ready).map(folder);
        }

        self.listed.map(|listed| Named {
            bytes: listed.encode(),
            replaced,
        })
    }
}

/// Builds grouping `number` through `through`, which no reorg reaches: one
/// that cuts the logs meanwhile only makes it start over on what is saved
/// then. What a failed one wrote is deleted.
fn rebuild(
    mut saved: Snapshot,
    dir: &Path,
    through: Height,
    addresses: u32,
    number: u64,
    ram_bytes: u64,
) -> Result<Built, GroupsError> {
    let folder = dir.join(FOLDER);
    let built = loop {
        match clusters::group(&saved, through, addresses, &folder, number, ram_bytes) {
            Err(GroupsError::Logs(LogError::Reorged)) => {
                thread::sleep(RETRY);
                match Snapshot::open(dir) {
                    Ok(now) => saved = now,
                    Err(error) => break Err(error.into()),
                }
            }
            built => break built,
        }
    };
    if built.is_err() {
        // If this fails, the next open deletes it.
        let _ = fs::remove_dir_all(folder.join(number.to_string()));
    }

    built
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use codec::records::links::{LinksEntry, LinksValue};

    use crate::clusters::Groups;
    use crate::{AddrId, Block, Engine};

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
        while engine.tip().map_or(0, |tip| tip.0 + 1) < blocks {
            let height = engine.tip().map_or(0, |tip| tip.0 + 1);
            let first = engine.next_addr_id().0;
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
                    header_time: height,
                    bits: 0,
                    links: &links,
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
        let listed = *listed;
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

    /// Groups what is saved, and names it with a save.
    fn group(engine: &mut Engine) -> Option<Height> {
        let through = engine.start_grouping().unwrap();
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
        assert_eq!(engine.start_grouping().unwrap(), None);

        grow(&mut engine, 150);
        engine.save().unwrap();
        // More blocks, in memory only, do not move the last block.
        grow(&mut engine, 170);
        assert_eq!(engine.start_grouping().unwrap(), Some(Height(48)));
        let built = engine.finish_grouping().unwrap().unwrap();
        assert!(engine.finish_grouping().unwrap().is_none());
        // It waits for a save, and nothing else starts meanwhile.
        assert_eq!(engine.start_grouping().unwrap(), None);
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
        assert_eq!(engine.start_grouping().unwrap(), None);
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
        assert_eq!(engine.start_grouping().unwrap(), Some(Height(148)));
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
    fn too_little_spare_memory_refuses_the_grouping_and_not_the_blocks() {
        let dir = tempfile::tempdir().unwrap();
        // Barely more than the engine takes by itself.
        let mut engine = Engine::open(dir.path(), 305_000_000).unwrap();
        grow(&mut engine, 150);
        engine.save().unwrap();

        assert!(matches!(
            engine.start_grouping(),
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
        assert!(engine.start_grouping().unwrap().is_some());
        assert!(engine.shares().address_cache < cache);
        assert!(!engine.merger.is_idle(), "the merge is to run beside it");
        for blocks in 159..170 {
            grow(&mut engine, blocks);
            engine.save().unwrap();
        }
        engine.finish_grouping().unwrap();
        engine.save().unwrap();
        assert_eq!(engine.merge_waits, 0);
        check(&named(dir.path()).unwrap(), 56);
    }
}
