//! Reading: a [`Snapshot`] is the files that were valid at one moment, held
//! open.

use std::collections::{BTreeMap, HashSet, btree_map};
use std::sync::Arc;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::threads::{ThreadsKey, ThreadsValue};

use crate::Error;
use crate::file::Reader;
use crate::table::{Fixed, History, Table};

/// A row of a table.
pub(crate) type Row<T> = (<T as Table>::Key, <T as Table>::Value);

/// The files of one run in one slice, in key order.
pub(crate) struct Run<T: Table> {
    /// 0 for a flush, one more after each merge.
    pub(crate) level: u32,
    pub(crate) files: Vec<Arc<Reader<T>>>,
}

impl<T: Table> Clone for Run<T> {
    fn clone(&self) -> Self {
        Self {
            level: self.level,
            files: self.files.clone(),
        }
    }
}

impl<T: Table> Run<T> {
    /// The file and block where the last row at or before `key` is.
    fn block_at_or_before(&self, key: &T::Key) -> Result<Option<(&Reader<T>, usize)>, Error> {
        let Some(file) = self
            .files
            .partition_point(|file| file.first_key() <= *key)
            .checked_sub(1)
        else {
            return Ok(None);
        };
        let file = &self.files[file];
        Ok(Some((file, file.block_of(key)?)))
    }

    /// Whether the run can have a row from `from` to `to`. It reads nothing.
    fn reaches(&self, from: &T::Key, to: &T::Key) -> bool {
        let after = self.files.partition_point(|file| file.first_key() <= *to);
        after
            .checked_sub(1)
            .is_some_and(|file| self.files[file].last >= *from)
    }

    /// The row with the largest key at or before `key`, unless the filter of
    /// the file it would be in says that file has nothing of `key`: for
    /// `threads`, no row of its address. Without a filter the row is read.
    fn at_or_before(&self, key: &T::Key) -> Result<Option<Row<T>>, Error> {
        let Some((file, block)) = self.block_at_or_before(key)? else {
            return Ok(None);
        };
        // An address's last row is in this file if the run has any: the
        // later files start past all of its keys.
        if !file.may_hold(key) {
            return Ok(None);
        }
        let mut rows = Vec::new();
        file.read_block(block, &mut rows)?;
        let after = rows.partition_point(|(found, _)| found <= key);
        Ok(after.checked_sub(1).map(|number| rows[number]))
    }

    /// The value of `key`, which may be a delete.
    fn get(&self, key: &T::Key) -> Result<Option<T::Value>, Error> {
        let Some((file, block)) = self.block_at_or_before(key)? else {
            return Ok(None);
        };
        if *key > file.last || !file.may_hold(key) {
            return Ok(None);
        }
        let mut rows = Vec::new();
        file.read_block(block, &mut rows)?;
        Ok(rows
            .binary_search_by(|(found, _)| found.cmp(key))
            .ok()
            .map(|number| rows[number].1))
    }
}

/// The runs of each slice, oldest first.
pub(crate) type Slices<T> = BTreeMap<u32, Vec<Run<T>>>;

/// The rows of a table as they were when the snapshot was taken. It holds
/// its files open, and it can be used from other threads.
///
/// A reader's view is kept only while what such views hold fits the cap the
/// writer set ([`crate::Store::set_views_bytes`]). Past it, a read of a file
/// that was replaced since gives [`Error::StaleView`]: take a new snapshot.
/// The writer's own view ([`crate::Store::keep`]) never does.
pub struct Snapshot<T: Table> {
    /// A key's slice is its first four bytes shifted right by this.
    pub(crate) shift: u32,
    pub(crate) slices: Arc<Slices<T>>,
    /// The mark of the writer's own view. A clone is a reader's and has
    /// none.
    pub(crate) _own: Option<Arc<HashSet<u64>>>,
}

impl<T: Table> Clone for Snapshot<T> {
    fn clone(&self) -> Self {
        Self {
            shift: self.shift,
            slices: Arc::clone(&self.slices),
            _own: None,
        }
    }
}

impl<T: Table> Snapshot<T> {
    pub(crate) fn slice_of(&self, key: &T::Key) -> u32 {
        T::prefix(key).checked_shr(self.shift).unwrap_or(0)
    }

    fn runs(&self, key: &T::Key) -> &[Run<T>] {
        self.slices
            .get(&self.slice_of(key))
            .map_or(&[], Vec::as_slice)
    }

