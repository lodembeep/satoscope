//! The `day_rollups` database: per day and address, how many transactions
//! the address was an input and an output of. Its mark, how far it goes,
//! is in `metadata`, written in the same transaction as the rows.
//!
//! Weeks, months and years are not stored: [`RollupsDb::bucket`] adds up
//! their days when asked. That fits small indexes, such as the first
//! 100,000 blocks. Near the tip a month would take seconds and a year
//! minutes, so a map of the whole chain would need them stored.

use std::ops::Bound;

use codec::primitives::{AddrId, Height};
use codec::records::blocks::BlockKey;
use codec::records::rollups::{
    Day, DayRollupKey, DayRollupValue, Level, RollupMark, bucket_is_complete, sum_by_id,
};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, PutFlags, RoTxn, RwTxn};

use crate::IndexError;
use crate::blocks::BlocksDb;

pub const DB_NAME: &str = "day_rollups";
pub(crate) const METADATA_DB: &str = "metadata";
pub(crate) const MARK_KEY: &[u8] = b"rollups_through";

/// Typed handle to the day rollups and their mark.
#[derive(Debug, Clone, Copy)]
pub struct RollupsDb<'env> {
    rows: Database<'env, Bytes, Bytes>,
    metadata: Database<'env, Bytes, Bytes>,
    blocks: BlocksDb<'env>,
}

/// The rollups of one bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket<Id> {
    /// Its first day.
    pub start: Day,

    /// The first day of the next bucket.
    pub next: Day,

    /// Each id with rows in the bucket and the sum of its days, by id.
    pub rows: Vec<(Id, DayRollupValue)>,

    /// Whether every day of the bucket is in the rollups. The last bucket
    /// before the mark's delay is partial.
    pub complete: bool,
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

        Ok(Self {
            rows,
            metadata,
            blocks: BlocksDb::open(env)?,
        })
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

    /// Adds up the days of the bucket of `level` that holds `day`.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails, a row cannot be decoded, or
    /// a sum does not fit in a u32.
    pub fn bucket(
        &self,
        rtxn: &RoTxn<'env>,
        level: Level,
        day: Day,
    ) -> Result<Bucket<AddrId>, IndexError> {
        let (start, next) = (level.start(day), level.next(day));
        let from = DayRollupKey {
            day: start,
            addr_id: AddrId(0),
        }
        .encode();
        let to = DayRollupKey {
            day: next,
            addr_id: AddrId(0),
        }
        .encode();

        let mut days = Vec::new();
        for row in self
            .rows
            .range(
                rtxn,
                &(Bound::Included(&from[..]), Bound::Excluded(&to[..])),
            )
            .map_err(IndexError::Lmdb)?
        {
            let (key, value) = row.map_err(IndexError::Lmdb)?;
            let key = DayRollupKey::decode(key).map_err(IndexError::Codec)?;
            days.push((
                key.addr_id,
                DayRollupValue::decode(value).map_err(IndexError::Codec)?,
            ));
        }
        let rows =
            sum_by_id(days).map_err(|addr_id| IndexError::RollupOverflow { addr_id: addr_id.0 })?;

        let mark = self.mark(rtxn)?;
        let horizon = match mark {
            Some(mark) => self
                .blocks
                .get(
                    rtxn,
                    &BlockKey {
                        height: Height(mark.height.0 + 1),
                    },
                )?
                .map(|block| Day::of_block(Some(mark.day), block.header_time)),
            None => None,
        };

        Ok(Bucket {
            start,
            next,
            rows,
            complete: bucket_is_complete(level, day, mark, horizon),
        })
    }
}
