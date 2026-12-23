//! The `addr_clusters`, `cluster_members` and `cluster_day_rollups`
//! databases, in the main environment, and the `clusters_state` value in
//! `metadata`.
//!
//! A grouping of addresses that were spent together, as of one height
//! below the reach of any reorg. `addr_clusters` gives an address's group,
//! `cluster_members` the addresses of a group, `cluster_day_rollups` what
//! a group did each day (#29). Only groups of two or more have rows: any
//! other address is a group of its own, whose rollups are its own
//! `day_rollups` rows.
//!
//! Each grouping writes its rows under a generation byte. The state names
//! the current generation, and is written last, so the old grouping stays
//! readable while a new one is written and after a crash.
//! [`ClustersDb::cluster_of`] and [`ClustersDb::bucket`] are the ways to
//! read them. A reader that reads [`ClustersDb::state`] and rows itself
//! must do both in one read transaction, or it may mix two groupings.
//!
//! The rows of two groupings of the same chain are the same but for the
//! generation byte: a run that regrouped twice writes generation 1 where
//! a new index writes 0. A check that two builds agree (#30) compares the
//! rows without that byte. The byte is a stand-in for what the storage
//! engine (#59) would rather make a folder per generation.

use std::ops::Bound;

use codec::primitives::{AddrId, Height};
use codec::records::clusters::{
    AddrClusterKey, CLUSTERS_STATE_BEFORE_22, ClusterDayKey, ClusterId, ClusterMemberKey,
    ClustersState,
};
use codec::records::rollups::{Day, DayRollupKey, DayRollupValue, Level, sum_by_id};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;
use crate::rollups::{Bucket, METADATA_DB};

pub const DB_NAME: &str = "addr_clusters";
pub const MEMBERS_DB_NAME: &str = "cluster_members";
pub const ROLLUPS_DB_NAME: &str = "cluster_day_rollups";
const STATE_KEY: &[u8] = b"clusters_state";
/// The state before cluster rollups (#29). A grouping it names has no
/// rollups, so it is never read, and the next grouping deletes it.
const OLD_STATE_KEY: &[u8] = b"clusters";

/// Typed handle to the clusters.
#[derive(Debug, Clone, Copy)]
pub struct ClustersDb<'env> {
    addrs: Database<'env, Bytes, Bytes>,
    members: Database<'env, Bytes, Bytes>,
    rollups: Database<'env, Bytes, Bytes>,
    day_rollups: Database<'env, Bytes, Bytes>,
    metadata: Database<'env, Bytes, Bytes>,
}

/// The group of an address, in the current grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterOf {
    /// The group: its own id for an address grouped with no other.
    pub cluster: ClusterId,
    /// The grouping it was read from.
    pub state: ClustersState,
}

impl<'env> ClustersDb<'env> {
    /// Opens the existing databases of an environment, as one opened read
    /// only allows: nothing is created.
    ///
    /// # Errors
    ///
    /// Returns an error if a database is missing or an LMDB operation fails.
    pub fn open_read_only(env: &'env Env) -> Result<Self, IndexError> {
        let [addrs, members, rollups, day_rollups, metadata] = crate::existing(
            env,
            [
                DB_NAME,
                MEMBERS_DB_NAME,
                ROLLUPS_DB_NAME,
                crate::rollups::DB_NAME,
                METADATA_DB,
            ],
        )?;
        Ok(Self {
            addrs,
            members,
            rollups,
            day_rollups,
            metadata,
        })
    }

    /// Opens the databases, creating them if they do not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
    pub fn open(env: &'env Env) -> Result<Self, IndexError> {
        let wtxn = env.write_txn().map_err(IndexError::Lmdb)?;

        let [addrs, members, rollups, day_rollups, metadata] = env
            .create_databases_and_commit(wtxn, |opener, wtxn| {
                let mut dbs = [None; 5];
                for (db, name) in dbs.iter_mut().zip([
                    DB_NAME,
                    MEMBERS_DB_NAME,
                    ROLLUPS_DB_NAME,
                    crate::rollups::DB_NAME,
                    METADATA_DB,
                ]) {
                    *db = Some(opener.create_database::<Bytes, Bytes>(wtxn, Some(name))?);
                }

                Ok(CommitOrAbort::<_, ()>::Commit(dbs.map(Option::unwrap)))
            })
            .map_err(IndexError::Lmdb)?
            .unwrap_commit();

        Ok(Self {
            addrs,
            members,
            rollups,
            day_rollups,
            metadata,
        })
    }

