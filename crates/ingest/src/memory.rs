//! How much memory the sync is given, and how it is shared.
//!
//! The amount is a target for satoscope as a whole, not a hard limit. The
//! sync's own buffers take about [`BUFFERS_GB`]. Of what is left, a third
//! goes to the address cache, which is reserved up front, and the rest is
//! left to the system, which caches the database files in it. That cache
//! belongs to the system, which may give it more or less.

use std::fmt;

use codec::records::edges::MAX_EDGE_PAIRS;

use crate::script_cache::ScriptCache;

/// Memory the sync's own buffers take, in GB: blocks downloaded ahead,
/// the queues between the stages, the coins and rows of a batch.
pub const BUFFERS_GB: u64 = 6;

/// Smallest target, in GB: below it, the address cache would be smaller
/// than without a target.
pub const MIN_GB: u64 = 10;

const GB: u64 = 1_000_000_000;

/// Error for a memory target that does not fit.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MemoryError {
    /// The target is under [`MIN_GB`].
    #[error("{0} GB of memory is too little: the sync needs at least {MIN_GB} GB")]
    TooSmall(u64),

    /// The transactions per save entered do not fit the target with what
    /// else the sync needs.
    #[error(
        "{txs} transactions per save do not fit in {gb} GB of memory: the largest that fits is {largest}"
    )]
    SaveTooLarge {
        /// The transactions per save entered.
        txs: u64,
        /// The target, in GB.
        gb: u64,
        /// The most transactions per save that fit.
        largest: u64,
    },

    /// The target is over what the machine has.
    #[error("{target} GB of memory is more than this machine's {machine} GB")]
    TooLarge {
        /// The target, in GB.
        target: u64,
        /// The machine's memory, in GB, rounded down.
        machine: u64,
    },
}

/// How the memory is shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    /// Scripts in each of the address cache's two generations.
    pub(crate) generation: usize,

    /// The most links one slice of a day's edges holds while it is counted.
    pub(crate) edge_slice_pairs: usize,

    /// The most links a transaction gets `day_edges` rows for.
    pub(crate) edge_bound: usize,

    /// The target, in bytes.
    target: u64,

    /// What each queue of the sync may hold beyond one block.
    pub(crate) queues: Queues,

    /// Transactions per save.
    save_txs: u64,

    /// Transactions counted into day rollups per commit when an index
    /// catches up on them.
    pub(crate) catch_up_txs: u64,
}

/// The share of the memory target that one slice of a day's edges takes:
/// a fiftieth. The address cache takes a third of what [`BUFFERS_GB`]
/// leaves, and the rest is left to the system, so the slice sits in that
/// part and the total stays under the target at every allowed value. Each
/// slice also rebuilds the day's rollup counts and miner set, one entry per
/// address active that day, which this share does not count: tens of MB on
/// a busy day.
const EDGE_SLICE_SHARE: u64 = 50;

/// Bytes a link takes while a slice of edges is counted, in a `BTreeMap`.
const EDGE_PAIR_BYTES: u64 = 64;

fn edge_slice_pairs(target: u64) -> usize {
    usize::try_from(target / EDGE_SLICE_SHARE / EDGE_PAIR_BYTES).unwrap_or(usize::MAX)
}

impl Default for Memory {
    /// Without a target: an address cache of about 1.2 GB.
    fn default() -> Self {
        Self {
            generation: ScriptCache::generation_for(13 * GB / 10),
            edge_slice_pairs: edge_slice_pairs(MIN_GB * GB),
            edge_bound: MAX_EDGE_PAIRS,
            target: MIN_GB * GB,
            queues: CEILING,
            save_txs: SAVE_TXS,
            catch_up_txs: CATCH_UP_TXS,
        }
    }
}

