//! The one writer of the logs.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use codec::primitives::{AddrId, Height};
use codec::records::links::LinksValue;
use codec::records::rollups::{Day, DayRollupValue};
use codec::records::sources::Source;
use codec::records::undo::UNDO_BLOCKS;
use codec::records::utxo::{UtxoKey, UtxoValue};
use os::{FileExt, sync_dir};

use crate::LogError;
use crate::frames::{
    BlockRecord, DayLinks, DayRecord, List, Marks, Section, checksum, encode_coins, encode_day,
    encode_day_links, encode_rows,
};
use crate::segments::Unsynced;
use crate::snapshot::{
    ADDRS, BLOCKS, COINS, DAYS, DayAt, HASH_LEN, LINKS, LIST, SEGMENT_BYTES, SOURCES, Snapshot,
    check_window, decode_list, holds_nothing, list_bytes, load, record_offset,
};

const NEW_LIST: &str = "list.tmp";
const LOCK: &str = "lock";

/// The lock that keeps a second writer out.
#[derive(Debug)]
struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing alone would leave it held by the copy of the file that a
        // process being started has for a moment. If this fails, closing
        // still gives it up.
        let _ = self.0.unlock();
    }
}

/// The day a [`DayWriter`] writes. The logs know one is under way for as
/// long as something holds this.
#[derive(Debug)]
struct Pending {
    day: Day,
    last_height: Height,
}

/// A day being written, on any thread, from [`Logs::start_day`]. It writes
/// past the end of the days log, where nothing reads: the day is there only
/// once [`Logs::finish_day`] takes it. Dropped before that, it leaves bytes
/// that the next day is written over.
#[derive(Debug)]
pub struct DayWriter {
    file: Arc<File>,
    pending: Arc<Pending>,
    /// Where the day starts.
    offset: u64,
    /// Where its next frame goes.
    end: u64,

    /// Held so that no other writer opens the logs while this writes.
    _lock: Arc<Lock>,
}

/// A day that is written whole, for [`Logs::finish_day`].
#[derive(Debug)]
pub struct WrittenDay {
    writer: DayWriter,
    miners: Vec<AddrId>,
}

impl DayWriter {
    /// Writes a part of the day's links between addresses.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Full`] if the part does not fit in a frame, or an
    /// error if the write fails. The day cannot be finished then.
    pub fn links(&mut self, part: &DayLinks) -> Result<(), LogError> {
        let Pending { day, last_height } = *self.pending;
        let bytes = encode_day_links(day, last_height, part)
            .ok_or(LogError::Full("links in one part of a day"))?;

        self.write(&bytes)
    }

    /// Writes the day's rows and miners, after its links.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Day`] if rows or miners are not in `addr_id`
    /// order, [`LogError::Full`] if they do not fit in a frame, or an error
    /// if the write fails.
    pub fn close(
        mut self,
        rows: Vec<(AddrId, DayRollupValue)>,
        miners: Vec<AddrId>,
    ) -> Result<WrittenDay, LogError> {
        if !rows.is_sorted_by(|a, b| a.0 < b.0) || !miners.is_sorted_by(|a, b| a < b) {
            return Err(LogError::Day("its addresses are out of order"));
        }
        let record = DayRecord {
            day: self.pending.day,
            last_height: self.pending.last_height,
            rows,
            miners,
        };
        let bytes = encode_day(&record).ok_or(LogError::Full("rows in one day"))?;
        self.write(&bytes)?;

        Ok(WrittenDay {
            writer: self,
            miners: record.miners,
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), LogError> {
        self.file.write_all_at(bytes, self.end)?;
        self.end += bytes.len() as u64;

        Ok(())
    }
}

/// What a block adds to the logs.
#[derive(Debug, Clone, Copy)]
pub struct Block<'a> {
    /// Raw 32-byte block hash.
    pub hash: [u8; 32],

    /// Unix timestamp from the block header.
    pub header_time: u32,

    /// The `bits` field of the block header.
    pub bits: u32,

    /// One row per transaction, in block order.
    pub links: &'a [LinksValue],

    /// The coins each transaction spends, in block order and each in `vin`
    /// order.
    pub sources: &'a [Vec<Source>],

    /// Script hashes of the addresses first seen here, in `addr_id` order.
    pub new_addresses: &'a [[u8; 32]],

    /// The coins added to the UTXO map.
    pub created: &'a [(UtxoKey, UtxoValue)],

    /// The coins spent.
    pub spent: &'a [(UtxoKey, UtxoValue)],
}

/// The logs of one directory and their list, for the one writer.
///
/// It reads as a [`Snapshot`] does, what is appended and not yet committed
/// included. After a call that failed, a [`Commit::run`] too, open the logs
/// again: they are then as last committed.
///
/// A save is: [`Logs::start_commit`], then on any thread the other parts
/// write and sync their files and [`Commit::run`] takes a [`Section`] of
/// each, then [`Logs::finish_commit`]. Blocks can be appended all along.
#[derive(Debug)]
pub struct Logs {
    dir: PathBuf,

