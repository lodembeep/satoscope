//! The `addr_dict` database: script hash maps to `addr_id`.

use codec::records::addr_dict::{AddrDictKey, AddrDictValue};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding script hash to `addr_id`.
pub const DB_NAME: &str = "addr_dict";

/// Typed handle to the `addr_dict` database.
#[derive(Debug, Clone, Copy)]
pub struct AddrDictDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> AddrDictDb<'env> {
    /// Opens the `addr_dict` database, creating it if it does not exist.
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

    /// Number of addresses, which is also the next unallocated `addr_id`:
    /// ids start at 0 and have no gaps. Only a rollback removes some, the
    /// highest ones.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails.
    pub fn len(&self, rtxn: &RoTxn<'env>) -> Result<u64, IndexError> {
        self.0.len(rtxn).map_err(IndexError::Lmdb)
    }

    /// Records the `addr_id` assigned to a script hash.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &AddrDictKey,
        value: &AddrDictValue,
    ) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Removes a script hash and its `addr_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn remove(&self, wtxn: &mut RwTxn<'env>, key: &AddrDictKey) -> Result<(), IndexError> {
        self.0
            .delete(wtxn, &key.encode())
            .map(|_| ())
            .map_err(IndexError::Lmdb)
    }

    /// Reads the `addr_id` assigned to a script hash, or `None` if unknown.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(
        &self,
        rtxn: &RoTxn<'env>,
        key: &AddrDictKey,
    ) -> Result<Option<AddrDictValue>, IndexError> {
        let Some(bytes) = self.0.get(rtxn, &key.encode()).map_err(IndexError::Lmdb)? else {
            return Ok(None);
        };

        AddrDictValue::decode(bytes)
            .map(Some)
            .map_err(IndexError::Codec)
    }
}