impl Memory {
    /// Shares a target of `gb` GB, on a machine with `machine` bytes of
    /// memory if that is known, with `save_txs` transactions per save if
    /// entered, else as many as the target allows up to [`SAVE_TXS`].
    ///
    /// # Errors
    ///
    /// Returns an error if the target is under [`MIN_GB`] or over the
    /// machine's memory, or the save entered does not fit.
    pub fn new(gb: u64, machine: Option<u64>, save_txs: Option<u64>) -> Result<Self, MemoryError> {
        if gb < MIN_GB {
            return Err(MemoryError::TooSmall(gb));
        }
        if let Some(machine) = machine
            && gb.saturating_mul(GB) > machine
        {
            return Err(MemoryError::TooLarge {
                target: gb,
                machine: machine / GB,
            });
        }

        let shares = match split(gb * GB, save_txs) {
            Ok(shares) => shares,
            Err(error) => {
                let fits = largest_save(gb * GB);
                return Err(match save_txs {
                    Some(txs) if fits >= BLOCK_TXS => MemoryError::SaveTooLarge {
                        txs,
                        gb,
                        largest: fits,
                    },
                    _ => MemoryError::TooSmall(error.limit / GB),
                });
            }
        };

        Ok(Self {
            generation: ScriptCache::generation_for((gb - BUFFERS_GB) * GB / 3),
            edge_slice_pairs: edge_slice_pairs(gb * GB),
            edge_bound: MAX_EDGE_PAIRS,
            target: gb * GB,
            queues: shares.queues,
            save_txs: shares.save_txs,
            catch_up_txs: shares.catch_up_txs,
        })
    }

    /// The whole target, in bytes, or [`MIN_GB`] without one. A job that
    /// runs once the caches are freed, such as the clusters, may use it.
    #[must_use]
    pub fn target_bytes(&self) -> u64 {
        self.target
    }

    /// Transactions per save.
    #[must_use]
    pub fn save_txs(&self) -> u64 {
        self.save_txs
    }

    /// Bytes the address cache takes once full.
    #[must_use]
    pub fn address_cache_bytes(&self) -> u64 {
        ScriptCache::bytes(self.generation)
    }
}

impl Memory {
    /// The same, with slices of edges of at most `pairs` links. For tests,
    /// which need many slices on small days.
    #[doc(hidden)]
    #[must_use]
    pub fn with_edge_slice_pairs(self, pairs: usize) -> Self {
        Self {
            edge_slice_pairs: pairs,
            ..self
        }
    }

    /// The same, with queues of at most `bytes` each beyond one block. For
    /// tests, whose blocks are too small to fill the queues of any limit.
    #[doc(hidden)]
    #[must_use]
    pub fn with_queue_bytes(self, bytes: u64) -> Self {
        Self {
            queues: Queues {
                ahead: bytes,
                downloaded: bytes,
                prepared: bytes,
                looked_up: bytes,
            },
            ..self
        }
    }

    /// The same, with transactions of more than `bound` links kept as big
    /// ones. For tests: the fixtures have no transaction near
    /// [`MAX_EDGE_PAIRS`], and the edges must read the same for any bound.
    #[doc(hidden)]
    #[must_use]
    pub fn with_edge_bound(self, bound: usize) -> Self {
        Self {
            edge_bound: bound,
            ..self
        }
    }
}

impl fmt::Display for Memory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[expect(clippy::cast_precision_loss, reason = "shown rounded")]
        let gb = self.address_cache_bytes() as f64 / 1e9;
        write!(f, "address cache {gb:.1} GB")
    }
}

/// The largest serialized block the protocol allows.
pub const MAX_BLOCK: u64 = 4_000_000;

/// Bytes of memory per serialized byte of a decoded block, at most: 1.95
/// measured (`tests/memory_use.rs`).
pub const DECODED: u64 = 3;

/// Bytes of memory per serialized byte of a block prepared for the writer,
/// at most: 0.45 measured.
pub const PREPARED: u64 = 2;