    /// The logs as appended so far.
    head: Snapshot,

    /// The logs as last committed.
    committed: Snapshot,

    /// Set from [`Logs::start_commit`] to [`Logs::finish_commit`].
    committing: bool,

    /// The day a [`DayWriter`] writes, if one does.
    day: Weak<Pending>,

    lock: Arc<Lock>,
}

/// A save under way: what was appended when it started, to be made durable
/// and committed, on any thread.
#[derive(Debug)]
pub struct Commit {
    dir: PathBuf,
    frozen: Snapshot,
    unsynced: [Unsynced; 2],

    /// Held so that no other writer opens the logs while this writes.
    _lock: Arc<Lock>,
}

/// A list that is committed, for [`Logs::finish_commit`].
#[derive(Debug)]
pub struct Committed {
    list: List,
    frozen: Snapshot,
}

impl Commit {
    /// Commits what was appended before [`Logs::start_commit`], and nothing
    /// appended since, with the section of every part. The other parts must
    /// have synced their new files.
    ///
    /// The rename of the list is the commit point.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Section`] if a section does not fit the logs or
    /// one that the last list had is missing, or an error if a file cannot be
    /// written.
    pub fn run(self, sections: &[Section]) -> Result<Committed, LogError> {
        let frozen = self.frozen;
        check_sections(sections, &frozen.sections, frozen.marks)
            .map_err(|(part, what)| LogError::Section { part, what })?;
        for file in [&frozen.links, &frozen.sources, &frozen.days, &frozen.blocks] {
            file.sync_data()?;
        }
        for unsynced in self.unsynced {
            unsynced.sync()?;
        }
        let list = next_list(&frozen, frozen.marks, frozen.cuts, sections)?;
        check_window(
            &frozen,
            list.coins_start,
            list.addrs_start,
            list.marks,
            sections,
        )?
        .map_err(|(part, what)| LogError::Section { part, what })?;
        write_list(&self.dir, &list)?;

        Ok(Committed { list, frozen })
    }
}

impl Deref for Logs {
    type Target = Snapshot;

    fn deref(&self) -> &Snapshot {
        &self.head
    }
}

impl Logs {
    /// Creates empty logs in `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::AlreadyExists`] if `dir` holds a list or any
    /// logged byte, which are left as they are, [`LogError::InUse`] if a
    /// writer has it open, or an error if a file cannot be written.
    pub fn create(dir: impl AsRef<Path>) -> Result<Self, LogError> {
        Self::create_with(dir.as_ref(), SEGMENT_BYTES)
    }

    pub(crate) fn create_with(dir: &Path, segment_bytes: u64) -> Result<Self, LogError> {
        fs::create_dir_all(dir.join(ADDRS))?;
        fs::create_dir_all(dir.join(COINS))?;
        let lock = lock(dir)?;
        if dir.join(LIST).try_exists()? || !holds_nothing(dir, segment_bytes)? {
            return Err(LogError::AlreadyExists(dir.to_path_buf()));
        }

        for name in [BLOCKS, LINKS, SOURCES, DAYS] {
            File::create(dir.join(name))?.sync_all()?;
        }
        write_list(dir, &List::default())?;

        Self::open_locked(dir, segment_bytes, lock)
    }

