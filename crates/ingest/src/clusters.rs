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

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use codec::primitives::{AddrId, Height};
use codec::records::blocks::BlockKey;
use codec::records::clusters::{
    AddrClusterKey, ClusterDayKey, ClusterId, ClusterMemberKey, ClustersState,
};
use codec::records::rollups::{Day, DayRollupValue, count_tx};
use heed::Env;
use index::IndexError;
use index::blocks::BlocksDb;
use index::clusters::{ClustersDb, through_for};
use index::links::LinksDb;
use index::rollups::RollupsDb;

use crate::coinjoin::{DEFAULT_COINJOIN_MIN, LEAST_COINJOIN_MIN, is_likely_coinjoin};

/// The version of the filter that keeps a transaction from grouping its
/// inputs. 0 was none, 1 is [`is_likely_coinjoin`], whose limit is stored
/// on its own. Raise it with any change to the rule.
pub const FILTER_VERSION: u32 = 1;

/// Memory a grouping takes per address, at most: the union-find's parent
/// (4 bytes), the member pairs to sort (8 bytes, for an address in a
/// group of two or more) and a bit for each group's root, rounded up.
/// LMDB's own changed pages, tens of MB per commit, are not counted.
pub const BYTES_PER_ADDRESS: u64 = 13;

/// Bytes an entry of one day's counts takes: about 23 in the `BTreeMap`,
/// measured with 1,000,000 entries filled in random order, and 12 more
/// once it moves to the rows waiting to be written, so 33.5 at the peak.
pub const DAY_ENTRY_BYTES: u64 = 40;

/// Bytes the rows of earlier days waiting to be written can keep, at most:
/// [`ROWS_PER_COMMIT`] rows of about 21 bytes.
const PENDING_BYTES: u64 = 24_000_000;

/// The stand-in for every lone address while a day is counted.
const LONE: ClusterId = ClusterId(u32::MAX);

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

    /// The `CoinJoin` limit is under the smallest allowed. Nothing was
    /// changed.
    #[error(
        "a CoinJoin limit of {0} would leave every transaction out: it must be \
         {LEAST_COINJOIN_MIN} or more"
    )]
    CoinJoinMinTooSmall(u32),

    /// A group's count of a day does not fit in a u32.
    #[error("cluster {cluster} has more transactions on day {day} than a u32 holds")]
    RollupOverflow {
        /// The day.
        day: u32,
        /// The group.
        cluster: u32,
    },

    /// A block up to the one after the height grouped is not indexed.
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
    /// The current grouping already covers that height, with this filter
    /// and `CoinJoin` limit.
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

/// What a grouping starts from, all read before anything is written.
struct Plan {
    /// The last block grouped.
    through: Height,
    /// The current grouping, if any.
    old: Option<ClustersState>,
    /// Addresses up to `through`.
    addresses: u32,
    /// The day of each block up to the one after `through`.
    days: Vec<Day>,
    /// The last day the rollups count.
    covered: Option<Day>,
    /// The most addresses active on one counted day.
    busiest: u64,
}

impl Plan {
    /// Bytes of memory the grouping takes at most: the union-find and the
    /// member pairs while the clusters are written, then the union-find,
    /// the days and one day's counts while the rollups are. LMDB's own
    /// changed pages, tens of MB per commit, are not counted.
    fn needed(&self) -> u64 {
        let addresses = u64::from(self.addresses);
        let days = self.days.len() as u64 * 4;
        let clusters = addresses * BYTES_PER_ADDRESS + days;
        let rollups = addresses * 5 + days + self.busiest * DAY_ENTRY_BYTES + PENDING_BYTES;
        clusters.max(rollups)
    }
}

/// Reads what a grouping needs, `None` if the chain is too short.
fn plan(env: &Env, clusters: &ClustersDb<'_>) -> Result<Option<Plan>, ClusterError> {
    let blocks = BlocksDb::open(env)?;
    let rollups = RollupsDb::open(env)?;
    let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
    let Some(through) = blocks
        .last(&rtxn)?
        .and_then(|(tip, _)| through_for(tip.height))
    else {
        return Ok(None);
    };
    let old = clusters.state(&rtxn)?;

    let mut days = Vec::with_capacity(through.0 as usize + 2);
    let mut addresses = 0;
    for height in 0..=through.0 + 1 {
        let block = blocks
            .get(
                &rtxn,
                &BlockKey {
                    height: Height(height),
                },
            )?
            .ok_or(ClusterError::MissingBlock { height })?;
        days.push(Day::of_block(days.last().copied(), block.header_time));
        addresses = block.first_addr_id.0;
    }

    // Days whose last block is at or below both the grouping and the day
    // rollups: a lone address reads its `day_rollups` rows up to there.
    let covered = rollups.mark(&rtxn)?.and_then(|mark| {
        let last = mark.height.min(through);
        days[last.0 as usize + 1].0.checked_sub(1).map(Day)
    });
    drop(rtxn);

    let mut busiest = 0;
    let counted: Vec<Day> = days
        .iter()
        .copied()
        .filter(|&day| covered.is_some_and(|covered| day <= covered))
        .collect();
    for chunk in counted
        .chunk_by(|a, b| a == b)
        .collect::<Vec<_>>()
        .chunks(100)
    {
        let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
        for day in chunk {
            busiest = busiest.max(clusters.active_on(&rtxn, day[0])?);
        }
    }

    Ok(Some(Plan {
        through,
        old,
        addresses,
        days,
        covered,
        busiest,
    }))
}

