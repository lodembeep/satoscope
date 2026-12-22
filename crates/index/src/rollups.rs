//! The `day_rollups` database: per day and address, how many transactions
//! the address was an input and an output of. Its mark, how far it goes,
//! is in `metadata`, written in the same transaction as the rows.

use std::ops::Bound;

use codec::records::rollups::{DayRollupKey, DayRollupValue, RollupMark};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, PutFlags, RoTxn, RwTxn};

use crate::IndexError;

pub const DB_NAME: &str = "day_rollups";
const METADATA_DB: &str = "metadata";
const MARK_KEY: &[u8] = b"rollups_through";

/// Typed handle to the day rollups and their mark.
#[derive(Debug, Clone, Copy)]
pub struct RollupsDb<'env> {
    rows: Database<'env, Bytes, Bytes>,
    metadata: Database<'env, Bytes, Bytes>,
}

impl<'env> RollupsDb<'env> {
    /// Opens the database, creating it if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
    pub fn open(env: &'env Env) -> Result<Self, IndexError> {
        let wtxn = env.write_txn().map_err(IndexError::Lmdb)?;

        let (rows, metadata) = env
            .create_databases_and_commit(wtxn, |opener, wtxn| {
                let rows = opener.create_database::<Bytes, Bytes>(wtxn, Some(DB_NAME))?;
                let metadata = opener.create_database::<Bytes, Bytes>(wtxn, Some(METADATA_DB))?;

                Ok(CommitOrAbort::<_, ()>::Commit((rows, metadata)))
            })
            .map_err(IndexError::Lmdb)?
            .unwrap_commit();

        Ok(Self { rows, metadata })
    }

    /// Adds a row after every row already there.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails, or if the key is not above
    /// the last one.
    pub fn append(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &DayRollupKey,
        value: &DayRollupValue,
    ) -> Result<(), IndexError> {
        self.rows
            .put_with_flags(wtxn, PutFlags::APPEND, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// How far the rollups go, or `None` if no day is written yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the mark cannot be
    /// decoded.
    pub fn mark(&self, txn: &RoTxn<'env>) -> Result<Option<RollupMark>, IndexError> {
        self.metadata
            .get(txn, MARK_KEY)
            .map_err(IndexError::Lmdb)?
            .map(RollupMark::decode)
            .transpose()
            .map_err(IndexError::Codec)
    }

    /// Moves the mark.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn set_mark(&self, wtxn: &mut RwTxn<'env>, mark: &RollupMark) -> Result<(), IndexError> {
        self.metadata
            .put(wtxn, MARK_KEY, &mark.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Every row, in key order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails. Each item is an error if
    /// its row cannot be read or decoded.
    pub fn entries<'txn>(
        &self,
        rtxn: &'txn RoTxn<'env>,
    ) -> Result<
        impl Iterator<Item = Result<(DayRollupKey, DayRollupValue), IndexError>> + 'txn,
        IndexError,
    > {
        let iter = self
            .rows
            .range(rtxn, &(Bound::<&[u8]>::Unbounded, Bound::Unbounded))
            .map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key, value) = entry.map_err(IndexError::Lmdb)?;

            Ok((
                DayRollupKey::decode(key).map_err(IndexError::Codec)?,
                DayRollupValue::decode(value).map_err(IndexError::Codec)?,
            ))
        }))
    }
}