/// Bytes of memory a save takes per transaction, at most: 1,133 to 1,147
/// measured as the process's own memory, LMDB's changed pages and what
/// the allocator keeps included.
pub const SAVE_TX_BYTES: u64 = 1_536;

/// The most transactions one block can hold: none is under 60 bytes. A
/// save ends at a block's end, so it holds at least one block.
const BLOCK_TXS: u64 = MAX_BLOCK / 60;

/// The process with nothing queued and nothing cached: 35 MB measured.
const BASE: u64 = 64_000_000;

/// Headers the sync keeps, a ceiling for mainnet (about 930,000 today),
/// and the bytes of each: the header, and its hash in the list followed,
/// the list of blocks missing and the download's own.
const HEADERS: u64 = 1_000_000;
const HEADER_BYTES: u64 = 80 + 3 * 32;

/// The least the sync's queues can be: one largest block in each place.
/// Six decoded (the next download, a helper's copy of it, the chunk being
/// read, the reader's hand, the block queue and the prepare batch), four
/// prepared (their queue, the lookup batch, the looked up queue and the
/// writer), and the bytes two peers are receiving. Each stage waits only
/// for the one before or for room in the one after, so one block in each
/// place keeps the line moving.
pub const SYNC_FLOOR: u64 = (6 * DECODED + 4 * PREPARED + 2) * MAX_BLOCK;

/// The most each queue holds beyond [`SYNC_FLOOR`], from the lengths today:
/// 250 blocks ahead with chunks of up to 16 for a helper and the reader,
/// and 50 peers receiving; 64 blocks in each of two queues; a lookup batch
/// of 8; 24 blocks looked up ahead.
pub const CEILING: Queues = Queues {
    ahead: ((250 + 2 * 16) * DECODED + 50) * MAX_BLOCK,
    downloaded: 2 * 64 * DECODED * MAX_BLOCK,
    prepared: (64 + 8) * PREPARED * MAX_BLOCK,
    looked_up: 24 * PREPARED * MAX_BLOCK,
};

/// Transactions per save when none is entered, at most.
pub const SAVE_TXS: u64 = 200_000;

/// Transactions counted into day rollups per commit when an index catches
/// up on them, at most.
pub const CATCH_UP_TXS: u64 = 1_000_000;

/// What the address cache got before the split: a third of what a fixed
/// [`BUFFERS_GB`] left. Kept wherever the rest still fits, so the usual
/// runs do not change.
fn cache_before(limit: u64) -> u64 {
    limit.saturating_sub(BUFFERS_GB * GB) / 3
}

/// Bytes each queue of the sync may hold beyond [`SYNC_FLOOR`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Queues {
    /// Every block the download holds, on its way or waiting for the reader.
    pub ahead: u64,
    /// The blocks between the reader and prepare, prepare's batch included.
    pub downloaded: u64,
    /// The prepared blocks up to the lookups' batch, the batch included.
    pub prepared: u64,
    /// The blocks looked up ahead of the writer.
    pub looked_up: u64,
}

impl Queues {
    /// All of them together.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.ahead + self.downloaded + self.prepared + self.looked_up
    }

    /// `bytes` among the queues, in the proportions of [`CEILING`], each
    /// at most its ceiling.
    fn of(bytes: u64) -> Self {
        let bytes = bytes.min(CEILING.total());
        let part = |ceiling: u64| {
            u64::try_from(u128::from(bytes) * u128::from(ceiling) / u128::from(CEILING.total()))
                .unwrap_or(ceiling)
        };
        Self {
            ahead: part(CEILING.ahead),
            downloaded: part(CEILING.downloaded),
            prepared: part(CEILING.prepared),
            looked_up: part(CEILING.looked_up),
        }
    }
}

