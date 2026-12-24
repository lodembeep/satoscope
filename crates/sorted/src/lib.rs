#![deny(missing_docs)]

//! Sorted files that never change, for the tables of the storage engine that
//! are written at random places: `threads` ([`History`]), and `addr_dict`,
//! coins and balances ([`Fixed`]).
//!
//! The key space of a table is cut into fixed **slices**. A flush makes, in
//! each slice it has rows for, a **run**: files with key ranges that do not
//! overlap. [`FAN_IN`] runs of one level in a slice merge into one run of
//! the next, all in one merge. So a merge needs spare disk space for one
//! slice, and leaves no state half way. The caller has to make merges often
//! enough, or runs pile up and reads slow down: [`Store::merge_step`] makes
//! one at once, and [`Store::prepare_merge`] makes one that runs on another
//! thread.
//!
//! Which files are valid is in the table's [`Store::section`], which the
//! caller stores. After a flush or a merge step: store the section, then
//! call [`Store::committed`] with what was stored, which deletes the
//! replaced files. Until then they stay, so the section stored before still
//! opens.
//!
//! A merge needs its spare space until the section without its inputs is
//! committed. A reader that opened them holds their space until it lets them
//! go, so the disk can hold that much more.
//!
//! Each table has a directory of its own. One [`Store`] writes it, and
//! [`Snapshot::open`] reads it from anywhere.

mod error;
mod file;
mod filter;
mod fixed;
mod memory;
mod merge;
mod read;
mod section;
mod table;
mod varint;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};

pub use error::Error;
pub use fixed::{FixedReader, FixedTable};
pub use merge::{Merge, Merged};
pub use read::{Scan, Snapshot};
pub use table::{AddrDict, Fixed, History, HistoryBlock, Table};

use file::{Reader, Writer};
use memory::Ledger;
use merge::{Busy, Created, numbers, output_files};
use read::{Run, Slices};
use section::Section;

/// Runs of one level in a slice that merge into one.
pub const FAN_IN: usize = 4;

/// How a table's files are made and how much memory it may use.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// A key's slice is its first four bytes, big-endian, shifted right by
    /// this. The same every time a table is opened.
    pub shift: u32,
    /// Whether files get a filter that says which keys they cannot have, or
    /// for [`History`] which addresses.
    pub filter: bool,
    /// The table's share of memory. Its block indexes have to fit, and what
    /// a flush or a merge collects while it writes. Filters take what is
    /// left. A smaller share is slower, with the same results.
    /// [`Store::set_ram_bytes`] changes it while the table is open.
    pub ram_bytes: u64,
    /// A block ends once it takes this many bytes.
    pub block_bytes: usize,
    /// No file is larger than this. It must leave room for a few blocks.
    pub file_bytes: u64,
}

impl Options {
    /// For keys that start with an `addr_id`: a slice is 2^25 ids.
    #[must_use]
    pub fn ids() -> Self {
        Self {
            shift: 25,
            filter: false,
            ram_bytes: 0,
            block_bytes: 16 << 10,
            file_bytes: 256 << 20,
        }
    }

    /// For [`History`]: as [`Options::ids`], with a filter over the addresses
    /// of each file, so that [`Snapshot::last`] skips files without the one
    /// it asks for.
    #[must_use]
    pub fn history() -> Self {
        Self {
            filter: true,
            ..Self::ids()
        }
    }

    /// For keys that start with a hash: 16 slices, with filters.
    #[must_use]
    pub fn hashes() -> Self {
        Self {
            shift: 28,
            filter: true,
            ..Self::ids()
        }
    }
}

