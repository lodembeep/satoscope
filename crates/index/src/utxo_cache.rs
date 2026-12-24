//! Write-back cache in front of the UTXO map.
//!
//! New coins stay in memory until [`UtxoCache::flush`], so a coin spent
//! before the next flush never touches the disk.

use std::collections::HashMap;

use codec::records::utxo::{UtxoKey, UtxoValue};
use heed::{RoTxn, RwTxn};

use crate::IndexError;
use crate::utxo::UtxoDb;

/// A coin that differs from what is on disk.
#[derive(Debug, Clone, Copy)]
struct Change {
    /// The coin, or `None` once it is spent.
    value: Option<UtxoValue>,

    /// Whether the disk holds a copy, which a spend then has to delete.
    on_disk: bool,
}

/// Write-back cache in front of a [`UtxoDb`].
#[derive(Debug)]
pub struct UtxoCache<'env> {
    db: UtxoDb<'env>,

    /// Changes since the last flush.
    changes: HashMap<UtxoKey, Change>,

    hits: u64,
    misses: u64,
}

impl<'env> UtxoCache<'env> {
    /// Creates an empty cache in front of `db`.
    #[must_use]
    pub fn new(db: UtxoDb<'env>) -> Self {
        Self {
            db,
            changes: HashMap::new(),
            hits: 0,
            misses: 0,
        }
    }

    /// Adds a new coin. It reaches the disk at the next flush.
    pub fn insert(&mut self, key: UtxoKey, value: UtxoValue) {
        self.changes
            .entry(key)
            .or_insert(Change {
                value: None,
                on_disk: false,
            })
            .value = Some(value);
    }

    /// Reads a coin without spending it, or `None` if it is unknown or
    /// already spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(&self, txn: &RoTxn<'env>, key: &UtxoKey) -> Result<Option<UtxoValue>, IndexError> {
        match self.changes.get(key) {
            Some(change) => Ok(change.value),
            None => self.db.get(txn, key),
        }
    }

    /// Takes a coin out of the map and returns it, or `None` if the coin
    /// is unknown or already spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn take(
        &mut self,
        txn: &RoTxn<'env>,
        key: &UtxoKey,
    ) -> Result<Option<UtxoValue>, IndexError> {
        if let Some(change) = self.changes.get_mut(key) {
            let value = change.value.take();

            if value.is_some() {
                self.hits += 1;
            }
            if !change.on_disk {
                self.changes.remove(key);
            }

            return Ok(value);
        }

        let value = self.db.get(txn, key)?;

        if value.is_some() {
            self.misses += 1;
            self.changes.insert(
                *key,
                Change {
                    value: None,
                    on_disk: true,
                },
            );
        }

        Ok(value)
    }

    /// Writes every change to disk in key order and empties the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB write fails.
    pub fn flush(&mut self, wtxn: &mut RwTxn<'env>) -> Result<(), IndexError> {
        let mut changes: Vec<_> = self.changes.drain().collect();
        changes.sort_unstable_by_key(|(key, _)| *key);

        for (key, change) in changes {
            match change.value {
                Some(value) => self.db.put(wtxn, &key, &value)?,
                None => self.db.remove(wtxn, &key)?,
            }
        }

        Ok(())
    }

    /// Number of spent coins found in memory.
    #[must_use]
    pub fn hits(&self) -> u64 {
        self.hits
    }

    /// Number of spent coins that had to be read from disk.
    #[must_use]
    pub fn misses(&self) -> u64 {
        self.misses
    }
}
