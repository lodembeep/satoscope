//! The `addr_out` database: an output's identity maps to its metadata.

use codec::records::addr_out::{AddrOutKey, AddrOutValue};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding output metadata.
pub const DB_NAME: &str = "addr_out";

/// Typed handle to the `addr_out` database.
#[derive(Debug, Clone, Copy)]
pub struct AddrOutDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> AddrOutDb<'env> {
    /// Opens the `addr_out` database, creating it if it does not exist.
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

    /// Writes an output's metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &AddrOutKey,
        value: &AddrOutValue,
    ) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads an output's metadata, or `None` if unknown.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(
        &self,
        rtxn: &RoTxn<'env>,
        key: &AddrOutKey,
    ) -> Result<Option<AddrOutValue>, IndexError> {
        let Some(bytes) = self.0.get(rtxn, &key.encode()).map_err(IndexError::Lmdb)? else {
            return Ok(None);
        };

        AddrOutValue::decode(bytes)
            .map(Some)
            .map_err(IndexError::Codec)
    }
}
