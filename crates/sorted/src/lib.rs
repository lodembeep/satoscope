#![deny(missing_docs)]

//! Sorted files that never change, for the tables of the storage engine that
//! are written at random places: `threads` ([`History`]), and `addr_dict`,
//! coins and balances ([`Fixed`]).
//!
//! The key space of a table is cut into fixed **slices**. A flush makes, in
//! each slice it has rows for, a **run**: files with key ranges that do not
//! overlap. [`FAN_IN`] runs of one level in a slice merge into one run of
//! the next, all in one [`Store::merge_step`]. So a merge needs spare disk
//! space for one slice, and leaves no state half way. The caller has to make
//! those steps often enough, or runs pile up and reads slow down.
//!
//! Which files are valid is in the table's [`Store::section`], which the
//! caller stores. After a flush or a merge step: store the section, then
//! call [`Store::committed`] with what was stored, which deletes the
//! replaced files. Until then they stay, so the section stored before still
//! opens.
//!
//! Each table has a directory of its own.

mod error;
mod file;
mod filter;
mod fixed;
mod memory;
mod read;
mod section;
mod table;
mod varint;

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use error::Error;
pub use fixed::{FixedReader, FixedTable};
pub use read::{Scan, Snapshot};
pub use table::{AddrDict, Fixed, History, HistoryBlock, Table};

