//! The `day_edges` and `big_edge_txs` databases, in the main environment.
//!
//! `day_edges` counts, per day, the transactions in which an input address
//! links to an output address, keyed (day, from, to). A transaction with
//! more links than its bound has none there: it gets a `big_edge_txs` row,
//! (day, height, `tx_index`), and its links are worked out from `links`
//! when read. So the edges of a day are both tables together, and
//! [`EdgesDb::bucket`] is the one way to read them.
//!
//! The rollup sweep writes them under the `day_rollups` mark, one slice of
//! input addresses at a time. Rows of days after the mark are left by a
//! sweep that stopped part way: they are never read, and the next sweep
//! deletes them first.

use std::collections::BTreeMap;
use std::ops::Bound;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::edges::{BigEdgeTxKey, EdgeKey, decode_count, pairs};
use codec::records::links::LinksKey;
use codec::records::rollups::{Day, Level};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, PutFlags, RoTxn, RwTxn};

use crate::IndexError;
use crate::links::LinksDb;
use crate::rollups::RollupsDb;

pub const DB_NAME: &str = "day_edges";
pub const BIG_DB_NAME: &str = "big_edge_txs";

/// Typed handle to the day edges and the big transactions.
#[derive(Debug, Clone, Copy)]
pub struct EdgesDb<'env> {
    rows: Database<'env, Bytes, Bytes>,
    big: Database<'env, Bytes, Bytes>,
    links: LinksDb<'env>,
    rollups: RollupsDb<'env>,
}

/// The edges of one bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeBucket {
    /// Its first day.
    pub start: Day,

    /// The first day of the next bucket.
    pub next: Day,

    /// Each link with the number of transactions that made it, big ones
    /// included, sorted by (from, to).
    pub rows: Vec<((AddrId, AddrId), u32)>,

    /// Whether every day of the bucket is written.
    pub complete: bool,
}

fn first_of(day: Day) -> [u8; 12] {
    EdgeKey {
        day,
        from: AddrId(0),
        to: AddrId(0),
    }
    .encode()
}

fn first_big_of(day: Day) -> [u8; 12] {
    BigEdgeTxKey {
        day,
        tx: LinksKey {
            height: Height(0),
            tx_index: TxIndex(0),
        },
    }
    .encode()
}

impl<'env> EdgesDb<'env> {
    /// Opens the existing databases of an environment, as one opened read
    /// only allows: nothing is created.
    ///
    /// # Errors
    ///
    /// Returns an error if a database is missing or an LMDB operation fails.
    pub fn open_read_only(env: &'env Env) -> Result<Self, IndexError> {
        let [rows, big] = crate::existing(env, [DB_NAME, BIG_DB_NAME])?;
        Ok(Self {
            rows,
            big,
            links: LinksDb::open_read_only(env)?,
            rollups: RollupsDb::open_read_only(env)?,
        })
    }

    /// Opens the databases, creating them if they do not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
    pub fn open(env: &'env Env) -> Result<Self, IndexError> {
        let wtxn = env.write_txn().map_err(IndexError::Lmdb)?;

        let (rows, big) = env
            .create_databases_and_commit(wtxn, |opener, wtxn| {
                let rows = opener.create_database::<Bytes, Bytes>(wtxn, Some(DB_NAME))?;
                let big = opener.create_database::<Bytes, Bytes>(wtxn, Some(BIG_DB_NAME))?;

                Ok(CommitOrAbort::<_, ()>::Commit((rows, big)))
            })
            .map_err(IndexError::Lmdb)?
            .unwrap_commit();

        Ok(Self {
            rows,
            big,
            links: LinksDb::open(env)?,
            rollups: RollupsDb::open(env)?,
        })
    }

    /// Appends the count of a link. Rows must come in key order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails, out of order included.
    pub fn append(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &EdgeKey,
        count: u32,
    ) -> Result<(), IndexError> {
        self.rows
            .put_with_flags(wtxn, PutFlags::APPEND, &key.encode(), &count.to_be_bytes())
            .map_err(IndexError::Lmdb)
    }

    /// Appends a big transaction. Rows must come in key order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails, out of order included.
    pub fn append_big(&self, wtxn: &mut RwTxn<'env>, key: &BigEdgeTxKey) -> Result<(), IndexError> {
        self.big
            .put_with_flags(wtxn, PutFlags::APPEND, &key.encode(), &[])
            .map_err(IndexError::Lmdb)
    }

    /// Deletes the rows of both tables from `day` on.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn delete_from(&self, wtxn: &mut RwTxn<'env>, day: Day) -> Result<(), IndexError> {
        let (rows, big) = (first_of(day), first_big_of(day));
        self.rows
            .delete_range(wtxn, &(Bound::Included(&rows[..]), Bound::Unbounded))
            .map_err(IndexError::Lmdb)?;
        self.big
            .delete_range(wtxn, &(Bound::Included(&big[..]), Bound::Unbounded))
            .map_err(IndexError::Lmdb)?;

        Ok(())
    }

    /// The edges of the bucket of `level` that holds `day`: its
    /// `day_edges` rows and the links of its big transactions, added up,
    /// up to the rollups' mark.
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
    ) -> Result<EdgeBucket, IndexError> {
        let (start, next) = (level.start(day), level.next(day));
        let complete = self.rollups.is_complete(rtxn, level, day)?;
        // Rows after the mark's day are left by a stopped sweep.
        let end = match self.rollups.mark(rtxn)? {
            Some(mark) => next.min(Day(mark.day.0 + 1)),
            None => start,
        };
        let mut counts: BTreeMap<(AddrId, AddrId), u32> = BTreeMap::new();
        let mut add = |pair: (AddrId, AddrId), count: u32| {
            let sum = counts.entry(pair).or_default();
            *sum = sum.checked_add(count).ok_or(IndexError::EdgeOverflow {
                from: pair.0.0,
                to: pair.1.0,
            })?;
            Ok::<_, IndexError>(())
        };

        if start < end {
            let (from, to) = (first_of(start), first_of(end));
            for row in self
                .rows
                .range(
                    rtxn,
                    &(Bound::Included(&from[..]), Bound::Excluded(&to[..])),
                )
                .map_err(IndexError::Lmdb)?
            {
                let (key, value) = row.map_err(IndexError::Lmdb)?;
                let key = EdgeKey::decode(key).map_err(IndexError::Codec)?;
                add(
                    (key.from, key.to),
                    decode_count(value).map_err(IndexError::Codec)?,
                )?;
            }

            let (from, to) = (first_big_of(start), first_big_of(end));
            for row in self
                .big
                .range(
                    rtxn,
                    &(Bound::Included(&from[..]), Bound::Excluded(&to[..])),
                )
                .map_err(IndexError::Lmdb)?
            {
                let (key, _) = row.map_err(IndexError::Lmdb)?;
                let tx = BigEdgeTxKey::decode(key).map_err(IndexError::Codec)?.tx;
                let value = self.links.get(rtxn, &tx)?.ok_or(IndexError::MissingLinks {
                    height: tx.height.0,
                    tx_index: tx.tx_index.0,
                })?;
                for pair in pairs(&tx, &value) {
                    add(pair, 1)?;
                }
            }
        }

        Ok(EdgeBucket {
            start,
            next,
            rows: counts.into_iter().collect(),
            complete,
        })
    }
}
