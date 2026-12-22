//! The one writer of the logs.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::ops::Deref;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use codec::primitives::{AddrId, Height};
use codec::records::links::LinksValue;
use codec::records::undo::UNDO_BLOCKS;
use codec::records::utxo::{UtxoKey, UtxoValue};

use crate::frames::{
    BlockRecord, DAY_HEADER_LEN, DayKind, DayRecord, List, Marks, Section, checksum, encode_coins,
    encode_day, encode_links,
};
use crate::segments::Segments;
use crate::snapshot::{BLOCKS, DAYS, DayAt, HASH_LEN, LINKS, Lock, Snapshot, record_offset};
use crate::{LogError, sync_dir};

const LIST: &str = "list";
const NEW_LIST: &str = "list.tmp";
const LOCK: &str = "lock";
const ADDRS: &str = "addrs";
const COINS: &str = "coins";

/// Size at which the address and coin logs start a new file.
const SEGMENT_BYTES: u64 = 256 << 20;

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
/// included. After a call that failed, open the logs again: they are then
/// as last committed.
#[derive(Debug)]
pub struct Logs {
    dir: PathBuf,

    /// The logs as appended so far.
    head: Snapshot,

    /// The logs as last committed.
    committed: Snapshot,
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
    /// logged byte, which are left as they are, [`LogError::InUse`] if it
    /// is open, or an error if a file cannot be written.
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

        for name in [BLOCKS, LINKS, DAYS] {
            File::create(dir.join(name))?.sync_all()?;
        }
        write_list(dir, &List::default())?;