/// How the limit entered is shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Split {
    /// What the sync needs whatever else it gets: the process itself,
    /// [`SYNC_FLOOR`], the headers and a save.
    pub needed: u64,
    /// Transactions per save.
    pub save_txs: u64,
    /// What each queue may hold beyond the floor.
    pub queues: Queues,
    /// Transactions per commit when the day rollups catch up.
    pub catch_up_txs: u64,
    /// The address cache.
    pub address_cache: u64,
    /// Left to the system, which caches the database files in it. The
    /// slices of a day's edges sit in it too, a fiftieth of the limit.
    pub system: u64,
}

/// The limit does not hold what the sync needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "{limit} bytes of memory are too few: the sync needs {needed}, {} more \
     (blocks in flight {SYNC_FLOOR}, headers {headers}, {save_txs} transactions per save {save})",
    needed - limit
)]
pub struct TooLittle {
    /// The limit entered.
    pub limit: u64,
    /// The least that works.
    pub needed: u64,
    /// Bytes of the headers.
    pub headers: u64,
    /// Transactions per save.
    pub save_txs: u64,
    /// Bytes of a save.
    pub save: u64,
}

/// The most transactions per save that fit in `limit` bytes with what else
/// the sync needs.
fn largest_save(limit: u64) -> u64 {
    limit.saturating_sub(BASE + SYNC_FLOOR + HEADERS * HEADER_BYTES) / SAVE_TX_BYTES
}

/// Shares `limit` bytes, with `save_txs` transactions per save if entered.
///
/// The order: what the sync cannot work without, then the queues, which
/// get half of the rest up to today's lengths, then the address cache: a
/// third of what is left, or what it got before the split where the rest
/// still fits. The remainder is left to the system.
///
/// # Errors
///
/// Returns [`TooLittle`] if what the sync needs does not fit.
pub fn split(limit: u64, save_txs: Option<u64>) -> Result<Split, TooLittle> {
    let headers = HEADERS * HEADER_BYTES;
    let fixed = BASE + SYNC_FLOOR + headers;
    let save_txs = save_txs.unwrap_or_else(|| {
        // A save at least one block, at most the default, and a tenth of
        // what is left.
        let fits = limit.saturating_sub(fixed) / 10 / SAVE_TX_BYTES;
        fits.clamp(BLOCK_TXS, SAVE_TXS.max(BLOCK_TXS))
    });
    let save = save_txs.max(BLOCK_TXS).saturating_mul(SAVE_TX_BYTES);
    let needed = fixed.saturating_add(save);
    let rest = limit.checked_sub(needed).ok_or(TooLittle {
        limit,
        needed,
        headers,
        save_txs,
        save,
    })?;

    let queues = Queues::of(rest / 2);
    let left = rest - queues.total();
    let before = cache_before(limit);
    let address_cache = if limit - before >= needed + queues.total() && before > 0 {
        before
    } else {
        left / 3
    };
    // Catching up runs before the queues and the cache fill.
    let catch_up_txs = (limit - fixed) / 10 / SAVE_TX_BYTES;

    Ok(Split {
        needed,
        save_txs,
        queues,
        catch_up_txs: catch_up_txs.clamp(1, CATCH_UP_TXS),
        address_cache,
        system: limit - needed - queues.total() - address_cache,
    })
}

