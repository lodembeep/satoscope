//! The `addr_rev` database: `addr_id` maps back to the original script.

use codec::primitives::AddrId;
use codec::records::addr_rev::{AddrRevKey, AddrRevValue};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding `addr_id` to original script.
pub const DB_NAME: &str = "addr_rev";

/// Typed handle to the `addr_rev` database.
#[derive(Debug, Clone, Copy)]
pub struct AddrRevDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> AddrRevDb<'env> {
    /// Opens the `addr_rev` database, creating it if it does not exist.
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

    /// Records the original script for an `addr_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &AddrRevKey,
        value: &AddrRevValue,
    ) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads the original script for an `addr_id`, or `None` if unknown.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(
        &self,
        rtxn: &RoTxn<'env>,
        key: &AddrRevKey,
    ) -> Result<Option<AddrRevValue>, IndexError> {
        let Some(bytes) = self.0.get(rtxn, &key.encode()).map_err(IndexError::Lmdb)? else {
            return Ok(None);
        };

        AddrRevValue::decode(bytes)
            .map(Some)
            .map_err(IndexError::Codec)
    }

    /// Reads the highest assigned `addr_id`, or `None` if nothing has been
    /// interned yet.
    ///
    /// `addr_id` is assigned sequentially and used as the key here, so the
    /// last key in byte order is also the highest `addr_id` assigned.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored key cannot be
    /// decoded.
    pub fn max_addr_id(&self, rtxn: &RoTxn<'env>) -> Result<Option<AddrId>, IndexError> {
        let Some((key_bytes, _)) = self.0.last(rtxn).map_err(IndexError::Lmdb)? else {
            return Ok(None);
        };

        AddrRevKey::decode(key_bytes)
            .map(|key| Some(key.addr_id))
            .map_err(IndexError::Codec)
    }
}