/// Groups the input addresses of every transaction up to the highest block
/// no reorg reaches, if the current grouping does not already, within
/// `limit` bytes of memory, and counts what each group did each day. A
/// transaction with at least `coinjoin_min` input addresses and outputs of
/// one value is a likely `CoinJoin` and joins nothing. A grouping made with
/// another limit is replaced. The old grouping stays readable until the new
/// one is complete.
///
/// # Errors
///
/// Returns an error if a database operation fails, `coinjoin_min` is under
/// [`LEAST_COINJOIN_MIN`] or the memory needed is over `limit`, in the last
/// two cases with nothing changed.
pub fn regroup(env: &Env, limit: u64, coinjoin_min: u32) -> Result<Regrouped, ClusterError> {
    regroup_timed(env, limit, coinjoin_min).map(|(regrouped, _)| regrouped)
}

/// The `CoinJoin` limit of the current grouping, or
/// [`DEFAULT_COINJOIN_MIN`] when there is none: what a run regroups with,
/// so it keeps the limit last chosen.
///
/// # Errors
///
/// Returns an error if a database operation fails.
pub fn current_coinjoin_min(env: &Env) -> Result<u32, ClusterError> {
    let clusters = ClustersDb::open(env)?;
    let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
    Ok(clusters
        .state(&rtxn)?
        .map_or(DEFAULT_COINJOIN_MIN, |state| state.coinjoin_min))
}

/// How long the parts of a [`regroup`] took.
#[derive(Debug, Clone, Copy, Default)]
pub struct RegroupTimes {
    /// Joining the addresses and writing the groups, old rows deleted.
    pub grouping: Duration,
    /// Counting what each group did each day.
    pub rollups: Duration,
}

/// [`regroup`], with how long its parts took (#30).
///
/// # Errors
///
/// As [`regroup`].
pub fn regroup_timed(
    env: &Env,
    limit: u64,
    coinjoin_min: u32,
) -> Result<(Regrouped, RegroupTimes), ClusterError> {
    if coinjoin_min < LEAST_COINJOIN_MIN {
        return Err(ClusterError::CoinJoinMinTooSmall(coinjoin_min));
    }
    let mut times = RegroupTimes::default();
    let started = Instant::now();
    let clusters = ClustersDb::open(env)?;
    let links = LinksDb::open(env)?;

    let Some(plan) = plan(env, &clusters)? else {
        return Ok((Regrouped::TooShort, times));
    };
    if let Some(old) = plan.old
        && old.through == plan.through
        && old.filter == FILTER_VERSION
        && old.coinjoin_min == coinjoin_min
        && old.covered == plan.covered
    {
        // What a grouping that stopped part way, or the one before the
        // last, left.
        delete(env, &clusters, old.generation ^ 1)?;
        return Ok((Regrouped::Unchanged(old), times));
    }

    let needed = plan.needed();
    if needed > limit {
        return Err(ClusterError::TooLittleMemory {
            addresses: plan.addresses,
            needed,
            limit,
        });
    }

    let mut groups = UnionFind::new(plan.addresses);
    let skipped = join(env, &links, plan.through, coinjoin_min, &mut groups)?;
    let generation = plan.old.map_or(0, |old| old.generation ^ 1);
    let state = ClustersState {
        generation,
        through: plan.through,
        filter: FILTER_VERSION,
        coinjoin_min,
        covered: plan.covered,
    };

    // Rows of a grouping that stopped part way, and with no current
    // grouping, of one from before the rollups.
    delete(env, &clusters, generation)?;
    if plan.old.is_none() {
        delete(env, &clusters, generation ^ 1)?;
    }
    let grouped = Grouped::new(&mut groups);
    write(env, &clusters, &mut groups, &grouped, generation)?;
    let counting = Instant::now();
    count_rollups(
        env,
        &links,
        &clusters,
        &mut groups,
        &grouped,
        &plan,
        generation,
    )?;
    times.rollups = counting.elapsed();
    let mut wtxn = env.write_txn().map_err(IndexError::Lmdb)?;
    clusters.set_state(&mut wtxn, &state)?;
    wtxn.commit().map_err(IndexError::Lmdb)?;
    if let Some(old) = plan.old {
        delete(env, &clusters, old.generation)?;
    }
    // The rest: joining, writing and deleting.
    times.grouping = started.elapsed().saturating_sub(times.rollups);

    Ok((Regrouped::New(state, skipped), times))
}