    /// The value of the newest row of `key`, which may be a delete.
    fn newest(&self, key: &T::Key) -> Result<Option<T::Value>, Error> {
        for run in self.runs(key).iter().rev() {
            if let Some(value) = run.get(key)? {
                return Ok(Some(value));
            }
        }
        Ok(None)
    }

    /// The most runs any slice has. A read of a key looks at up to that
    /// many files, so a writer lets merges catch up when it grows large.
    #[must_use]
    pub fn most_runs(&self) -> usize {
        self.slices.values().map(Vec::len).max().unwrap_or(0)
    }

    /// The number of files, each of which is held open.
    #[must_use]
    pub fn files(&self) -> usize {
        self.readers().count()
    }

    pub(crate) fn readers(&self) -> impl Iterator<Item = &Arc<Reader<T>>> {
        self.slices.values().flatten().flat_map(|run| &run.files)
    }

    /// The rows with keys from `from` to `to`, both included, in key order.
    /// Deleted keys are left out.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or is damaged, here or
    /// while iterating.
    pub fn range(&self, from: T::Key, to: T::Key) -> Result<Scan<'_, T>, Error> {
        let (low, high) = (self.slice_of(&from), self.slice_of(&to));
        let slices = (from <= to).then(|| self.slices.range(low..=high));
        let mut scan = Scan {
            slices,
            cursors: Vec::new(),
            from: Some(from),
            to: Some(to),
            deletes: false,
        };
        scan.fill()?;
        Ok(scan)
    }

    /// Every row, in key order. Deleted keys are left out.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or is damaged, here or
    /// while iterating.
    pub fn rows(&self) -> Result<Scan<'_, T>, Error> {
        let mut scan = Scan {
            slices: Some(self.slices.range(..)),
            cursors: Vec::new(),
            from: None,
            to: None,
            deletes: false,
        };
        scan.fill()?;
        Ok(scan)
    }
}

impl<const K: usize, const V: usize> Snapshot<Fixed<K, V>> {
    /// The value of `key`, or `None` if it is not there or deleted.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or is damaged.
    pub fn get(&self, key: &[u8; K]) -> Result<Option<[u8; V]>, Error> {
        Ok(self.newest(key)?.flatten())
    }
}