/// Opens the files that `section` names, and gives the number past all of
/// them. Nothing is created, changed or deleted.
fn load<T: Table>(
    dir: &Path,
    section: &[u8],
    options: &Options,
    old: Option<&Snapshot<T>>,
    mut room: u64,
) -> Result<(u64, Snapshot<T>), Error> {
    let section = if section.is_empty() {
        Section {
            shift: options.shift,
            ..Section::default()
        }
    } else {
        Section::decode(section)?
    };
    if section.shift != options.shift {
        return Err(Error::Section("made with another slice width"));
    }

    let open: HashMap<u64, &Arc<Reader<T>>> = old
        .into_iter()
        .flat_map(Snapshot::readers)
        .map(|file| (file.meta.id, file))
        .collect();
    let mut seen = HashSet::new();
    let mut slices = Slices::new();
    for (slice, runs) in &section.slices {
        let mut opened = Vec::new();
        for (level, files) in runs {
            let mut readers = Vec::new();
            for &meta in files {
                if meta.id >= section.next_id || !seen.insert(meta.id) {
                    return Err(Error::Section("a file number that does not fit"));
                }
                let held = open
                    .get(&meta.id)
                    .filter(|file| file.meta == meta && file.has_index());
                if let Some(&file) = held {
                    readers.push(Arc::clone(file));
                    continue;
                }
                let file = Reader::open_within(dir, meta, room)?;
                room = room.saturating_sub(file.index_bytes());
                readers.push(Arc::new(file));
            }
            if readers.is_empty() {
                return Err(Error::Section("a run without files"));
            }
            opened.push(Run {
                level: *level,
                files: readers,
            });
        }
        slices.insert(*slice, opened);
    }

    let snapshot = Snapshot {
        shift: options.shift,
        slices: Arc::new(slices),
        _own: None,
    };
    Ok((section.next_id, snapshot))
}

impl<T: Table> Snapshot<T> {
    /// Opens the table as `section` names it, to read only, beside a
    /// [`Store`] in this or another process. It creates, changes and deletes
    /// nothing. The files stay readable here after the writer deletes them,
    /// and take disk space until this and every snapshot cloned from it are
    /// dropped. `options.ram_bytes` is what it may keep in memory.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Gone`] if a file the section names is not there: the
    /// writer has committed a newer section, to be read and opened instead,
    /// or, if the section is still the one stored, the table has lost a file.
    /// Returns [`Error::Share`] if the indexes do not fit, or an error if
    /// the section does not fit or a file cannot be read or is damaged.
    pub fn open(dir: &Path, section: &[u8], options: Options) -> Result<Self, Error> {
        let (_, snapshot) = load::<T>(dir, section, &options, None, u64::MAX)?;
        let needed = memory::index_bytes(&snapshot);
        if needed > options.ram_bytes {
            return Err(Error::Share {
                path: dir.to_path_buf(),
                share: options.ram_bytes,
                needed,
            });
        }
        memory::fit(&snapshot, options.ram_bytes)?;
        Ok(snapshot)
    }

    /// [`Snapshot::open`] for a later section of a table that `old` has open:
    /// the files both name are shared, and nothing is read of them again.
    /// Here `options.ram_bytes` is the most the block indexes of the other
    /// files may take. No filter is read until [`Snapshot::fit`].
    ///
    /// # Errors
    ///
    /// As [`Snapshot::open`]. It takes no memory past `options.ram_bytes`.
    pub fn open_beside(
        dir: &Path,
        section: &[u8],
        options: Options,
        old: Option<&Self>,
    ) -> Result<Self, Error> {
        let (_, snapshot) = load::<T>(dir, section, &options, old, options.ram_bytes)?;
        Ok(snapshot)
    }

    /// The bytes of the block indexes and loaded filters of its files.
    #[must_use]
    pub fn loaded_bytes(&self) -> u64 {
        memory::loaded_bytes(self)
    }

    /// The bytes of the block indexes of its files.
    #[must_use]
    pub fn index_bytes(&self) -> u64 {
        memory::index_bytes(self)
    }

    /// The bytes of the block indexes of the files that `old` does not share.
    #[must_use]
    pub fn index_bytes_beside(&self, old: Option<&Self>) -> u64 {
        let shared = |file: &Arc<Reader<T>>| {
            old.is_some_and(|old| old.readers().any(|other| Arc::ptr_eq(other, file)))
        };

        self.readers()
            .filter(|file| !shared(file))
            .map(|file| file.index_bytes())
            .sum()
    }