/// Joins the input addresses of every transaction up to `through` but the
/// coinbases and likely `CoinJoin`s, and returns how many of these it
/// left out.
fn join(
    env: &Env,
    links: &LinksDb<'_>,
    through: Height,
    coinjoin_min: u32,
    groups: &mut UnionFind,
) -> Result<u64, ClusterError> {
    let least_inputs = usize::try_from(coinjoin_min).unwrap_or(usize::MAX);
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
                // One entry per address: the inputs are distinct.
                if value.inputs.len() >= least_inputs {
                    let amounts: Vec<u64> =
                        value.outputs.iter().map(|entry| entry.amount).collect();
                    if is_likely_coinjoin(value.inputs.len(), &amounts, coinjoin_min) {
                        skipped += 1;
                        continue;
                    }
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

    Ok(skipped)
}

/// Which roots have another member: a bit per address.
struct Grouped(Vec<u64>);

impl Grouped {
    /// Points every parent at its root, and marks each root with another
    /// member.
    fn new(groups: &mut UnionFind) -> Self {
        let len = u32::try_from(groups.parent.len()).unwrap_or(u32::MAX);
        let mut bits = vec![0_u64; (len as usize).div_ceil(64)];
        for id in 0..len {
            let root = groups.find(id);
            if root != id {
                bits[root as usize / 64] |= 1 << (root % 64);
            }
        }
        Self(bits)
    }

    /// The group of `id`, if it has another member.
    fn root(&self, groups: &mut UnionFind, id: u32) -> Option<ClusterId> {
        let root = groups.find(id);
        (root != id || self.0[id as usize / 64] & (1 << (id % 64)) != 0).then_some(ClusterId(root))
    }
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
    grouped: &Grouped,
    generation: u8,
) -> Result<(), ClusterError> {
    let addresses = u32::try_from(groups.parent.len()).unwrap_or(u32::MAX);
    let mut count = 0;
    for id in 0..addresses {
        count += usize::from(grouped.root(groups, id).is_some());
    }

    let mut wtxn = env.write_txn().map_err(IndexError::Lmdb)?;
    let mut rows = 0;
    // Exactly sized, so it takes the 8 bytes per address counted.
    let mut members = Vec::with_capacity(count);
    for id in 0..addresses {
        let Some(root) = grouped.root(groups, id) else {
            continue;
        };
        let key = AddrClusterKey {
            generation,
            addr_id: AddrId(id),
        };
        clusters.put_addr(&mut wtxn, &key, root)?;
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
            cluster: root,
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

/// The second pass over `links` (#29): counts what each group of two or
/// more did on each covered day, every transaction once per group and
/// side, `CoinJoin`s included, and writes the days in order. A day is read
/// in read transactions of at most [`BLOCKS_PER_READ`] blocks and written
/// once they are closed.
fn count_rollups(
    env: &Env,
    links: &LinksDb<'_>,
    clusters: &ClustersDb<'_>,
    groups: &mut UnionFind,
    grouped: &Grouped,
    plan: &Plan,
    generation: u8,
) -> Result<(), ClusterError> {
    let Some(covered) = plan.covered else {
        return Ok(());
    };
    let mut pending: Vec<(ClusterDayKey, DayRollupValue)> = Vec::new();
    let mut first = 0;
    let counted = &plan.days[..=plan.through.0 as usize];

    for blocks in counted.chunk_by(|a, b| a == b) {
        let day = blocks[0];
        let end = first + u32::try_from(blocks.len()).unwrap_or(u32::MAX);
        if day > covered {
            break;
        }
        let mut counts: BTreeMap<ClusterId, DayRollupValue> = BTreeMap::new();
        let mut ids = Vec::new();
        let mut from = first;
        while from < end {
            let to = from.saturating_add(BLOCKS_PER_READ).min(end);
            let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
            for height in from..to {
                for (key, value) in links.block(&rtxn, Height(height))? {
                    // Every lone address counts as one stand-in, dropped
                    // below: its rollups are its own `day_rollups` rows.
                    count_tx(&mut counts, &mut ids, &key, &value, |addr_id| {
                        grouped.root(groups, addr_id.0).unwrap_or(LONE)
                    })
                    .map_err(|cluster| ClusterError::RollupOverflow {
                        day: day.0,
                        cluster: cluster.0,
                    })?;
                }
            }
            from = to;
        }
        first = end;

        pending.extend(
            counts
                .into_iter()
                .filter(|&(cluster, _)| cluster != LONE)
                .map(|(cluster, value)| {
                    let key = ClusterDayKey {
                        generation,
                        day,
                        cluster,
                    };
                    (key, value)
                }),
        );
        if pending.len() >= ROWS_PER_COMMIT {
            put_days(env, clusters, &mut pending)?;
        }
    }

    put_days(env, clusters, &mut pending)
}

/// Writes and empties `pending`.
fn put_days(
    env: &Env,
    clusters: &ClustersDb<'_>,
    pending: &mut Vec<(ClusterDayKey, DayRollupValue)>,
) -> Result<(), ClusterError> {
    let mut wtxn = env.write_txn().map_err(IndexError::Lmdb)?;
    for (key, value) in pending.drain(..) {
        clusters.put_day(&mut wtxn, &key, &value)?;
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