    /// Whether `dir` has a list that reads as one of these logs. It changes
    /// nothing, and `false` also stands for a folder that is not there.
    ///
    /// # Errors
    ///
    /// Returns an error if there is a list that cannot be read.
    pub fn holds_list(dir: impl AsRef<Path>) -> Result<bool, LogError> {
        match fs::read(dir.as_ref().join(LIST)) {
            Ok(bytes) => Ok(decode_list(&bytes).is_ok()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Opens the logs of `dir` for writing, as last committed, and deletes
    /// what a save that did not finish left behind.
    ///
    /// The list, the length of every log, the last block and the last day
    /// are checked first. If any is wrong, nothing is changed.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::InUse`] at once if another writer has them open,
    /// [`LogError::NoList`] if there are logs without a list,
    /// [`LogError::TooShort`] or [`LogError::Damaged`] if a file does not
    /// hold what was written, or an error if a file cannot be read or cut.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, LogError> {
        Self::open_with(dir.as_ref(), SEGMENT_BYTES)
    }

    pub(crate) fn open_with(dir: &Path, segment_bytes: u64) -> Result<Self, LogError> {
        let lock = lock(dir)?;

        Self::open_locked(dir, segment_bytes, lock)
    }

    fn open_locked(dir: &Path, segment_bytes: u64, lock: Arc<Lock>) -> Result<Self, LogError> {
        let list = decode_list(&list_bytes(dir, segment_bytes)?)?;
        let mut head = load(dir, segment_bytes, list, true)?;

        cut_files(&mut head)?;
        // Only here: a day is never rolled back, and while the logs are open
        // one may be being written past the mark.
        head.days.set_len(head.marks.days_len)?;
        delete_old(&mut head)?;
        match fs::remove_file(dir.join(NEW_LIST)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }

        Ok(Self {
            dir: dir.to_path_buf(),
            committed: watched(dir, head.clone()),
            head,
            committing: false,
            day: Weak::new(),
            lock,
        })
    }

    /// What is committed now, for a reader in this process. It does not
    /// wait for a save that is under way.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot {
        self.committed.clone()
    }

    /// Adds the next block and returns its height. It is committed by the
    /// next [`Logs::commit`].
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Full`] if the block does not fit in the formats,
    /// or an error if a write fails.
    pub fn append(&mut self, block: Block<'_>) -> Result<Height, LogError> {
        let head = &mut self.head;
        let marks = head.marks;
        let height = Height(marks.blocks);
        let blocks = height.0.checked_add(1).ok_or(LogError::Full("blocks"))?;
        // The count stops at `u32::MAX`, so the last `addr_id` is one less:
        // the tables use `u32::MAX` to mark a deleted row.
        let addresses = u32::try_from(block.new_addresses.len())
            .ok()
            .and_then(|new| marks.addresses.checked_add(new))
            .ok_or(LogError::Full("addr_ids"))?;
        let links = encode_rows(height, block.links).ok_or(LogError::Full("links frame"))?;
        let sources = encode_rows(height, block.sources).ok_or(LogError::Full("sources frame"))?;
        let coins = encode_coins(height, block.created, block.spent)
            .ok_or(LogError::Full("coins frame"))?;
        let hashes = block.new_addresses.as_flattened();

        let record = BlockRecord {
            hash: block.hash,
            header_time: block.header_time,
            bits: block.bits,
            first_addr_id: AddrId(marks.addresses),
            links_offset: marks.links_len,
            sources_offset: marks.sources_len,
            coins_offset: marks.coins_len,
            addr_checksum: checksum(&[&height.0.to_be_bytes(), hashes]),
        };

        head.links.write_all_at(&links, marks.links_len)?;
        head.sources.write_all_at(&sources, marks.sources_len)?;
        head.coins.write(marks.coins_len, &coins)?;
        if !hashes.is_empty() {
            let offset = u64::from(marks.addresses) * HASH_LEN;
            head.addrs.write(offset, hashes)?;
        }
        head.blocks
            .write_all_at(&record.encode(height), record_offset(height.0))?;

        head.marks = Marks {
            blocks,
            links_len: marks.links_len + links.len() as u64,
            sources_len: marks.sources_len + sources.len() as u64,
            coins_len: marks.coins_len + coins.len() as u64,
            addresses,
            days_len: marks.days_len,
        };

        Ok(height)
    }

    /// Adds a finished day. It is committed by the next [`Logs::commit`].
    ///
    /// A day is never rolled back, so its last block must be more than
    /// [`UNDO_BLOCKS`] below the tip.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Day`] if the day or its last block is not after
    /// the one before, if it is too close to the tip, or if rows or miners
    /// are not in `addr_id` order, and an error if the write fails.
    pub fn append_day(&mut self, record: &DayRecord) -> Result<(), LogError> {
        self.append_day_with_links(record, [])
    }

