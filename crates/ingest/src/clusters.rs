//! Groups addresses that were spent together (#27): every input address
//! of a transaction likely belongs to one owner.
//!
//! A batch job, not part of the sync: [`regroup`] reads `links` up to a
//! height no reorg reaches, joins the input addresses of each transaction
//! in a union-find, and writes the groups under a new generation. Its
//! memory is checked against the limit entered before anything on disk
//! changes.
//!
//! The transaction at `tx_index` 0 is a coinbase and joins nothing: the
//! input a repeated coinbase lists is the coin it made unspendable. A
//! likely `CoinJoin` ([`crate::coinjoin`]) joins nothing either, since its
//! inputs belong to strangers. The state records the filter's version, so
//! a grouping made with another filter is made again.

use codec::primitives::{AddrId, Height};
use codec::records::blocks::BlockKey;
use codec::records::clusters::{AddrClusterKey, ClusterId, ClusterMemberKey, ClustersState};
use heed::Env;
use index::IndexError;
use index::blocks::BlocksDb;
use index::clusters::{ClustersDb, through_for};
use index::links::LinksDb;

use crate::coinjoin::is_likely_coinjoin;

/// The version of the filter that keeps a transaction from grouping its
/// inputs. 0 was none, 1 is [`is_likely_coinjoin`] with five equal
/// outputs. Raise it with any change to the rule or its constant.
pub const FILTER_VERSION: u32 = 1;

/// Memory a grouping takes per address, at most: the union-find's parent
/// (4 bytes), the member pairs to sort (8 bytes, for an address in a
/// group of two or more) and a bit for each group's root, rounded up.
/// LMDB's own changed pages, tens of MB per commit, are not counted.
pub const BYTES_PER_ADDRESS: u64 = 13;

/// Blocks read per read transaction, so no read holds pages for long.
const BLOCKS_PER_READ: u32 = 1_000;

/// Rows written or deleted per commit.
const ROWS_PER_COMMIT: usize = 1_000_000;

/// Error produced while grouping.
#[derive(Debug, thiserror::Error)]
pub enum ClusterError {
    /// A database operation failed.
    #[error("database error: {0}")]
    Db(#[from] IndexError),

    /// The grouping needs more memory than the limit entered. Nothing was
    /// changed.
    #[error(
        "grouping {addresses} addresses needs {needed} bytes of memory, \
         {} more than the {limit} entered: the clusters are left as they were",
        needed - limit
    )]
    TooLittleMemory {
        /// Addresses up to the height grouped.
        addresses: u32,
        /// Bytes needed.
        needed: u64,
        /// Bytes entered.
        limit: u64,
    },

    /// The block after the height grouped is not indexed.
    #[error("block {height} is not in the index")]
    MissingBlock {
        /// Its height.
        height: u32,
    },
}

/// What [`regroup`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Regrouped {
    /// The chain is too short for any block to be out of reach of a reorg.
    TooShort,
    /// The current grouping already covers that height, with this filter.
    Unchanged(ClustersState),
    /// A new grouping is current. It left out this many likely
    /// `CoinJoin`s.
    New(ClustersState, u64),
}

/// A union-find over ids `0..len`, whose roots are always the smallest id
/// of their group, so the result never depends on the order of the joins.
#[derive(Debug, Clone)]
pub struct UnionFind {
    parent: Vec<u32>,
}

impl UnionFind {
    /// Every id in a group of its own.
    #[must_use]
    pub fn new(len: u32) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    /// The root of `id`'s group. Shortens the path on the way.
    ///
    /// # Panics
    ///
    /// Panics if `id` is out of range.
    pub fn find(&mut self, id: u32) -> u32 {
        let mut root = id;
        while self.parent[root as usize] != root {
            root = self.parent[root as usize];
        }
        let mut id = id;
        while self.parent[id as usize] != root {
            let next = self.parent[id as usize];
            self.parent[id as usize] = root;
            id = next;
        }
        root
    }

    /// Joins the groups of `a` and `b`, under the smaller root.
    ///
    /// # Panics
    ///
    /// Panics if either id is out of range.
    pub fn union(&mut self, a: u32, b: u32) {
        let (a, b) = (self.find(a), self.find(b));
        let (low, high) = (a.min(b), a.max(b));
        self.parent[high as usize] = low;
    }
}

