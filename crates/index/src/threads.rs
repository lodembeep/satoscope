//! The `threads` database: the transactions an address appears in, and its
//! balance after each.

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding threads.
pub const DB_NAME: &str = "threads";

/// Typed handle to the `threads` database.
#[derive(Debug, Clone, Copy)]
pub struct ThreadsDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> ThreadsDb<'env> {
    /// Opens the `threads` database, creating it if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if LMDB operations fail.
    pub fn open(env: &'env Env) -> Result<Self, IndexError> {
        let wtxn = env.write_txn().map_err(IndexError::Lmdb)?;

        let db = env
            .create_databases_and_commit(wtxn, |opener, wtxn| {
                let db = opener.create_database::<Bytes, Bytes>(wtxn, Some(DB_NAME))?;

                Ok(CommitOrAbort::<_, ()>::Commit(db))
            })
            .map_err(IndexError::Lmdb)?
            .unwrap_commit();

        Ok(Self(db))
    }

    /// Records that an address appears in a transaction.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &ThreadsKey,
        value: &ThreadsValue,
    ) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// The balance after the last row of `addr_id`, or `None` if the
    /// address has no row.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the row cannot be
    /// decoded.
    pub fn balance(&self, txn: &RoTxn<'env>, addr_id: AddrId) -> Result<Option<u64>, IndexError> {
        let last = ThreadsKey {
            addr_id,
            height: Height(u32::MAX),
            tx_index: TxIndex(u32::MAX),
        };
        let Some((key, value)) = self
            .0
            .get_lower_than_or_equal_to(txn, &last.encode())
            .map_err(IndexError::Lmdb)?
        else {
            return Ok(None);
        };

        if ThreadsKey::decode(key).map_err(IndexError::Codec)?.addr_id != addr_id {
            return Ok(None);
        }

        ThreadsValue::decode(value)
            .map(|value| Some(value.balance))
            .map_err(IndexError::Codec)
    }

    /// Reads the pages where `key` is or would go, and nothing else, so
    /// that a later write finds them in memory.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails.
    pub fn touch(&self, rtxn: &RoTxn<'env>, key: &ThreadsKey) -> Result<(), IndexError> {
        self.0
            .get_greater_than_or_equal_to(rtxn, &key.encode())
            .map(|_| ())
            .map_err(IndexError::Lmdb)
    }

    /// Removes a row.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn remove(&self, wtxn: &mut RwTxn<'env>, key: &ThreadsKey) -> Result<(), IndexError> {
        self.0
            .delete(wtxn, &key.encode())
            .map(|_| ())
            .map_err(IndexError::Lmdb)
    }

    /// Iterates every stored row, by address, then in chain order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or a stored key cannot be
    /// decoded.
    pub fn entries<'txn>(
        &self,
        rtxn: &'txn RoTxn<'env>,
    ) -> Result<
        impl Iterator<Item = Result<(ThreadsKey, ThreadsValue), IndexError>> + 'txn,
        IndexError,
    > {
        let iter = self.0.iter(rtxn).map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key_bytes, value_bytes) = entry.map_err(IndexError::Lmdb)?;

            Ok((
                ThreadsKey::decode(key_bytes).map_err(IndexError::Codec)?,
                ThreadsValue::decode(value_bytes).map_err(IndexError::Codec)?,
            ))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(addr_id: u32) -> ThreadsKey {
        ThreadsKey {
            addr_id: AddrId(addr_id),
            height: Height(addr_id),
            tx_index: TxIndex(0),
        }
    }

    #[test]
    fn touching_changes_no_row() {
        let dir = tempfile::tempdir().unwrap();
        let env = crate::open_env(dir.path()).unwrap();
        let threads = ThreadsDb::open(&env).unwrap();

        let mut wtxn = env.write_txn().unwrap();
        for id in [2, 4, 6] {
            threads
                .put(&mut wtxn, &key(id), &ThreadsValue { balance: 1 })
                .unwrap();
        }
        wtxn.commit().unwrap();

        let rows = |env: &Env| {
            let rtxn = env.read_txn().unwrap();
            threads
                .entries(&rtxn)
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let before = rows(&env);

        let rtxn = env.read_txn().unwrap();
        for id in 0..10 {
            threads.touch(&rtxn, &key(id)).unwrap();
        }
        drop(rtxn);

        assert_eq!(rows(&env), before);
    }

    #[test]
    fn the_balance_is_the_value_of_the_last_row_of_the_address() {
        let dir = tempfile::tempdir().unwrap();
        let env = crate::open_env(dir.path()).unwrap();
        let threads = ThreadsDb::open(&env).unwrap();
        let row = |addr_id, height, tx_index| ThreadsKey {
            addr_id: AddrId(addr_id),
            height: Height(height),
            tx_index: TxIndex(tx_index),
        };

        let mut wtxn = env.write_txn().unwrap();
        for (key, balance) in [
            (row(1, 5, 0), 10),
            (row(1, 5, 3), 7),
            (row(2, 1, 0), 4),
            (row(2, 9, 1), 0),
            (row(u32::MAX, 2, 2), 99),
        ] {
            threads
                .put(&mut wtxn, &key, &ThreadsValue { balance })
                .unwrap();
        }
        wtxn.commit().unwrap();

        let rtxn = env.read_txn().unwrap();
        let balance = |addr_id| threads.balance(&rtxn, AddrId(addr_id)).unwrap();
        assert_eq!(balance(0), None);
        assert_eq!(balance(1), Some(7));
        assert_eq!(balance(2), Some(0));
        assert_eq!(balance(3), None);
        assert_eq!(balance(u32::MAX), Some(99));
    }
}