    /// The same, with the day's links between addresses, a part at a time,
    /// each written before the next is asked for.
    ///
    /// # Errors
    ///
    /// As [`Logs::append_day`], and the error of a part that is one. The day
    /// is then not there.
    pub fn append_day_with_links(
        &mut self,
        record: &DayRecord,
        links: impl IntoIterator<Item = Result<DayLinks, LogError>>,
    ) -> Result<(), LogError> {
        let mut writer = self.start_day(record.day, record.last_height)?;
        for part in links {
            writer.links(&part?)?;
        }
        let written = writer.close(record.rows.clone(), record.miners.clone())?;

        self.finish_day(written)
    }

    /// Starts a day that is written apart from appending, on any thread.
    /// Blocks can be appended and saved all along.
    ///
    /// Until [`Logs::finish_day`] the day is not there, and a save leaves it
    /// out. A reorg cannot cut into it.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Day`] if the day or its last block is not after
    /// the one before, if it is too close to the tip, or if another day is
    /// being written.
    pub fn start_day(&mut self, day: Day, last_height: Height) -> Result<DayWriter, LogError> {
        let head = &self.head;
        if self.day.strong_count() > 0 {
            return Err(LogError::Day("another one is being written"));
        }
        if head
            .day_index
            .last()
            .is_some_and(|last| day <= last.day || last_height <= last.last_height)
        {
            return Err(LogError::Day("it is not after the last one"));
        }
        if u64::from(last_height.0) + u64::from(UNDO_BLOCKS) + 1 >= u64::from(head.marks.blocks) {
            return Err(LogError::Day("a reorg could still reach its last block"));
        }

        let pending = Arc::new(Pending { day, last_height });
        self.day = Arc::downgrade(&pending);

        Ok(DayWriter {
            file: Arc::clone(&head.days),
            pending,
            offset: head.marks.days_len,
            end: head.marks.days_len,
            _lock: Arc::clone(&self.lock),
        })
    }

    /// Adds the day that was written. It is committed by the next
    /// [`Logs::start_commit`], which syncs its bytes before the list names
    /// them.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Day`] if these logs did not start it.
    pub fn finish_day(&mut self, written: WrittenDay) -> Result<(), LogError> {
        let WrittenDay { writer, miners } = written;
        if !std::ptr::eq(self.day.as_ptr(), Arc::as_ptr(&writer.pending)) {
            return Err(LogError::Day("other logs started it"));
        }

        let head = &mut self.head;
        head.marks.days_len = writer.end;
        Arc::make_mut(&mut head.day_index).push(DayAt {
            day: writer.pending.day,
            last_height: writer.pending.last_height,
            offset: writer.offset,
        });
        if !miners.is_empty() {
            Arc::make_mut(&mut head.miners).extend(&miners);
        }
        self.day = Weak::new();

        Ok(())
    }

    /// Starts a save of what is appended so far. Nothing is written or
    /// synced here: that is [`Commit::run`], which can go on another thread
    /// while this one appends. The next save takes what is appended from
    /// now on.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Committing`] at once if a save is under way.
    pub fn start_commit(&mut self) -> Result<Commit, LogError> {
        if self.committing {
            return Err(LogError::Committing);
        }
        self.committing = true;
        let head = &mut self.head;

        Ok(Commit {
            dir: self.dir.clone(),
            unsynced: [head.addrs.take_unsynced(), head.coins.take_unsynced()],
            frozen: head.clone(),
            _lock: Arc::clone(&self.lock),
        })
    }

    /// Ends a save that [`Commit::run`] committed: snapshots taken from now
    /// on see it, and the address and coin files that no section needs are
    /// deleted. The other parts may then delete the files their sections no
    /// longer name.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be deleted.
    pub fn finish_commit(&mut self, done: Committed) -> Result<(), LogError> {
        let Committed { list, frozen } = done;
        self.adopt(&list)?;
        self.committed = watched(
            &self.dir,
            Snapshot {
                marks: list.marks,
                day_index: frozen.day_index,
                miners: frozen.miners,
                ..self.head.clone()
            },
        );
        self.committing = false;

        Ok(())
    }