use file::{Reader, Writer};
use memory::Ledger;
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
    /// Whether files get a filter that says which keys they cannot have.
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
    next_id: u64,
    current: Snapshot<T>,
    /// Replaced files, not yet deleted.
    dropped: Vec<u64>,
    ledger: Ledger<T>,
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
                    readers.push(Arc::new(Reader::open(dir, meta)?));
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

        let store = Self {
            dir: dir.to_path_buf(),
            options,
            next_id: section.next_id,
            current: Snapshot {
                shift: options.shift,
                slices: Arc::new(slices),
            },
            dropped: Vec::new(),
            ledger: Ledger::new(),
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
        let mut id = self.next_id;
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
            let files = write_files(&self.dir, &mut id, self.options, of_slice)?;
            // A slice comes up once if the keys are in order.
            slices
                .entry(slice)
                .or_default()
                .push(Run { level: 0, files });
        }

        drop(room);
        self.replace(slices, id)
    }

    /// Makes one merge, if a slice has [`FAN_IN`] runs of one level. Says
    /// whether it did.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or written. The table is
    /// then unchanged.
    pub fn merge_step(&mut self) -> Result<bool, Error> {
        let Some((slice, first)) = due(&self.current.slices) else {
            return Ok(false);
        };
        let room = self.reserve(memory::writing::<T>(&self.options, self.merge_rows()))?;
        let mut slices = (*self.current.slices).clone();
        let mut id = self.next_id;
        let runs = slices.entry(slice).or_default();
        let inputs = &runs[first..first + FAN_IN];

        // With nothing older below, a delete has nothing left to hide.
        let rows = Scan::merging(inputs, first > 0)?;
        let files = write_files(&self.dir, &mut id, self.options, rows)?;
        let level = inputs[0].level + 1;
        let replaced: Vec<u64> = inputs
            .iter()
            .flat_map(|run| &run.files)
            .map(|file| file.meta.id)
            .collect();
        let output = (!files.is_empty()).then_some(Run { level, files });
        runs.splice(first..first + FAN_IN, output);
        if runs.is_empty() {
            slices.remove(&slice);
        }

        drop(room);
        self.replace(slices, id)?;
        self.dropped.extend(replaced);
        Ok(true)
    }

    /// Takes on new slices, whose files are all written.
    fn replace(&mut self, slices: Slices<T>, next_id: u64) -> Result<(), Error> {
        File::open(&self.dir)
            .and_then(|dir| dir.sync_all())
            .map_err(Error::io(&self.dir))?;
        let next = Snapshot {
            shift: self.current.shift,
            slices: Arc::new(slices),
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
        let beside = self.ledger.pinned()
            + self.ledger.reserved()
            + replaced.iter().map(|file| file.index_bytes()).sum::<u64>();
        self.check_share(self.options.ram_bytes, beside + memory::index_bytes(&next))?;
        for file in &replaced {
            file.drop_filter();
        }
        // Before the change is taken on, so that a failure changes nothing.
        memory::fit(&next, self.options.ram_bytes - beside)?;

        for file in &replaced {
            self.ledger.retire(file);
        }
        self.current = next;
        self.next_id = next_id;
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
        let beside = self.ledger.pinned() + self.ledger.reserved();
        self.check_share(ram_bytes, beside + memory::index_bytes(&self.current))?;
        self.options.ram_bytes = ram_bytes;
        memory::fit(&self.current, ram_bytes - beside)
    }

    /// The smallest share in which a flush of `rows` rows runs, and the
    /// merge that is due, if any.
    #[must_use]
    pub fn minimum_bytes(&self, rows: u64) -> u64 {
        let rows = rows.max(self.merge_rows());
        self.ledger.pinned()
            + self.ledger.reserved()
            + memory::index_bytes(&self.current)
            + memory::writing::<T>(&self.options, rows)
    }

    /// Memory the table takes now: indexes and loaded filters, the indexes
    /// that only older snapshots hold, and what running writes set aside.
    #[must_use]
    pub fn held_bytes(&self) -> u64 {
        memory::loaded_bytes(&self.current) + self.ledger.pinned() + self.ledger.reserved()
    }

    /// The part of [`Store::held_bytes`] that stays only because an older
    /// snapshot holds files that were replaced.
    #[must_use]
    pub fn pinned_bytes(&self) -> u64 {
        self.ledger.pinned()
    }

    /// Rows that the next merge step rewrites, 0 if none is due.
    fn merge_rows(&self) -> u64 {
        due(&self.current.slices)
            .and_then(|(slice, first)| self.current.slices.get(&slice)?.get(first..first + FAN_IN))
            .map_or(0, |runs| {
                runs.iter()
                    .flat_map(|run| &run.files)
                    .map(|file| file.rows())
                    .sum()
            })
    }

    /// Sets `bytes` aside for a write until the token is dropped, and drops
    /// filters to make room.
    fn reserve(&mut self, bytes: u64) -> Result<Arc<u64>, Error> {
        let beside = self.ledger.pinned() + self.ledger.reserved() + bytes;
        self.check_share(
            self.options.ram_bytes,
            beside + memory::index_bytes(&self.current),
        )?;
        memory::fit(&self.current, self.options.ram_bytes - beside)?;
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
        for id in std::mem::take(&mut self.dropped) {
            if named.contains(&id) {
                kept.push(id);
                continue;
            }
            let path = file::path_of(&self.dir, id);
            fs::remove_file(&path).map_err(Error::io(&path))?;
        }
        self.dropped = kept;
        Ok(())
    }

    /// Deletes the files that a crash left behind: those that are neither in
    /// the table nor waiting for [`Store::committed`].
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

        for entry in fs::read_dir(&self.dir).map_err(Error::io(&self.dir))? {
            let path = entry.map_err(Error::io(&self.dir))?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let (name, unfinished) = match name.strip_suffix(".tmp") {
                Some(name) => (name, true),
                None => (name, false),
            };
            let Some(id) = name
                .strip_suffix(".sorted")
                .filter(|number| number.len() == 16)
                .and_then(|number| u64::from_str_radix(number, 16).ok())
            else {
                continue;
            };
            if unfinished || !named.contains(&id) {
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

/// Writes rows as the files of one run, taking numbers from `id`.
fn write_files<T: Table>(
    dir: &Path,
    id: &mut u64,
    options: Options,
    rows: impl Iterator<Item = Result<(T::Key, T::Value), Error>>,
) -> Result<Vec<Arc<Reader<T>>>, Error> {
    let mut rows = rows.peekable();
    let mut files = Vec::new();
    while rows.peek().is_some() {
        let mut writer = Writer::<T>::create(dir, *id, options)?;
        *id += 1;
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
fn due<T: Table>(slices: &BTreeMap<u32, Vec<Run<T>>>) -> Option<(u32, usize)> {
    slices
        .iter()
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
