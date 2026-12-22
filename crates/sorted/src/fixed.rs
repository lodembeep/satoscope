//! What the parts that keep fixed-width rows code against, so that they can
//! test without files.

use crate::{Error, Fixed, Snapshot, Store};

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

    /// The table as it is now.
    fn snapshot(&self) -> Self::Snapshot;

    /// Gives every key that is there to `f`, in key order.
    ///
    /// # Errors
    ///
    /// Returns an error if the rows cannot be read.
    fn for_each(&self, f: impl FnMut(&[u8; K], &[u8; V])) -> Result<(), Error>;

    /// What to store in the engine's list.
    fn section(&self) -> Vec<u8>;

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

    fn flush(
        &mut self,
        rows: impl IntoIterator<Item = ([u8; K], Option<[u8; V]>)>,
    ) -> Result<(), Error> {
        Store::flush(self, rows)
    }

    fn merge_step(&mut self) -> Result<bool, Error> {
        Store::merge_step(self)
    }

    fn snapshot(&self) -> Self::Snapshot {
        Store::snapshot(self)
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

    fn committed(&mut self, stored: &[u8]) -> Result<(), Error> {
        Store::committed(self, stored)
    }
}