    /// A whole save on this thread.
    #[cfg(test)]
    pub(crate) fn commit(&mut self, sections: &[Section]) -> Result<(), LogError> {
        check_sections(sections, &self.head.sections, self.head.marks)
            .map_err(|(part, what)| LogError::Section { part, what })?;
        let done = self.start_commit()?.run(sections)?;

        self.finish_commit(done)
    }

    /// Commits a reorg: `last` becomes the last block, and the sections are
    /// those that go with it, all with one rename of the list. The logs are
    /// cut after it, and every older [`Snapshot`] stops reading.
    ///
    /// # Errors
    ///
    /// Changes nothing and returns [`LogError::Committing`] while a save is
    /// under way, [`LogError::NoBlock`] if `last` is above the last block, [`LogError::TooDeep`] if it is more than
    /// [`UNDO_BLOCKS`] below it, [`LogError::BelowDays`] if a written day
    /// forbids it, or [`LogError::PartRefusesCut`] if a part holds more
    /// than would be left or the last list has a part that `sections` leaves
    /// out. Also returns an error if a file cannot be
    /// written.
    pub fn cut_to(&mut self, last: Height, sections: &[Section]) -> Result<(), LogError> {
        if self.committing {
            return Err(LogError::Committing);
        }
        let marks = self.marks_at(last)?;
        // `marks` are those at the first block to remove: a part may replay
        // from it and hold the ids below it, and no more. An id of a removed
        // address would be given to another one.
        check_sections(sections, &self.head.sections, marks)
            .map_err(|(part, what)| LogError::PartRefusesCut { part, what })?;
        self.sync()?;
        let cuts = self.head.cuts + 1;
        let cut = next_list(&self.head, marks, cuts, sections)?;
        check_window(
            &self.head,
            cut.coins_start,
            cut.addrs_start,
            marks,
            sections,
        )?
        .map_err(|(part, what)| LogError::PartRefusesCut { part, what })?;
        // From here on a failure leaves the logs as a failed save does:
        // the list may be in place already.
        self.committing = true;
        // Readers see the new count in the list before a byte of a log
        // changes.
        write_list(&self.dir, &cut)?;

        self.head.cuts = cuts;
        self.head.marks = marks;
        cut_files(&mut self.head)?;
        self.adopt(&cut)?;
        self.committed = watched(&self.dir, self.head.clone());
        self.committing = false;

        Ok(())
    }

    /// Makes everything appended so far durable.
    fn sync(&mut self) -> Result<(), LogError> {
        let head = &mut self.head;
        for file in [&head.links, &head.sources, &head.days, &head.blocks] {
            file.sync_data()?;
        }
        head.addrs.take_unsynced().sync()?;
        head.coins.take_unsynced().sync()
    }

    /// The marks with `last` as the last block, if a reorg may cut to it.
    fn marks_at(&self, last: Height) -> Result<Marks, LogError> {
        let Some(tip) = self.head.marks.blocks.checked_sub(1) else {
            return Err(LogError::NoBlock { height: last.0 });
        };
        if last.0 > tip {
            return Err(LogError::NoBlock { height: last.0 });
        }
        if tip - last.0 > UNDO_BLOCKS {
            return Err(LogError::TooDeep { height: last.0 });
        }
        // A day being written is as final as one that is.
        let mark = match self.day.upgrade() {
            Some(pending) => Some(pending.last_height),
            None => self.head.rollup_mark().map(|mark| mark.height),
        };
        if let Some(mark) = mark
            && last <= mark
        {
            return Err(LogError::BelowDays {
                to: last.0,
                mark: mark.0,
            });
        }

        Ok(match self.head.record(Height(last.0 + 1))? {
            Some(next) => Marks {
                blocks: last.0 + 1,
                links_len: next.links_offset,
                sources_len: next.sources_offset,
                coins_len: next.coins_offset,
                addresses: next.first_addr_id.0,
                days_len: self.head.marks.days_len,
            },
            None => self.head.marks,
        })
    }

