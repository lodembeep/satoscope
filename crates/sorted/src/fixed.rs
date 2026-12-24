//! What the parts that keep fixed-width rows code against, so that they can
//! test without files.

use crate::{Error, Fixed, Merge, Merged, Snapshot, Store};

/// Looks keys up.
pub trait FixedReader<const K: usize, const V: usize> {
    /// The value of `key`, or `None` if it is not there or deleted.
    ///
    /// # Errors
    ///
    /// Returns an error if the key cannot be read.
    fn get(&self, key: &[u8; K]) -> Result<Option<[u8; V]>, Error>;
}

/// A table of `K` byte keys and `V` byte values.
pub trait FixedTable<const K: usize, const V: usize>: FixedReader<K, V> {
    /// The table as it was at one moment, for another thread.
    type Snapshot: FixedReader<K, V> + Clone + Send + Sync + 'static;
    /// A merge that is picked and not yet run.
    type Merge: Send + 'static;
    /// A merge that has run and is to be installed.
    type Merged: Send + 'static;

    /// Writes rows with strictly increasing keys. `None` deletes a key, and
    /// an empty batch does nothing. It is all or nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the rows cannot be written. The table is then
    /// unchanged.
    fn flush(
        &mut self,
        rows: impl IntoIterator<Item = ([u8; K], Option<[u8; V]>)>,
    ) -> Result<(), Error>;

    /// Makes one merge. `false` if there was none to make.
    ///
    /// # Errors
    ///
    /// Returns an error if the merge fails. The table is then unchanged.
    fn merge_step(&mut self) -> Result<bool, Error>;

    /// Picks a merge to run elsewhere, or `None` if there is none to start.
    ///
    /// # Errors
    ///
    /// Returns an error if the memory it needs does not fit the share.
    fn prepare_merge(&mut self) -> Result<Option<Self::Merge>, Error>;

    /// The most disk space a merge takes: the size of what it reads.
    fn merge_bytes(merge: &Self::Merge) -> u64;

    /// The most runs a slice of the table has, which merges bring down.
    fn most_runs(&self) -> usize;

    /// Writes the files of a merge. It needs no access to the table.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or written.
    fn run_merge(merge: Self::Merge) -> Result<Self::Merged, Error>;

    /// Puts a merge that has run in place.
    ///
    /// # Errors
    ///
    /// Returns an error if it cannot be. The table is then unchanged.
    fn install(&mut self, merged: Self::Merged) -> Result<(), Error>;

    /// The table as it is now.
    fn snapshot(&self) -> Self::Snapshot;

    /// A view for the writer itself, which always reads. A clone of it is a
    /// reader's view.
    fn keep(&mut self) -> Self::Snapshot;

    /// Sets the most memory that readers' views of replaced files may keep.
    fn set_views_bytes(&mut self, bytes: u64);

    /// Gives every key that is there to `f`, in key order.
    ///
    /// # Errors
    ///
    /// Returns an error if the rows cannot be read.
    fn for_each(&self, f: impl FnMut(&[u8; K], &[u8; V])) -> Result<(), Error>;

    /// What to store in the engine's list.
    fn section(&self) -> Vec<u8>;

    /// The smallest share of memory in which a flush of `rows` rows runs,
    /// and the merge that is due, if any.
    fn minimum_bytes(&self, rows: u64) -> u64;

    /// Changes the table's share of memory.
    ///
    /// # Errors
    ///
    /// Returns an error if what has to be in memory does not fit, or a
    /// filter cannot be read.
    fn set_ram_bytes(&mut self, ram_bytes: u64) -> Result<(), Error>;

    /// Deletes what `stored`, the section now durable, no longer names.
    ///
    /// # Errors
    ///
    /// Returns an error if the files cannot be deleted.
    fn committed(&mut self, stored: &[u8]) -> Result<(), Error>;
}

impl<const K: usize, const V: usize> FixedReader<K, V> for Snapshot<Fixed<K, V>> {
    fn get(&self, key: &[u8; K]) -> Result<Option<[u8; V]>, Error> {
        Snapshot::get(self, key)
    }
}

impl<const K: usize, const V: usize> FixedReader<K, V> for Store<Fixed<K, V>> {
    fn get(&self, key: &[u8; K]) -> Result<Option<[u8; V]>, Error> {
        Snapshot::get(self, key)
    }
}

impl<const K: usize, const V: usize> FixedTable<K, V> for Store<Fixed<K, V>> {
    type Snapshot = Snapshot<Fixed<K, V>>;
    type Merge = Merge<Fixed<K, V>>;
    type Merged = Merged<Fixed<K, V>>;

    fn flush(
        &mut self,
        rows: impl IntoIterator<Item = ([u8; K], Option<[u8; V]>)>,
    ) -> Result<(), Error> {
        Store::flush(self, rows)
    }

    fn merge_step(&mut self) -> Result<bool, Error> {
        Store::merge_step(self)
    }

    fn prepare_merge(&mut self) -> Result<Option<Self::Merge>, Error> {
        Store::prepare_merge(self)
    }

    fn merge_bytes(merge: &Self::Merge) -> u64 {
        merge.input_bytes()
    }

    fn most_runs(&self) -> usize {
        Snapshot::most_runs(self)
    }

    fn run_merge(merge: Self::Merge) -> Result<Self::Merged, Error> {
        merge.run()
    }

    fn install(&mut self, merged: Self::Merged) -> Result<(), Error> {
        Store::install(self, merged)
    }

    fn snapshot(&self) -> Self::Snapshot {
        Store::snapshot(self)
    }

    fn keep(&mut self) -> Self::Snapshot {
        Store::keep(self)
    }

    fn set_views_bytes(&mut self, bytes: u64) {
        Store::set_views_bytes(self, bytes);
    }

    fn for_each(&self, mut f: impl FnMut(&[u8; K], &[u8; V])) -> Result<(), Error> {
        for row in self.rows()? {
            let (key, value) = row?;
            if let Some(value) = value {
                f(&key, &value);
            }
        }
        Ok(())
    }

    fn section(&self) -> Vec<u8> {
        Store::section(self)
    }

    fn minimum_bytes(&self, rows: u64) -> u64 {
        Store::minimum_bytes(self, rows)
    }

    fn set_ram_bytes(&mut self, ram_bytes: u64) -> Result<(), Error> {
        Store::set_ram_bytes(self, ram_bytes)
    }

    fn committed(&mut self, stored: &[u8]) -> Result<(), Error> {
        Store::committed(self, stored)
    }
}