    /// Drops and loads filters so that the files take `ram_bytes` at most:
    /// for a snapshot that was opened to read, since a filter is shared by
    /// all who hold its file.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Share`] if the block indexes alone take more, or an
    /// error if a filter cannot be read.
    pub fn fit(&self, ram_bytes: u64) -> Result<(), Error> {
        let needed = self.index_bytes();
        if needed > ram_bytes {
            let dir = self.readers().next().map(|file| file.dir());
            return Err(Error::Share {
                path: dir.unwrap_or(Path::new("")).to_path_buf(),
                share: ram_bytes,
                needed,
            });
        }
        memory::fit(self, ram_bytes)
    }
}

/// Memory a table of some size asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Needs {
    /// What it takes however little it is given: the indexes, and what a
    /// write of all the rows collects.
    pub minimum: u64,
    /// With every filter loaded as well.
    pub wanted: u64,
}

/// The sorted files of one table. It reads as its current [`Snapshot`].
pub struct Store<T: Table> {
    dir: PathBuf,
    options: Options,
    /// Past the number of every file the table has named.
    next_id: u64,
    /// The number the next new file gets, shared with the merges under way.
    allocator: Arc<AtomicU64>,
    merging: Vec<Weak<Busy>>,
    current: Snapshot<T>,
    /// Replaced files, not yet deleted.
    dropped: Vec<u64>,
    ledger: Ledger<T>,
    /// The most that replaced files held by readers may keep.
    views_bytes: u64,
}

impl<T: Table> Deref for Store<T> {
    type Target = Snapshot<T>;

    fn deref(&self) -> &Snapshot<T> {
        &self.current
    }
}

impl<T: Table> Store<T> {
    /// Opens the files that `section` names, in `dir`, which is created if
    /// needed. An empty section is a table with no rows.
    ///
    /// # Errors
    ///
    /// Returns an error if the section does not fit, or a file cannot be
    /// read or is not the one the section describes.
    pub fn open(dir: &Path, section: &[u8], options: Options) -> Result<Self, Error> {
        fs::create_dir_all(dir).map_err(Error::io(dir))?;

        let (next_id, current) = load::<T>(dir, section, &options, None, u64::MAX)?;

        // Past what a save that did not finish left, so that no new file
        // takes the name of an old one.
        let mut allocator = next_id;
        for entry in fs::read_dir(dir).map_err(Error::io(dir))? {
            let path = entry.map_err(Error::io(dir))?.path();
            if let Some((id, _)) = file_number(&path) {
                allocator = allocator.max(id.saturating_add(1));
            }
        }

        let store = Self {
            dir: dir.to_path_buf(),
            options,
            next_id,
            allocator: Arc::new(AtomicU64::new(allocator)),
            merging: Vec::new(),
            current,
            dropped: Vec::new(),
            ledger: Ledger::new(),
            views_bytes: u64::MAX,
        };
        store.check_share(options.ram_bytes, memory::index_bytes(&store.current))?;
        memory::fit(&store.current, options.ram_bytes)?;
        Ok(store)
    }