    /// The current grouping, if one was ever finished.
    ///
    /// A state from before the `CoinJoin` limit was stored with it reads
    /// as none, so the next grouping starts over.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the state cannot be
    /// decoded.
    pub fn state(&self, txn: &RoTxn<'env>) -> Result<Option<ClustersState>, IndexError> {
        self.metadata
            .get(txn, STATE_KEY)
            .map_err(IndexError::Lmdb)?
            .filter(|bytes| bytes.len() != CLUSTERS_STATE_BEFORE_22)
            .map(ClustersState::decode)
            .transpose()
            .map_err(IndexError::Codec)
    }

    /// Makes `state` the current grouping, and forgets the state of a
    /// grouping from before cluster rollups.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn set_state(
        &self,
        wtxn: &mut RwTxn<'env>,
        state: &ClustersState,
    ) -> Result<(), IndexError> {
        self.metadata
            .delete(wtxn, OLD_STATE_KEY)
            .map_err(IndexError::Lmdb)?;
        self.metadata
            .put(wtxn, STATE_KEY, &state.encode())
            .map_err(IndexError::Lmdb)
    }

    /// The number of `day_rollups` rows of `day`: its active addresses.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails.
    pub fn active_on(&self, txn: &RoTxn<'env>, day: Day) -> Result<u64, IndexError> {
        let key = |day: Day| {
            DayRollupKey {
                day,
                addr_id: AddrId(0),
            }
            .encode()
        };
        let (from, to) = (key(day), key(Day(day.0 + 1)));
        let range = (Bound::Included(&from[..]), Bound::Excluded(&to[..]));
        let mut rows = 0;
        for row in self
            .day_rollups
            .range(txn, &range)
            .map_err(IndexError::Lmdb)?
        {
            row.map_err(IndexError::Lmdb)?;
            rows += 1;
        }
        Ok(rows)
    }

    /// Writes what a group did on a day.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put_day(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &ClusterDayKey,
        value: &DayRollupValue,
    ) -> Result<(), IndexError> {
        self.rollups
            .put(wtxn, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Adds up what each cluster did in the bucket of `level` that holds
    /// `day`, in the current grouping: groups from their own rows, lone
    /// addresses from their `day_rollups` rows, both cut at the grouping's
    /// last counted day. `None` if there is no grouping yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails, a row cannot be decoded,
    /// or a sum does not fit in a u32.
    pub fn bucket(
        &self,
        txn: &RoTxn<'env>,
        level: Level,
        day: Day,
    ) -> Result<Option<Bucket<ClusterId>>, IndexError> {
        let Some(state) = self.state(txn)? else {
            return Ok(None);
        };
        let (start, next) = (level.start(day), level.next(day));
        let mut bucket = Bucket {
            start,
            next,
            rows: Vec::new(),
            complete: false,
        };
        let Some(covered) = state.covered else {
            return Ok(Some(bucket));
        };
        bucket.complete = next.0 - 1 <= covered.0;
        if start > covered {
            return Ok(Some(bucket));
        }
        let end = Day(next.0.min(covered.0 + 1));

        let mut days = Vec::new();
        let key = |day: Day| ClusterDayKey {
            generation: state.generation,
            day,
            cluster: ClusterId(0),
        };
        let (from, to) = (key(start).encode(), key(end).encode());
        let range = (Bound::Included(&from[..]), Bound::Excluded(&to[..]));
        for row in self.rollups.range(txn, &range).map_err(IndexError::Lmdb)? {
            let (key, value) = row.map_err(IndexError::Lmdb)?;
            days.push((
                ClusterDayKey::decode(key)
                    .map_err(IndexError::Codec)?
                    .cluster,
                DayRollupValue::decode(value).map_err(IndexError::Codec)?,
            ));
        }

        let key = |day: Day| {
            DayRollupKey {
                day,
                addr_id: AddrId(0),
            }
            .encode()
        };
        let (from, to) = (key(start), key(end));
        let range = (Bound::Included(&from[..]), Bound::Excluded(&to[..]));
        for row in self
            .day_rollups
            .range(txn, &range)
            .map_err(IndexError::Lmdb)?
        {
            let (key, value) = row.map_err(IndexError::Lmdb)?;
            let addr_id = DayRollupKey::decode(key)
                .map_err(IndexError::Codec)?
                .addr_id;
            // An address with a row is in a group, counted above.
            let grouped = AddrClusterKey {
                generation: state.generation,
                addr_id,
            };
            if self
                .addrs
                .get(txn, &grouped.encode())
                .map_err(IndexError::Lmdb)?
                .is_none()
            {
                days.push((
                    ClusterId(addr_id.0),
                    DayRollupValue::decode(value).map_err(IndexError::Codec)?,
                ));
            }
        }

        bucket.rows = sum_by_id(days)
            .map_err(|cluster| IndexError::ClusterRollupOverflow { cluster: cluster.0 })?;
        Ok(Some(bucket))
    }

    /// The group of `addr_id` in the current grouping, `None` if there is
    /// none yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or a row cannot be decoded.
    pub fn cluster_of(
        &self,
        txn: &RoTxn<'env>,
        addr_id: AddrId,
    ) -> Result<Option<ClusterOf>, IndexError> {
        let Some(state) = self.state(txn)? else {
            return Ok(None);
        };
        let key = AddrClusterKey {
            generation: state.generation,
            addr_id,
        };
        let cluster = match self
            .addrs
            .get(txn, &key.encode())
            .map_err(IndexError::Lmdb)?
        {
            Some(bytes) => ClusterId::decode(bytes).map_err(IndexError::Codec)?,
            None => ClusterId(addr_id.0),
        };

        Ok(Some(ClusterOf { cluster, state }))
    }

    /// Writes the group of an address. Rows of the other generation may
    /// come after it, so this is not an append.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put_addr(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &AddrClusterKey,
        cluster: ClusterId,
    ) -> Result<(), IndexError> {
        self.addrs
            .put(wtxn, &key.encode(), &cluster.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Writes a member of a group.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put_member(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &ClusterMemberKey,
    ) -> Result<(), IndexError> {
        self.members
            .put(wtxn, &key.encode(), &[])
            .map_err(IndexError::Lmdb)
    }

    /// Deletes up to `max_rows` rows of each table of `generation`, and
    /// returns whether some may be left.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn delete_generation(
        &self,
        wtxn: &mut RwTxn<'env>,
        generation: u8,
        max_rows: usize,
    ) -> Result<bool, IndexError> {
        let mut more = false;

        for db in [self.addrs, self.members, self.rollups] {
            let mut keys = Vec::new();
            let from = [generation];
            let range = (Bound::Included(&from[..]), Bound::Unbounded);
            for row in db.range(wtxn, &range).map_err(IndexError::Lmdb)? {
                let (key, _) = row.map_err(IndexError::Lmdb)?;
                if key[0] != generation {
                    break;
                }
                if keys.len() == max_rows {
                    more = true;
                    break;
                }
                keys.push(key.to_vec());
            }
            for key in keys {
                db.delete(wtxn, &key).map_err(IndexError::Lmdb)?;
            }
        }

        Ok(more)
    }

    /// Whether `generation` has no row left.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails.
    pub fn generation_is_empty(
        &self,
        txn: &RoTxn<'env>,
        generation: u8,
    ) -> Result<bool, IndexError> {
        for db in [self.addrs, self.members, self.rollups] {
            let from = [generation];
            let range = (Bound::Included(&from[..]), Bound::Unbounded);
            if let Some(row) = db.range(txn, &range).map_err(IndexError::Lmdb)?.next() {
                let (key, _) = row.map_err(IndexError::Lmdb)?;
                if key[0] == generation {
                    return Ok(false);
                }
            }
        }

        Ok(true)
    }

    /// Every member row of the current grouping, in key order: each group
    /// by its id, then its addresses.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or a row cannot be decoded.
    pub fn members(&self, txn: &RoTxn<'env>) -> Result<Vec<(ClusterId, AddrId)>, IndexError> {
        let Some(state) = self.state(txn)? else {
            return Ok(Vec::new());
        };
        let from = [state.generation];
        let range = (Bound::Included(&from[..]), Bound::Unbounded);
        let mut members = Vec::new();
        for row in self.members.range(txn, &range).map_err(IndexError::Lmdb)? {
            let (key, _) = row.map_err(IndexError::Lmdb)?;
            let key = ClusterMemberKey::decode(key).map_err(IndexError::Codec)?;
            if key.generation != state.generation {
                break;
            }
            members.push((key.cluster, key.addr_id));
        }

        Ok(members)
    }
}

/// The height a grouping may cover when the index's tip is `tip`: far
/// enough below it that no reorg reaches it.
#[must_use]
pub fn through_for(tip: Height) -> Option<Height> {
    tip.0.checked_sub(crate::undo::UNDO_BLOCKS + 1).map(Height)
}
