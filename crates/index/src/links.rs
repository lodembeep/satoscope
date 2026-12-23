//! The `links` database: the addresses on each side of a transaction.

use std::ops::Bound;

use codec::primitives::{Height, TxIndex};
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
    /// Opens the existing databases of an environment, as one opened read
    /// only allows: nothing is created.
    ///
    /// # Errors
    ///
    /// Returns an error if a database is missing or an LMDB operation fails.
    pub fn open_read_only(env: &'env Env) -> Result<Self, IndexError> {
        let [db] = crate::existing(env, [DB_NAME])?;
        Ok(Self(db))
    }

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

    /// Removes the rows from `height` up.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn remove_from(&self, wtxn: &mut RwTxn<'env>, height: Height) -> Result<(), IndexError> {
        let start = LinksKey {
            height,
            tx_index: TxIndex(0),
        }
        .encode();
        self.0
            .delete_range(wtxn, &(Bound::Included(&start[..]), Bound::Unbounded))
            .map(|_| ())
            .map_err(IndexError::Lmdb)
    }

    /// Reads the rows of the transactions of one block, in block order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or a stored record cannot
    /// be decoded.
    pub fn block(
        &self,
        rtxn: &RoTxn<'env>,
        height: Height,
    ) -> Result<Vec<(LinksKey, LinksValue)>, IndexError> {
        let start = LinksKey {
            height,
            tx_index: TxIndex(0),
        }
        .encode();
        let range = (Bound::Included(&start[..]), Bound::Unbounded);

        let mut rows = Vec::new();
        for entry in self.0.range(rtxn, &range).map_err(IndexError::Lmdb)? {
            let (key_bytes, value_bytes) = entry.map_err(IndexError::Lmdb)?;
            let key = LinksKey::decode(key_bytes).map_err(IndexError::Codec)?;
            if key.height != height {
                break;
            }
            rows.push((
                key,
                LinksValue::decode(value_bytes).map_err(IndexError::Codec)?,
            ));
        }

        Ok(rows)
    }
}