    /// The rows as they are now, for reading while the table changes.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot<T> {
        self.current.clone()
    }

    /// The files that are valid now, to be stored by the caller.
    #[must_use]
    pub fn section(&self) -> Vec<u8> {
        Section {
            shift: self.options.shift,
            next_id: self.next_id,
            slices: self
                .current
                .slices
                .iter()
                .map(|(&slice, runs)| {
                    let runs = runs
                        .iter()
                        .map(|run| (run.level, run.files.iter().map(|file| file.meta).collect()))
                        .collect();
                    (slice, runs)
                })
                .collect(),
        }
        .encode()
    }

    /// Writes rows. Their keys must strictly increase.
    ///
    /// # Errors
    ///
    /// Returns an error if the rows are out of order, a value cannot be
    /// stored, or a file cannot be written. The table is then unchanged.
    pub fn flush(
        &mut self,
        rows: impl IntoIterator<Item = (T::Key, T::Value)>,
    ) -> Result<(), Error> {
        let rows = rows.into_iter();
        // What an iterator does not say is counted as one full file.
        let count = rows
            .size_hint()
            .1
            .map_or(self.options.file_bytes / T::ROW_BYTES, |count| count as u64);
        let room = self.reserve(memory::writing::<T>(&self.options, count))?;
        let mut rows = rows.peekable();
        let mut slices = (*self.current.slices).clone();
        let mut created = Created::new(&self.dir);
        let mut previous = None;

        while let Some(&(key, _)) = rows.peek() {
            let slice = self.current.slice_of(&key);
            let current = &self.current;
            let of_slice =
                std::iter::from_fn(|| rows.next_if(|(key, _)| current.slice_of(key) == slice)).map(
                    |(key, value)| {
                        // Across files too, which each writer cannot see.
                        if previous.is_some_and(|previous| key <= previous) {
                            return Err(Error::Unsorted);
                        }
                        if !T::storable(&value) {
                            return Err(Error::Marker);
                        }
                        previous = Some(key);
                        Ok((key, value))
                    },
                );
            let files = write_files(
                &self.dir,
                &self.allocator,
                self.options,
                of_slice,
                &mut created,
            )?;
            // A slice comes up once if the keys are in order.
            slices
                .entry(slice)
                .or_default()
                .push(Run { level: 0, files });
        }

        drop(room);
        let next_id = created
            .ids
            .iter()
            .fold(self.next_id, |next_id, &id| next_id.max(id + 1));
        self.replace(slices, next_id)?;
        created.keep();
        Ok(())
    }

    /// Makes one merge, if a slice that has none under way has [`FAN_IN`]
    /// runs of one level. Says whether it did.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or written. The table is
    /// then unchanged.
    pub fn merge_step(&mut self) -> Result<bool, Error> {
        let Some(merge) = self.prepare_merge()? else {
            return Ok(false);
        };
        let merged = merge.run()?;
        self.install(merged)?;
        Ok(true)
    }

    /// Picks the next merge, if one is due in a slice that has none under
    /// way. Its memory is set aside until it is installed or dropped.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Share`] if the table's share has no room for it, or
    /// an error if a filter cannot be read.
    pub fn prepare_merge(&mut self) -> Result<Option<Merge<T>>, Error> {
        self.prepare_merge_beside(0)
    }

    /// [`Store::prepare_merge`], giving the merge up if a flush of `rows`
    /// rows would not fit in the share beside it.
    ///
    /// # Errors
    ///
    /// As [`Store::prepare_merge`].
    pub fn prepare_merge_beside(&mut self, rows: u64) -> Result<Option<Merge<T>>, Error> {
        let Some((slice, first)) = self.due() else {
            return Ok(None);
        };
        let room = self.reserve(memory::writing::<T>(&self.options, self.merge_rows()))?;
        if rows > 0 {
            let beside = self.ledger.own_bytes() + self.ledger.reserved();
            let flush = memory::writing::<T>(&self.options, rows);
            // Dropping `room` here gives the merge's memory back.
            self.check_share(
                self.options.ram_bytes,
                beside + memory::index_bytes(&self.current) + flush,
            )?;
        }
        let inputs = self.current.slices[&slice][first..first + FAN_IN].to_vec();
        let busy = Arc::new(Busy {
            slice,
            first_id: self.allocator.load(Ordering::Relaxed),
        });
        self.merging.retain(|merge| merge.strong_count() > 0);
        self.merging.push(Arc::downgrade(&busy));

        Ok(Some(Merge {
            dir: self.dir.clone(),
            options: self.options,
            next_id: Arc::clone(&self.allocator),
            inputs,
            // With nothing older below, a delete has nothing left to hide.
            deletes: first > 0,
            busy,
            room,
        }))
    }

    /// Swaps the files of a merge in for those it merged. Commit the new
    /// section as after a flush.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Stale`] if this table did not prepare the merge or
    /// no longer has its files, or an error if the change cannot be taken
    /// on. The table is then unchanged, and the merge's files are deleted.
    pub fn install(&mut self, merged: Merged<T>) -> Result<(), Error> {
        let Merged {
            inputs,
            output,
            mut created,
            busy,
            room,
        } = merged;
        let ours = self
            .merging
            .iter()
            .any(|merge| std::ptr::eq(merge.as_ptr(), Arc::as_ptr(&busy)));
        // By file number: other changes move the runs.
        let first = self.current.slices.get(&busy.slice).and_then(|runs| {
            runs.windows(inputs.len())
                .position(|window| window.iter().map(numbers).eq(inputs.iter().cloned()))
        });
        let (true, Some(first)) = (ours, first) else {
            return Err(Error::Stale(self.dir.clone()));
        };

        let next_id = output_files(output.as_ref())
            .map(|file| file.meta.id + 1)
            .fold(self.next_id, u64::max);
        let mut slices = (*self.current.slices).clone();
        let runs = slices.entry(busy.slice).or_default();
        runs.splice(first..first + inputs.len(), output);
        if runs.is_empty() {
            slices.remove(&busy.slice);
        }

        drop(room);
        self.replace(slices, next_id)?;
        created.keep();
        self.dropped.extend(inputs.into_iter().flatten());
        Ok(())
    }

    /// Takes on new slices, whose files are all written.
    fn replace(&mut self, slices: Slices<T>, next_id: u64) -> Result<(), Error> {
        sync_dir(&self.dir)?;
        let next = Snapshot {
            shift: self.current.shift,
            slices: Arc::new(slices),
            _own: None,
        };
        let kept: HashSet<u64> = next.readers().map(|file| file.meta.id).collect();
        let replaced: Vec<Arc<Reader<T>>> = self
            .current
            .readers()
            .filter(|file| !kept.contains(&file.meta.id))
            .cloned()
            .collect();

        // Until the change is taken on, the old files and the new are both
        // in memory.
        let beside = self.ledger.own_bytes()
            + self.ledger.reserved()
            + replaced.iter().map(|file| file.index_bytes()).sum::<u64>();
        self.check_share(self.options.ram_bytes, beside + memory::index_bytes(&next))?;
        let stuck: u64 = replaced
            .iter()
            .filter(|file| file.filter_loaded() && !file.drop_filter())
            .map(|file| file.filter_bytes())
            .sum();
        // Before the change is taken on, so that a failure changes nothing.
        let taken = beside + stuck + self.ledger.stuck();
        memory::fit(&next, self.options.ram_bytes.saturating_sub(taken))?;

        for file in &replaced {
            self.ledger.retire(file);
        }
        self.current = next;
        self.next_id = next_id;
        drop(replaced);
        self.ledger.trim(self.views_bytes);
        Ok(())
    }

    /// Changes the table's share, dropping or loading filters to match.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Share`] if what has to be in memory does not fit
    /// `ram_bytes`, and keeps the old share. Returns an error if a filter
    /// cannot be read.
    pub fn set_ram_bytes(&mut self, ram_bytes: u64) -> Result<(), Error> {
        self.ledger.trim(self.views_bytes);
        let beside = self.ledger.own_bytes() + self.ledger.reserved();
        self.check_share(ram_bytes, beside + memory::index_bytes(&self.current))?;
        self.options.ram_bytes = ram_bytes;
        let room = ram_bytes.saturating_sub(beside + self.ledger.stuck());
        memory::fit(&self.current, room)
    }

    /// The smallest share in which a flush of `rows` rows runs, and the
    /// merge that is due, if any.
    #[must_use]
    pub fn minimum_bytes(&self, rows: u64) -> u64 {
        let rows = rows.max(self.merge_rows());
        self.ledger.own_bytes()
            + self.ledger.reserved()
            + memory::index_bytes(&self.current)
            + memory::writing::<T>(&self.options, rows)
    }

    /// Memory the table takes now: indexes and loaded filters, the indexes
    /// of replaced files that views hold, and what running writes set aside.
    /// What readers' views hold is outside the share, up to their cap.
    #[must_use]
    pub fn held_bytes(&self) -> u64 {
        memory::loaded_bytes(&self.current) + self.pinned_bytes() + self.ledger.reserved()
    }

    /// The part of [`Store::held_bytes`] that stays only because a view
    /// holds files that were replaced.
    #[must_use]
    pub fn pinned_bytes(&self) -> u64 {
        self.ledger.own_bytes() + self.ledger.view_bytes() + self.ledger.stuck()
    }

    /// Sets the most bytes that replaced files held only by readers' views
    /// may keep, outside the table's share. Past it the oldest of them stop
    /// reading, and nothing here ever waits or fails for a reader. Without
    /// a call they all stay.
    pub fn set_views_bytes(&mut self, bytes: u64) {
        self.views_bytes = bytes;
        self.ledger.trim(bytes);
    }

    /// A view for the writer to read through while the table changes under
    /// it, such as during a save. It always reads, and what it holds counts
    /// in the share. A clone of it is a reader's view.
    #[must_use]
    pub fn keep(&mut self) -> Snapshot<T> {
        let ids = self.current.readers().map(|file| file.meta.id).collect();

        Snapshot {
            _own: Some(self.ledger.keep(ids)),
            ..self.current.clone()
        }
    }

    /// Rows that the next merge step rewrites, 0 if none is due.
    fn merge_rows(&self) -> u64 {
        self.due()
            .and_then(|(slice, first)| self.current.slices.get(&slice)?.get(first..first + FAN_IN))
            .map_or(0, |runs| {
                runs.iter()
                    .flat_map(|run| &run.files)
                    .map(|file| file.rows())
                    .sum()
            })
    }

    /// The merge to make next, leaving out the slices that have one under
    /// way.
    fn due(&self) -> Option<(u32, usize)> {
        let busy: HashSet<u32> = self
            .merging
            .iter()
            .filter_map(Weak::upgrade)
            .map(|merge| merge.slice)
            .collect();
        due(&self.current.slices, &busy)
    }

    /// Sets `bytes` aside for a write until the token is dropped, and drops
    /// filters to make room.
    fn reserve(&mut self, bytes: u64) -> Result<Arc<u64>, Error> {
        self.ledger.trim(self.views_bytes);
        let beside = self.ledger.own_bytes() + self.ledger.reserved() + bytes;
        self.check_share(
            self.options.ram_bytes,
            beside + memory::index_bytes(&self.current),
        )?;
        let room = self
            .options
            .ram_bytes
            .saturating_sub(beside + self.ledger.stuck());
        memory::fit(&self.current, room)?;
        Ok(self.ledger.set_aside(bytes))
    }

    fn check_share(&self, share: u64, needed: u64) -> Result<(), Error> {
        if needed > share {
            return Err(Error::Share {
                path: self.dir.clone(),
                share,
                needed,
            });
        }
        Ok(())
    }

    /// The memory a table of `rows` rows asks for.
    #[must_use]
    pub fn needs(options: &Options, rows: u64) -> Needs {
        let blocks = rows * T::ROW_BYTES / options.block_bytes as u64 + 1;
        let index = blocks * size_of::<(T::Key, u64)>() as u64;
        let filters = if options.filter {
            rows * filter::BITS_PER_KEY / 8
        } else {
            0
        };
        let minimum = index + memory::writing::<T>(options, rows);
        Needs {
            minimum,
            wanted: minimum + filters,
        }
    }

    /// Deletes the replaced files that `stored`, the section the caller has
    /// made durable, no longer names.
    ///
    /// # Errors
    ///
    /// Returns an error if the section does not fit or a file cannot be
    /// deleted.
    pub fn committed(&mut self, stored: &[u8]) -> Result<(), Error> {
        let named: HashSet<u64> = Section::decode(stored)?
            .files()
            .map(|file| file.id)
            .collect();
        let mut kept = Vec::new();
        let mut failed = None;
        for id in std::mem::take(&mut self.dropped) {
            if named.contains(&id) {
                kept.push(id);
                continue;
            }
            let path = file::path_of(&self.dir, id);
            match fs::remove_file(&path) {
                Err(error) if error.kind() != ErrorKind::NotFound => {
                    // Tried again after the next commit.
                    kept.push(id);
                    failed.get_or_insert(Error::io(&path)(error));
                }
                _ => {}
            }
        }
        self.dropped = kept;
        failed.map_or(Ok(()), Err)
    }

    /// Deletes the files that a crash left behind: those that are neither in
    /// the table nor waiting for [`Store::committed`]. While a merge is under
    /// way, only those older than it.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be read or a file cannot be
    /// deleted.
    pub fn sweep(&self) -> Result<(), Error> {
        let named: HashSet<u64> = self
            .current
            .readers()
            .map(|file| file.meta.id)
            .chain(self.dropped.iter().copied())
            .collect();

        // A merge under way writes files that nothing names yet.
        let under_way = self
            .merging
            .iter()
            .filter_map(Weak::upgrade)
            .map(|merge| merge.first_id)
            .min()
            .unwrap_or(u64::MAX);

        for entry in fs::read_dir(&self.dir).map_err(Error::io(&self.dir))? {
            let path = entry.map_err(Error::io(&self.dir))?.path();
            let Some((id, unfinished)) = file_number(&path) else {
                continue;
            };
            if id < under_way && (unfinished || !named.contains(&id)) {
                fs::remove_file(&path).map_err(Error::io(&path))?;
            }
        }
        Ok(())
    }

    /// Reads every file from end to end and checks it.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or is damaged.
    pub fn verify(&self) -> Result<(), Error> {
        self.current.readers().try_for_each(|file| file.verify())
    }
}