/// The machine's memory in bytes, if the system says.
#[must_use]
pub fn machine() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|line| line.starts_with("MemTotal:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kb.checked_mul(1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_the_old_cache() {
        let memory = Memory::default();
        assert_eq!(memory.generation, (1 << 24) / 8 * 7);
        assert!((1_200_000_000..1_300_000_000).contains(&memory.address_cache_bytes()));
    }

    #[test]
    fn a_third_of_what_the_buffers_leave_goes_to_the_addresses() {
        let memory = Memory::new(42, Some(64 * GB), None).unwrap();
        assert!(memory.address_cache_bytes() <= 12 * GB);
        assert!(memory.address_cache_bytes() > 6 * GB);

        let smallest = Memory::new(MIN_GB, None, None).unwrap();
        assert!(smallest.address_cache_bytes() >= Memory::default().address_cache_bytes());
    }

    #[test]
    fn the_usual_run_gets_todays_queues_save_and_cache() {
        // 42 GB with 1,000,000 transactions per save.
        let split = split(42 * GB, Some(1_000_000)).unwrap();
        assert_eq!(split.queues, CEILING);
        assert_eq!(split.save_txs, 1_000_000);
        assert_eq!(split.catch_up_txs, CATCH_UP_TXS);
        assert_eq!(
            ScriptCache::generation_for(split.address_cache),
            Memory::new(42, None, None).unwrap().generation
        );
    }

    #[test]
    fn every_usual_limit_gets_todays_lengths() {
        for gb in 13..=512 {
            let split = split(gb * GB, None).unwrap();
            assert_eq!(split.queues, CEILING, "{gb} GB");
            assert_eq!(split.save_txs, SAVE_TXS, "{gb} GB");
            assert_eq!(
                ScriptCache::generation_for(split.address_cache),
                Memory::new(gb, None, None).unwrap().generation,
                "{gb} GB"
            );
        }
    }

    #[test]
    fn the_parts_never_exceed_the_limit() {
        for mb in (0..=64_000).step_by(250) {
            let limit = mb * 1_000_000;
            for save in [
                None,
                Some(1),
                Some(200_000),
                Some(1_000_000),
                Some(5_000_000),
            ] {
                let Ok(split) = split(limit, save) else {
                    continue;
                };
                let sum = split.needed + split.queues.total() + split.address_cache + split.system;
                assert_eq!(sum, limit, "{mb} MB, {save:?}");
                assert!(split.queues.ahead <= CEILING.ahead);
                assert!(split.catch_up_txs >= 1);
            }
        }
    }

    #[test]
    fn the_smallest_limit_is_what_the_sync_needs() {
        let needed = BASE + SYNC_FLOOR + HEADERS * HEADER_BYTES + BLOCK_TXS * SAVE_TX_BYTES;
        assert!(needed < 500_000_000, "{needed}");
        let error = split(needed - 1, None).unwrap_err();
        assert_eq!((error.needed, error.limit), (needed, needed - 1));
        assert!(error.to_string().contains(", 1 more"), "{error}");
        let split = split(needed, None).unwrap();
        assert_eq!((split.queues.total(), split.save_txs), (0, BLOCK_TXS));
    }

    #[test]
    fn the_catch_up_follows_the_limit() {
        assert_eq!(Memory::default().catch_up_txs, CATCH_UP_TXS);
        assert_eq!(
            Memory::new(42, None, None).unwrap().catch_up_txs,
            CATCH_UP_TXS
        );
        let small = Memory::new(MIN_GB, None, None).unwrap();
        assert_eq!(
            small.catch_up_txs,
            split(MIN_GB * GB, None).unwrap().catch_up_txs
        );
    }

    #[test]
    fn an_entered_save_that_does_not_fit_names_the_largest_that_does() {
        let usual = Memory::new(42, None, Some(1_000_000)).unwrap();
        assert_eq!(usual.save_txs(), 1_000_000);
        assert_eq!(Memory::new(42, None, None).unwrap().save_txs(), SAVE_TXS);

        let largest = largest_save(10 * GB);
        assert!(Memory::new(10, None, Some(largest)).is_ok());
        let error = Memory::new(10, None, Some(largest + 1)).unwrap_err();
        assert_eq!(
            error,
            MemoryError::SaveTooLarge {
                txs: largest + 1,
                gb: 10,
                largest
            }
        );
        assert!(
            error
                .to_string()
                .contains(&format!("the largest that fits is {largest}"))
        );
    }

    #[test]
    fn targets_that_do_not_fit_are_refused() {
        assert_eq!(Memory::new(4, None, None), Err(MemoryError::TooSmall(4)));
        assert_eq!(
            Memory::new(42, Some(32 * GB + 5), None),
            Err(MemoryError::TooLarge {
                target: 42,
                machine: 32
            })
        );
    }
}