    /// Takes on where a committed list says the logs start.
    fn adopt(&mut self, list: &List) -> Result<(), LogError> {
        self.head.coins_start = list.coins_start;
        self.head.addrs_start = list.addrs_start;
        self.head.sections = Arc::new(list.sections.clone());

        delete_old(&mut self.head)
    }
}

/// `logs` as a reader takes them, watching for a cut.
fn watched(dir: &Path, logs: Snapshot) -> Snapshot {
    Snapshot {
        watch: Some(dir.join(LIST).into()),
        ..logs
    }
}

/// The list that commits `marks` and `sections`, with where the address and
/// coin logs then start.
fn next_list(
    logs: &Snapshot,
    marks: Marks,
    cuts: u64,
    sections: &[Section],
) -> Result<List, LogError> {
    // The first of the last `UNDO_BLOCKS` blocks, which always stay.
    let recent = marks.blocks.saturating_sub(UNDO_BLOCKS);
    let record = |height| logs.record(Height(height));

    let mut coins_start = logs.coins_start;
    if let Some(replay) = sections.iter().map(|section| section.replay_from).min() {
        let floor =
            record(replay.min(recent))?.map_or(marks.coins_len, |record| record.coins_offset);
        coins_start = coins_start.max(logs.coins.start_for(floor));
    }

    let mut addrs_start = logs.addrs_start;
    if let Some(keep) = sections.iter().filter_map(|section| section.keep_id).min() {
        let recent = record(recent)?.map_or(marks.addresses, |record| record.first_addr_id.0);
        let floor = u64::from(keep.min(recent)) * HASH_LEN;
        let start = logs.addrs.start_for(floor) / HASH_LEN;
        addrs_start = addrs_start.max(u32::try_from(start).unwrap_or(u32::MAX));
    }

    Ok(List {
        marks,
        cuts,
        coins_start,
        addrs_start,
        sections: sections.to_vec(),
    })
}

/// Checks that every section fits logs that end at `marks`, and that no part
/// of the `last` list is left out, or says which part's does not fit or is
/// missing, and why.
fn check_sections(
    sections: &[Section],
    last: &[Section],
    marks: Marks,
) -> Result<(), (u8, &'static str)> {
    let mut parts = HashSet::new();

    for section in sections {
        let error = |what| Err((section.part, what));
        if !parts.insert(section.part) {
            return error("the part has two sections");
        }
        if section.replay_from > marks.blocks {
            return error("it replays from above the last block");
        }
        if section.keep_id.is_some_and(|id| id > marks.addresses) {
            return error("it holds addresses the logs do not have");
        }
    }
    // Without its section, what the part still needs would be deleted.
    if let Some(held) = last.iter().find(|held| !parts.contains(&held.part)) {
        return Err((
            held.part,
            "the last list has it, and these sections leave it out",
        ));
    }

    Ok(())
}

/// Takes the lock of the folder, which lasts until it is dropped.
fn lock(dir: &Path) -> Result<Arc<Lock>, LogError> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK))?;

    match file.try_lock() {
        Ok(()) => Ok(Arc::new(Lock(file))),
        Err(TryLockError::WouldBlock) => Err(LogError::InUse(dir.to_path_buf())),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Replaces the list: written beside it, synced, renamed over it, and the
/// rename synced.
fn write_list(dir: &Path, list: &List) -> Result<(), LogError> {
    let bytes = list.encode().ok_or(LogError::Full("bytes in a section"))?;
    let new = dir.join(NEW_LIST);
    let mut file = File::create(&new)?;
    io::Write::write_all(&mut file, &bytes)?;
    file.sync_all()?;
    fs::rename(new, dir.join(LIST))?;
    sync_dir(dir)?;

    Ok(())
}

/// Cuts every log that a reorg shortens at its mark.
fn cut_files(head: &mut Snapshot) -> Result<(), LogError> {
    let marks = head.marks;
    head.blocks.set_len(record_offset(marks.blocks))?;
    head.links.set_len(marks.links_len)?;
    head.sources.set_len(marks.sources_len)?;
    head.addrs.truncate(u64::from(marks.addresses) * HASH_LEN)?;
    head.coins.truncate(marks.coins_len)
}

/// Deletes the address and coin files that end before their log starts.
fn delete_old(head: &mut Snapshot) -> Result<(), LogError> {
    head.addrs
        .delete_before(u64::from(head.addrs_start) * HASH_LEN)?;
    head.coins.delete_before(head.coins_start)
}