impl Snapshot<History> {
    /// The rows of an address, in chain order.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or is damaged, here or
    /// while iterating.
    pub fn history(&self, addr_id: AddrId) -> Result<Scan<'_, History>, Error> {
        self.range(first_key_of(addr_id), last_key_of(addr_id))
    }

    /// The last row of an address, which holds its balance.
    ///
    /// The runs must be written in chain order: none holds a row of a block
    /// before those in the runs written earlier, except a row stored again.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or is damaged.
    pub fn last(&self, addr_id: AddrId) -> Result<Option<(ThreadsKey, ThreadsValue)>, Error> {
        let (first, key) = (first_key_of(addr_id), last_key_of(addr_id));
        // Newest first, so the first run with a row of the address has its
        // last one, and the newer row of a key stored twice.
        for run in self.runs(&key).iter().rev() {
            // So that an address with no row, such as a new one, costs no
            // read of a run that cannot have it.
            if run.reaches(&first, &key)
                && let Some(row) = run.at_or_before(&key)?
                && row.0.addr_id == addr_id
            {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

fn first_key_of(addr_id: AddrId) -> ThreadsKey {
    ThreadsKey {
        addr_id,
        height: Height(0),
        tx_index: TxIndex(0),
    }
}

fn last_key_of(addr_id: AddrId) -> ThreadsKey {
    ThreadsKey {
        addr_id,
        height: Height(u32::MAX),
        tx_index: TxIndex(u32::MAX),
    }
}

/// Walks the rows of one run.
struct Cursor<'a, T: Table> {
    files: &'a [Arc<Reader<T>>],
    from: Option<T::Key>,
    file: usize,
    block: usize,
    rows: Vec<Row<T>>,
    row: usize,
}

impl<'a, T: Table> Cursor<'a, T> {
    fn new(run: &'a Run<T>, from: Option<T::Key>) -> Result<Self, Error> {
        let mut file = 0;
        let mut block = 0;
        if let Some(from) = from {
            file = run.files.partition_point(|file| file.last < from);
            if let Some(reader) = run.files.get(file) {
                block = reader.block_of(&from)?;
            }
        }

        Ok(Self {
            files: &run.files,
            from,
            file,
            block,
            rows: Vec::new(),
            row: 0,
        })
    }

    fn next(&mut self) -> Result<Option<Row<T>>, Error> {
        loop {
            while let Some(&row) = self.rows.get(self.row) {
                self.row += 1;
                if self.from.is_none_or(|from| row.0 >= from) {
                    return Ok(Some(row));
                }
            }

            let Some(reader) = self.files.get(self.file) else {
                return Ok(None);
            };
            if self.block < reader.blocks() {
                reader.read_block(self.block, &mut self.rows)?;
                self.row = 0;
                self.block += 1;
            } else {
                self.file += 1;
                self.block = 0;
            }
        }
    }
}

/// Rows in key order, the newest of each key. It stops after an error.
pub struct Scan<'a, T: Table> {
    /// The slices still to read. A slice holds all keys of its range, so
    /// they are read one after the other.
    slices: Option<btree_map::Range<'a, u32, Vec<Run<T>>>>,
    /// The runs being read, oldest first, each with its next row.
    cursors: Vec<(Row<T>, Cursor<'a, T>)>,
    from: Option<T::Key>,
    to: Option<T::Key>,
    /// Whether rows that delete a key are given too.
    deletes: bool,
}

impl<'a, T: Table> Scan<'a, T> {
    /// Over some runs of one slice, deletes included, for a merge.
    pub(crate) fn merging(runs: &'a [Run<T>], deletes: bool) -> Result<Self, Error> {
        let mut scan = Self {
            slices: None,
            cursors: Vec::new(),
            from: None,
            to: None,
            deletes,
        };
        scan.open(runs)?;
        Ok(scan)
    }

    fn open(&mut self, runs: &'a [Run<T>]) -> Result<(), Error> {
        for run in runs {
            let mut cursor = Cursor::new(run, self.from)?;
            if let Some(row) = cursor.next()? {
                self.cursors.push((row, cursor));
            }
        }
        Ok(())
    }

    /// Moves on to the next slice with rows, if the last one is read.
    fn fill(&mut self) -> Result<(), Error> {
        while self.cursors.is_empty() {
            let Some((_, runs)) = self.slices.as_mut().and_then(Iterator::next) else {
                break;
            };
            self.open(runs)?;
        }
        Ok(())
    }

    /// The next key's newest row, and every run moved past that key.
    fn step(&mut self) -> Result<Option<Row<T>>, Error> {
        self.fill()?;
        // There are few runs, so the smallest is found by looking at each.
        let Some(key) = self.cursors.iter().map(|(row, _)| row.0).min() else {
            return Ok(None);
        };
        if self.to.is_some_and(|to| key > to) {
            return Ok(None);
        }

        let mut newest = None;
        let mut number = 0;
        while number < self.cursors.len() {
            let (row, cursor) = &mut self.cursors[number];
            if row.0 == key {
                newest = Some(*row);
                let Some(next) = cursor.next()? else {
                    self.cursors.remove(number);
                    continue;
                };
                *row = next;
            }
            number += 1;
        }
        Ok(newest)
    }
}

impl<T: Table> Iterator for Scan<'_, T> {
    type Item = Result<(T::Key, T::Value), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.step() {
                Ok(Some(row)) if !self.deletes && T::is_delete(&row.1) => {}
                Ok(Some(row)) => return Some(Ok(row)),
                Ok(None) => break,
                Err(error) => {
                    self.cursors.clear();
                    self.slices = None;
                    return Some(Err(error));
                }
            }
        }
        self.cursors.clear();
        self.slices = None;
        None
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::FileExt;
    use std::path::Path;

    use super::*;
    use crate::{FAN_IN, Options, Store, filter};

    /// Small files and blocks, and one slice.
    fn options(filtered: Options) -> Options {
        Options {
            ram_bytes: u64::MAX,
            block_bytes: 64,
            file_bytes: 1024,
            ..filtered
        }
    }

    fn row(addr_id: u32, height: u32) -> Row<History> {
        let key = ThreadsKey {
            addr_id: AddrId(addr_id),
            height: Height(height),
            tx_index: TxIndex(0),
        };
        (key, ThreadsValue { balance: 1 })
    }

    /// Rows of the even addresses below 600 at `height`, address 300 with
    /// enough of them to fill files of its own.
    fn rows(height: u32) -> Vec<Row<History>> {
        (0..300)
            .flat_map(|n| {
                let count = if n == 150 { 400 } else { 1 };
                (0..count).map(move |more| row(2 * n, 1000 * height + more))
            })
            .collect()
    }

    fn open(dir: &Path, section: &[u8], filtered: Options) -> Store<History> {
        Store::open(dir, section, options(filtered)).unwrap()
    }

    /// The addresses that have a row in `file`.
    fn addresses(file: &Reader<History>) -> Vec<u32> {
        let mut found = Vec::new();
        let mut rows = Vec::new();
        for block in 0..file.blocks() {
            file.read_block(block, &mut rows).unwrap();
            found.extend(rows.iter().map(|(key, _)| key.addr_id.0));
        }
        found.dedup();
        found
    }

    /// Checks that each file has a filter of 14 bits for each of its
    /// addresses, which passes all of them and few others.
    fn check_filters(store: &Store<History>) {
        let mut others = 0;
        let mut passed = 0;
        for file in store.readers() {
            let own = addresses(file);
            assert!(file.filter_loaded());
            assert_eq!(file.filter_bytes(), filter::size(own.len() as u64));
            for &addr_id in &own {
                assert!(file.may_hold(&row(addr_id, u32::MAX).0), "{addr_id}");
            }
            for addr_id in 0..1000 {
                if !own.contains(&addr_id) {
                    others += 1;
                    passed += u32::from(file.may_hold(&row(addr_id, 0).0));
                }
            }
        }
        assert!(passed < others / 10, "{passed} of {others} passed");
    }

    #[test]
    fn a_history_filter_holds_the_addresses_of_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &[], Options::history());
        store.flush(rows(1)).unwrap();

        assert!(store.files() > 2);
        check_filters(&store);
        // Across the files of address 300, its last row is still found.
        assert_eq!(store.last(AddrId(300)).unwrap(), Some(row(300, 1399)));
        assert_eq!(store.last(AddrId(301)).unwrap(), None);
    }

    #[test]
    fn a_file_without_the_address_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &[], Options::history());
        store.flush([row(15, 1)]).unwrap();
        store.flush([row(10, 2), row(20, 2)]).unwrap();

        // Damages the block of the newer file, which would show if read.
        let newer = store.readers().last().unwrap().meta.id;
        let path = dir.path().join(format!("{newer:016x}.sorted"));
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.write_all_at(&[0xFF], 16).unwrap();
        assert!(store.last(AddrId(10)).is_err());

        assert_eq!(store.last(AddrId(15)).unwrap(), Some(row(15, 1)));
    }

    #[test]
    fn a_merge_gives_files_without_a_filter_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &[], Options::ids());
        for height in 1..FAN_IN {
            store.flush(rows(u32::try_from(height).unwrap())).unwrap();
        }
        assert!(store.readers().all(|file| file.filter_bytes() == 0));

        let section = store.section();
        drop(store);
        let mut store = open(dir.path(), &section, Options::history());
        store.flush(rows(4)).unwrap();
        // Old files without a filter beside new ones with one.
        assert!(store.readers().any(|file| file.filter_bytes() == 0));
        assert!(store.readers().any(|file| file.filter_bytes() > 0));
        assert_eq!(store.last(AddrId(8)).unwrap(), Some(row(8, 4000)));

        assert!(store.merge_step().unwrap());
        check_filters(&store);
        assert_eq!(store.last(AddrId(300)).unwrap(), Some(row(300, 4399)));
        assert_eq!(store.last(AddrId(9)).unwrap(), None);
    }

    #[test]
    fn a_history_filter_counts_in_the_share_and_goes_first() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), &[], Options::history());
        store.flush(rows(1)).unwrap();
        let indexes = store.index_bytes();
        let filters: u64 = store.readers().map(|file| file.filter_bytes()).sum();
        assert!(filters > 0);
        assert_eq!(store.held_bytes(), indexes + filters);

        store.set_ram_bytes(indexes).unwrap();
        assert_eq!(store.held_bytes(), indexes);
        assert_eq!(store.last(AddrId(8)).unwrap(), Some(row(8, 1000)));
        assert_eq!(store.last(AddrId(9)).unwrap(), None);
    }
}
