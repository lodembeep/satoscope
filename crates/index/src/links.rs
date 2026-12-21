//! The `links` database: the addresses on each side of a transaction.

use codec::records::links::{LinksKey, LinksValue};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, PutFlags, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding links.
pub const DB_NAME: &str = "links";

/// Typed handle to the `links` database.
#[derive(Debug, Clone, Copy)]
pub struct LinksDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> LinksDb<'env> {
    /// Opens the `links` database, creating it if it does not exist.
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

    /// Appends a transaction's row. Its key must be above every stored one.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails or the key is not above
    /// the last one.
    pub fn append(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &LinksKey,
        value: &LinksValue,
    ) -> Result<(), IndexError> {
        self.0
            .put_with_flags(wtxn, PutFlags::APPEND, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads a transaction's row, or `None` if absent.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(
        &self,
        rtxn: &RoTxn<'env>,
        key: &LinksKey,
    ) -> Result<Option<LinksValue>, IndexError> {
        let Some(bytes) = self.0.get(rtxn, &key.encode()).map_err(IndexError::Lmdb)? else {
            return Ok(None);
        };

        LinksValue::decode(bytes)
            .map(Some)
            .map_err(IndexError::Codec)
    }

    /// Iterates every stored row, in chain order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or a stored record cannot
    /// be decoded.
    pub fn entries<'txn>(
        &self,
        rtxn: &'txn RoTxn<'env>,
    ) -> Result<impl Iterator<Item = Result<(LinksKey, LinksValue), IndexError>> + 'txn, IndexError>
    {
        let iter = self.0.iter(rtxn).map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key_bytes, value_bytes) = entry.map_err(IndexError::Lmdb)?;
            let key = LinksKey::decode(key_bytes).map_err(IndexError::Codec)?;
            let value = LinksValue::decode(value_bytes).map_err(IndexError::Codec)?;

            Ok((key, value))
        }))
    }
}
