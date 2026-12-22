//! The `threads` database: the transactions an address appears in.

use codec::records::threads::ThreadsKey;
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
    pub fn put(&self, wtxn: &mut RwTxn<'env>, key: &ThreadsKey) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &key.encode(), &[])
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
    ) -> Result<impl Iterator<Item = Result<ThreadsKey, IndexError>> + 'txn, IndexError> {
        let iter = self.0.iter(rtxn).map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key_bytes, _) = entry.map_err(IndexError::Lmdb)?;

            ThreadsKey::decode(key_bytes).map_err(IndexError::Codec)
        }))
    }
}
