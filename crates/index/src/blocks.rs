//! The `blocks` database: block height maps to hash, time and first
//! `addr_id`.

use std::ops::Bound;

use codec::primitives::Height;
use codec::records::blocks::{BlockKey, BlockValue};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, PutFlags, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding blocks.
pub const DB_NAME: &str = "blocks";

/// Typed handle to the `blocks` database.
#[derive(Debug, Clone, Copy)]
pub struct BlocksDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> BlocksDb<'env> {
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

    /// Opens the `blocks` database, creating it if it does not exist.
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

    /// Appends a block. Its height must be above every stored one.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails or the height is not above
    /// the last one.
    pub fn append(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &BlockKey,
        value: &BlockValue,
    ) -> Result<(), IndexError> {
        self.0
            .put_with_flags(wtxn, PutFlags::APPEND, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads a block's row by height, or `None` if absent.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(
        &self,
        rtxn: &RoTxn<'env>,
        key: &BlockKey,
    ) -> Result<Option<BlockValue>, IndexError> {
        let Some(bytes) = self.0.get(rtxn, &key.encode()).map_err(IndexError::Lmdb)? else {
            return Ok(None);
        };

        BlockValue::decode(bytes)
            .map(Some)
            .map_err(IndexError::Codec)
    }

    /// Reads the last block, or `None` if nothing is indexed yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn last(&self, rtxn: &RoTxn<'env>) -> Result<Option<(BlockKey, BlockValue)>, IndexError> {
        let Some((key, value)) = self.0.last(rtxn).map_err(IndexError::Lmdb)? else {
            return Ok(None);
        };

        Ok(Some((
            BlockKey::decode(key).map_err(IndexError::Codec)?,
            BlockValue::decode(value).map_err(IndexError::Codec)?,
        )))
    }

    /// Iterates every stored block, in height order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or a stored record cannot
    /// be decoded.
    pub fn entries<'txn>(
        &self,
        rtxn: &'txn RoTxn<'env>,
    ) -> Result<impl Iterator<Item = Result<(BlockKey, BlockValue), IndexError>> + 'txn, IndexError>
    {
        let iter = self.0.iter(rtxn).map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key_bytes, value_bytes) = entry.map_err(IndexError::Lmdb)?;
            let key = BlockKey::decode(key_bytes).map_err(IndexError::Codec)?;
            let value = BlockValue::decode(value_bytes).map_err(IndexError::Codec)?;

            Ok((key, value))
        }))
    }

    /// Every row from `height` up, in height order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails. Each item is an error if
    /// its row cannot be read or decoded.
    pub fn from<'txn>(
        &self,
        rtxn: &'txn RoTxn<'env>,
        height: Height,
    ) -> Result<impl Iterator<Item = Result<(BlockKey, BlockValue), IndexError>> + 'txn, IndexError>
    {
        let start = BlockKey { height }.encode();
        let iter = self
            .0
            .range(rtxn, &(Bound::Included(&start[..]), Bound::Unbounded))
            .map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key, value) = entry.map_err(IndexError::Lmdb)?;

            Ok((
                BlockKey::decode(key).map_err(IndexError::Codec)?,
                BlockValue::decode(value).map_err(IndexError::Codec)?,
            ))
        }))
    }

    /// Removes the rows from `height` up.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn remove_from(&self, wtxn: &mut RwTxn<'env>, height: Height) -> Result<(), IndexError> {
        let start = BlockKey { height }.encode();
        self.0
            .delete_range(wtxn, &(Bound::Included(&start[..]), Bound::Unbounded))
            .map(|_| ())
            .map_err(IndexError::Lmdb)
    }
}