/// The number in the name of a table's file, and whether it was still being
/// written.
fn file_number(path: &Path) -> Option<(u64, bool)> {
    let name = path.file_name()?.to_str()?;
    let (name, unfinished) = match name.strip_suffix(".tmp") {
        Some(name) => (name, true),
        None => (name, false),
    };
    let number = name
        .strip_suffix(".sorted")
        .filter(|number| number.len() == 16)?;

    Some((u64::from_str_radix(number, 16).ok()?, unfinished))
}

fn sync_dir(dir: &Path) -> Result<(), Error> {
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(Error::io(dir))
}

/// Writes rows as the files of one run, taking numbers from `next_id` and
/// noting them in `created`.
fn write_files<T: Table>(
    dir: &Path,
    next_id: &AtomicU64,
    options: Options,
    rows: impl Iterator<Item = Result<(T::Key, T::Value), Error>>,
    created: &mut Created,
) -> Result<Vec<Arc<Reader<T>>>, Error> {
    let mut rows = rows.peekable();
    let mut files = Vec::new();
    while rows.peek().is_some() {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        created.ids.push(id);
        let mut writer = Writer::<T>::create(dir, id, options)?;
        for row in rows.by_ref() {
            let (key, value) = row?;
            if writer.push(key, value)? {
                break;
            }
        }
        let meta = writer.finish()?;
        files.push(Arc::new(Reader::open(dir, meta)?));
    }
    Ok(files)
}

/// The slice and first run of the next merge: the oldest [`FAN_IN`] runs of
/// the lowest level that has that many in a slice. Levels never grow from
/// older to newer runs, so the runs of a level are next to each other.
fn due<T: Table>(slices: &BTreeMap<u32, Vec<Run<T>>>, busy: &HashSet<u32>) -> Option<(u32, usize)> {
    slices
        .iter()
        .filter(|(slice, _)| !busy.contains(slice))
        .filter_map(|(&slice, runs)| {
            let mut end = runs.len();
            for group in runs.chunk_by(|a, b| a.level == b.level).rev() {
                end -= group.len();
                if group.len() >= FAN_IN {
                    return Some((group[0].level, slice, end));
                }
            }
            None
        })
        .min()
        .map(|(_, slice, first)| (slice, first))
}