        Self::open_locked(dir, segment_bytes, lock)
    }

    /// Opens the logs of `dir` as last committed, and deletes what a save
    /// that did not finish left behind.
    ///
    /// The list, the length of every log, the last block and the last day
    /// are checked first. If any is wrong, nothing is changed.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::InUse`] if they are open, in this process or
    /// another, [`LogError::NoList`] if there are logs without a list,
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
        let list = read_list(dir, segment_bytes)?;
        let open = |name| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(dir.join(name))
                .map(Arc::new)
        };
        let mut head = Snapshot {
            blocks: open(BLOCKS)?,
            links: open(LINKS)?,
            days: open(DAYS)?,
            addrs: Segments::open(dir, ADDRS, HASH_LEN, segment_bytes)?,
            coins: Segments::open(dir, COINS, 1, segment_bytes)?,
            marks: list.marks,
            coins_start: list.coins_start,
            addrs_start: list.addrs_start,
            sections: Arc::new(list.sections),
            day_index: Arc::default(),
            miners: Arc::default(),
            stale: Arc::default(),
            _lock: lock,
        };

        check_lengths(&head)?;
        load_days(&mut head)?;
        if let Some(last) = head.marks.blocks.checked_sub(1).map(Height) {
            head.rows(last)?;
            head.coin_frame(last)?;
            head.hashes(last)?;
        }

        cut_files(&mut head)?;
        delete_old(&mut head)?;
        match fs::remove_file(dir.join(NEW_LIST)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }

        Ok(Self {
            dir: dir.to_path_buf(),
            committed: head.clone(),
            head,
        })
    }

    /// What is committed now, for a reader. None can be taken while
    /// [`Logs::cut_to`] runs, since that borrows the logs for itself.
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
        // `u32::MAX` means "none" in a section.
        let addresses = u32::try_from(block.new_addresses.len())
            .ok()
            .and_then(|new| marks.addresses.checked_add(new))
            .filter(|&addresses| addresses < u32::MAX)
            .ok_or(LogError::Full("addr_ids"))?;
        let links = encode_links(height, block.links).ok_or(LogError::Full("links frame"))?;
        let coins = encode_coins(height, block.created, block.spent)
            .ok_or(LogError::Full("coins frame"))?;
        let hashes = block.new_addresses.as_flattened();

        let record = BlockRecord {
            hash: block.hash,
            header_time: block.header_time,
            bits: block.bits,
            first_addr_id: AddrId(marks.addresses),
            links_offset: marks.links_len,
            coins_offset: marks.coins_len,
            addr_checksum: checksum(&[&height.0.to_be_bytes(), hashes]),
        };

        head.links.write_all_at(&links, marks.links_len)?;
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
        let head = &mut self.head;
        if head
            .day_index
            .last()
            .is_some_and(|last| record.day <= last.day || record.last_height <= last.last_height)
        {
            return Err(LogError::Day("it is not after the last one"));
        }
        if u64::from(record.last_height.0) + u64::from(UNDO_BLOCKS) + 1
            >= u64::from(head.marks.blocks)
        {
            return Err(LogError::Day("a reorg could still reach its last block"));
        }
        if !record.rows.is_sorted_by(|a, b| a.0 < b.0) || !record.miners.is_sorted_by(|a, b| a < b)
        {
            return Err(LogError::Day("its addresses are out of order"));
        }

        let bytes = encode_day(record).ok_or(LogError::Full("rows in one day"))?;
        let offset = head.marks.days_len;
        head.days.write_all_at(&bytes, offset)?;
        head.marks.days_len += bytes.len() as u64;
        Arc::make_mut(&mut head.day_index).push(DayAt {
            day: record.day,
            last_height: record.last_height,
            offset,
        });
        if !record.miners.is_empty() {
            Arc::make_mut(&mut head.miners).extend(&record.miners);
        }

        Ok(())
    }

    /// Makes everything appended so far durable, without committing it.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be synced.
    pub fn sync(&mut self) -> Result<(), LogError> {
        let head = &mut self.head;
        head.links.sync_data()?;
        head.days.sync_data()?;
        head.addrs.sync()?;
        head.coins.sync()?;
        head.blocks.sync_data()?;

        Ok(())
    }

    /// Commits what is appended, with the section of every part. The other
    /// parts must have synced their new files. When this returns, they may
    /// delete the files their sections no longer name.
    ///
    /// The rename of the list is the commit point. After it, the address and
    /// coin files that no section needs are deleted.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Section`] if a section does not fit the logs, or
    /// an error if a file cannot be written.
    pub fn commit(&mut self, sections: &[Section]) -> Result<(), LogError> {
        check_sections(sections, self.head.marks)
            .map_err(|(part, what)| LogError::Section { part, what })?;
        self.sync()?;
        let list = self.list(self.head.marks, sections)?;
        write_list(&self.dir, &list)?;

        self.adopt(list)
    }

    /// Commits a reorg: `last` becomes the last block, and the sections are
    /// those that go with it, all with one rename of the list. The logs are
    /// cut after it, and every older [`Snapshot`] stops reading.
    ///
    /// # Errors
    ///
    /// Changes nothing and returns [`LogError::NoBlock`] if `last` is above
    /// the last block, [`LogError::TooDeep`] if it is more than
    /// [`UNDO_BLOCKS`] below it, [`LogError::BelowDays`] if a written day
    /// forbids it, or [`LogError::PartRefusesCut`] if a part holds more
    /// than would be left. Also returns an error if a file cannot be
    /// written.
    pub fn cut_to(&mut self, last: Height, sections: &[Section]) -> Result<(), LogError> {
        let marks = self.marks_at(last)?;
        // `marks` are those at the first block to remove: a part may replay
        // from it and hold the ids below it, and no more. An id of a removed
        // address would be given to another one.
        check_sections(sections, marks)
            .map_err(|(part, what)| LogError::PartRefusesCut { part, what })?;
        self.sync()?;
        let cut = self.list(marks, sections)?;
        write_list(&self.dir, &cut)?;

        // The list is renamed: mark the older snapshots before the first
        // byte of a log changes.
        self.head.stale.store(true, Ordering::SeqCst);
        self.head.stale = Arc::new(AtomicBool::new(false));
        self.head.marks = marks;
        cut_files(&mut self.head)?;

        self.adopt(cut)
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
        if let Some(mark) = self.head.rollup_mark()
            && last <= mark.height
        {
            return Err(LogError::BelowDays {
                to: last.0,
                mark: mark.height.0,
            });
        }

        Ok(match self.head.record(Height(last.0 + 1))? {
            Some(next) => Marks {
                blocks: last.0 + 1,
                links_len: next.links_offset,
                coins_len: next.coins_offset,
                addresses: next.first_addr_id.0,
                days_len: self.head.marks.days_len,
            },
            None => self.head.marks,
        })
    }

    /// The list that commits `marks` and `sections`, with where the address
    /// and coin logs then start.
    fn list(&self, marks: Marks, sections: &[Section]) -> Result<List, LogError> {
        let head = &self.head;
        // The first of the last `UNDO_BLOCKS` blocks, which always stay.
        let recent = marks.blocks.saturating_sub(UNDO_BLOCKS);
        let record = |height| head.record(Height(height));

        let mut coins_start = head.coins_start;
        if let Some(replay) = sections.iter().map(|section| section.replay_from).min() {
            let floor =
                record(replay.min(recent))?.map_or(marks.coins_len, |record| record.coins_offset);
            coins_start = coins_start.max(head.coins.start_for(floor));
        }

        let mut addrs_start = head.addrs_start;
        let keep = sections
            .iter()
            .map(|section| section.keep_id)
            .filter(|&id| id != u32::MAX)
            .min();
        if let Some(keep) = keep {
            let recent = record(recent)?.map_or(marks.addresses, |record| record.first_addr_id.0);
            let floor = u64::from(keep.min(recent)) * HASH_LEN;
            let start = head.addrs.start_for(floor) / HASH_LEN;
            addrs_start = addrs_start.max(u32::try_from(start).unwrap_or(u32::MAX));
        }

        Ok(List {
            marks,
            coins_start,
            addrs_start,
            sections: sections.to_vec(),
        })
    }

    /// Takes on a list that was just committed.
    fn adopt(&mut self, list: List) -> Result<(), LogError> {
        self.head.coins_start = list.coins_start;
        self.head.addrs_start = list.addrs_start;
        self.head.sections = Arc::new(list.sections);
        delete_old(&mut self.head)?;
        self.committed = self.head.clone();

        Ok(())
    }
}