/// Groups the input addresses of every transaction up to the highest block
/// no reorg reaches, if the current grouping does not already, within
/// `limit` bytes of memory. The old grouping stays readable until the new
/// one is complete.
///
/// # Errors
///
/// Returns an error if a database operation fails or the memory needed is
/// over `limit`, in which case nothing was changed.
pub fn regroup(env: &Env, limit: u64) -> Result<Regrouped, ClusterError> {
    let clusters = ClustersDb::open(env)?;
    let blocks = BlocksDb::open(env)?;
    let links = LinksDb::open(env)?;

    let (through, old, addresses) = {
        let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
        let Some(through) = blocks
            .last(&rtxn)?
            .and_then(|(tip, _)| through_for(tip.height))
        else {
            return Ok(Regrouped::TooShort);
        };
        let old = clusters.state(&rtxn)?;
        if let Some(old) = old
            && old.through == through
            && old.filter == FILTER_VERSION
        {
            drop(rtxn);
            // What a grouping that stopped part way, or the one before
            // the last, left.
            delete(env, &clusters, old.generation ^ 1)?;
            return Ok(Regrouped::Unchanged(old));
        }
        let next = Height(through.0 + 1);
        let addresses = blocks
            .get(&rtxn, &BlockKey { height: next })?
            .ok_or(ClusterError::MissingBlock { height: next.0 })?
            .first_addr_id
            .0;
        (through, old, addresses)
    };

    let needed = u64::from(addresses) * BYTES_PER_ADDRESS;
    if needed > limit {
        return Err(ClusterError::TooLittleMemory {
            addresses,
            needed,
            limit,
        });
    }

    let mut groups = UnionFind::new(addresses);
    let mut skipped = 0;
    let mut from = 0;
    while from <= through.0 {
        let to = from.saturating_add(BLOCKS_PER_READ - 1).min(through.0);
        let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
        for height in from..=to {
            for (key, value) in links.block(&rtxn, Height(height))? {
                if key.tx_index.0 == 0 {
                    continue;
                }
                let amounts: Vec<u64> = value.outputs.iter().map(|entry| entry.amount).collect();
                // One entry per address: the inputs are distinct.
                if is_likely_coinjoin(value.inputs.len(), &amounts) {
                    skipped += 1;
                    continue;
                }
                let mut inputs = value.inputs.iter().map(|entry| entry.addr_id.0);
                if let Some(first) = inputs.next() {
                    for other in inputs {
                        groups.union(first, other);
                    }
                }
            }
        }
        from = to + 1;
    }

    let generation = old.map_or(0, |old| old.generation ^ 1);
    let state = ClustersState {
        generation,
        through,
        filter: FILTER_VERSION,
    };
    // Rows of a grouping that stopped part way.
    delete(env, &clusters, generation)?;
    write(env, &clusters, &mut groups, generation, addresses)?;
    let mut wtxn = env.write_txn().map_err(IndexError::Lmdb)?;
    clusters.set_state(&mut wtxn, &state)?;
    wtxn.commit().map_err(IndexError::Lmdb)?;
    if let Some(old) = old {
        delete(env, &clusters, old.generation)?;
    }

    Ok(Regrouped::New(state, skipped))
}

/// Deletes the rows of `generation`, a bounded number per commit.
fn delete(env: &Env, clusters: &ClustersDb<'_>, generation: u8) -> Result<(), ClusterError> {
    loop {
        let mut wtxn = env.write_txn().map_err(IndexError::Lmdb)?;
        let more = clusters.delete_generation(&mut wtxn, generation, ROWS_PER_COMMIT)?;
        wtxn.commit().map_err(IndexError::Lmdb)?;
        if !more {
            return Ok(());
        }
    }
}

/// Writes the rows of every address in a group of two or more, a bounded
/// number per commit.
fn write(
    env: &Env,
    clusters: &ClustersDb<'_>,
    groups: &mut UnionFind,
    generation: u8,
    addresses: u32,
) -> Result<(), ClusterError> {
    // Every parent points at its root, and each root with another member
    // gets a bit.
    let mut has_members = vec![0_u64; (addresses as usize).div_ceil(64)];
    for id in 0..addresses {
        let root = groups.find(id);
        if root != id {
            has_members[root as usize / 64] |= 1 << (root % 64);
        }
    }
    let grouped = |groups: &mut UnionFind, id: u32| {
        let root = groups.find(id);
        (root != id || has_members[id as usize / 64] & (1 << (id % 64)) != 0).then_some(root)
    };

    let mut count = 0;
    for id in 0..addresses {
        count += usize::from(grouped(groups, id).is_some());
    }

    let mut wtxn = env.write_txn().map_err(IndexError::Lmdb)?;
    let mut rows = 0;
    // Exactly sized, so it takes the 8 bytes per address counted.
    let mut members = Vec::with_capacity(count);
    for id in 0..addresses {
        let Some(root) = grouped(groups, id) else {
            continue;
        };
        let key = AddrClusterKey {
            generation,
            addr_id: AddrId(id),
        };
        clusters.put_addr(&mut wtxn, &key, ClusterId(root))?;
        members.push((root, id));
        rows += 1;
        if rows % ROWS_PER_COMMIT == 0 {
            wtxn.commit().map_err(IndexError::Lmdb)?;
            wtxn = env.write_txn().map_err(IndexError::Lmdb)?;
        }
    }

    // A root is its group's smallest id, so it comes first in its group.
    members.sort_unstable();
    for (root, id) in members {
        let key = ClusterMemberKey {
            generation,
            cluster: ClusterId(root),
            addr_id: AddrId(id),
        };
        clusters.put_member(&mut wtxn, &key)?;
        rows += 1;
        if rows % ROWS_PER_COMMIT == 0 {
            wtxn.commit().map_err(IndexError::Lmdb)?;
            wtxn = env.write_txn().map_err(IndexError::Lmdb)?;
        }
    }
    wtxn.commit().map_err(IndexError::Lmdb)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_is_rooted_at_its_smallest_id_in_any_order() {
        let mut groups = UnionFind::new(10);
        groups.union(7, 7);
        assert_eq!(groups.find(7), 7, "joined with itself");
        groups.union(9, 4);
        groups.union(4, 6);
        groups.union(6, 2);
        assert_eq!([2, 4, 6, 9].map(|id| groups.find(id)), [2; 4]);
        assert_eq!(groups.find(3), 3);

        // The same joins in reverse give the same roots.
        let mut reverse = UnionFind::new(10);
        for (a, b) in [(6, 2), (4, 6), (9, 4)] {
            reverse.union(b, a);
        }
        assert_eq!(
            (0..10).map(|id| reverse.find(id)).collect::<Vec<_>>(),
            (0..10).map(|id| groups.find(id)).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_long_chain_is_found_without_recursion() {
        let len = 1_000_000;
        let mut groups = UnionFind::new(len);
        for id in 1..len {
            // Each new id under the last root keeps the chain one long.
            groups.parent[id as usize] = id - 1;
        }
        assert_eq!(groups.find(len - 1), 0);
        assert_eq!(
            groups.parent[(len - 1) as usize],
            0,
            "the path is shortened"
        );
    }
}