/// Checks that every section fits logs that end at `marks`, or says which
/// part's does not, and why.
fn check_sections(sections: &[Section], marks: Marks) -> Result<(), (u8, &'static str)> {
    let mut parts = HashSet::new();

    for section in sections {
        let error = |what| Err((section.part, what));
        if !parts.insert(section.part) {
            return error("the part has two sections");
        }
        if section.replay_from > marks.blocks {
            return error("it replays from above the last block");
        }
        if section.keep_id != u32::MAX && section.keep_id > marks.addresses {
            return error("it holds addresses the logs do not have");
        }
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

fn holds_nothing(dir: &Path, segment_bytes: u64) -> Result<bool, LogError> {
    for name in [BLOCKS, LINKS, DAYS] {
        match fs::metadata(dir.join(name)) {
            Ok(metadata) if metadata.len() > 0 => return Ok(false),
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }

    for (name, unit) in [(ADDRS, HASH_LEN), (COINS, 1)] {
        if dir.join(name).try_exists()?
            && !Segments::open(dir, name, unit, segment_bytes)?.holds_nothing()?
        {
            return Ok(false);
        }
    }

    Ok(true)
}

fn read_list(dir: &Path, segment_bytes: u64) -> Result<List, LogError> {
    match fs::read(dir.join(LIST)) {
        Ok(bytes) => List::decode(&bytes).map_err(|what| LogError::damaged(LIST, 0, what)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if holds_nothing(dir, segment_bytes)? {
                Err(error.into())
            } else {
                Err(LogError::NoList(dir.to_path_buf()))
            }
        }
        Err(error) => Err(error.into()),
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

/// Fails unless every log holds what the list says.
fn check_lengths(head: &Snapshot) -> Result<(), LogError> {
    let marks = head.marks;

    for (name, file, expected) in [
        (BLOCKS, &head.blocks, record_offset(marks.blocks)),
        (LINKS, &head.links, marks.links_len),
        (DAYS, &head.days, marks.days_len),
    ] {
        let actual = file.metadata()?.len();
        if actual < expected {
            return Err(LogError::TooShort {
                file: name.into(),
                expected,
                actual,
            });
        }
    }
    head.addrs.check(
        u64::from(head.addrs_start) * HASH_LEN,
        u64::from(marks.addresses) * HASH_LEN,
    )?;
    head.coins.check(head.coins_start, marks.coins_len)
}

/// Finds every day and reads its miners, then checks the last day whole.
fn load_days(head: &mut Snapshot) -> Result<(), LogError> {
    let mut index: Vec<DayAt> = Vec::new();
    let mut miners = HashSet::new();
    let mut offset = 0;
    // The day whose last frame is still to come.
    let mut open: Option<DayAt> = None;

    while offset < head.marks.days_len {
        let header = head.day_header(offset)?;
        let damaged = |what| LogError::damaged(DAYS, offset, what);
        let end = offset
            .checked_add(DAY_HEADER_LEN as u64 + header.body_len())
            .filter(|&end| end <= head.marks.days_len)
            .ok_or_else(|| damaged("frame past the log"))?;
        let day = *open.get_or_insert(DayAt {
            day: header.day,
            last_height: header.last_height,
            offset,
        });
        if (header.day, header.last_height) != (day.day, day.last_height) {
            return Err(damaged("a day without its last frame"));
        }
        if header.kind == DayKind::Miners {
            let body = head.day_body(offset, &header)?;
            miners.extend(header.miners(&body).map_err(damaged)?);
        }
        if header.last {
            if index.last().is_some_and(|last| day.day <= last.day) {
                return Err(damaged("days out of order"));
            }
            index.push(day);
            open = None;
        }
        offset = end;
    }
    if open.is_some() {
        return Err(LogError::damaged(
            DAYS,
            offset,
            "a day without its last frame",
        ));
    }
    if let Some(last) = index.last() {
        head.day_record(last.offset)?;
    }

    head.day_index = Arc::new(index);
    head.miners = Arc::new(miners);

    Ok(())
}

/// Cuts every log at its mark.
fn cut_files(head: &mut Snapshot) -> Result<(), LogError> {
    let marks = head.marks;
    head.blocks.set_len(record_offset(marks.blocks))?;
    head.links.set_len(marks.links_len)?;
    head.days.set_len(marks.days_len)?;
    head.addrs.truncate(u64::from(marks.addresses) * HASH_LEN)?;
    head.coins.truncate(marks.coins_len)
}

/// Deletes the address and coin files that end before their log starts.
fn delete_old(head: &mut Snapshot) -> Result<(), LogError> {
    head.addrs
        .delete_before(u64::from(head.addrs_start) * HASH_LEN)?;
    head.coins.delete_before(head.coins_start)
}
