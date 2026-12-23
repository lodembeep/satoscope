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

/// Smallest target, in GB: the least that holds what the sync needs,
/// [`smallest_limit`], about 0.66 GB, rounded up to a whole GB.
pub const MIN_GB: u64 = 1;

/// What the sync assumes without a target, in GB: the edge slices and the
/// jobs that run once the caches are freed are sized from it, as before.
pub const DEFAULT_GB: u64 = 10;

const GB: u64 = 1_000_000_000;

/// Error for a memory target that does not fit.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MemoryError {
    /// The target does not hold what the sync needs.
    #[error(
        "{gb} GB of memory is too little: the sync needs at least {} MB, so {MIN_GB} GB or more",
        needed / 1_000_000
    )]
    TooSmall {
        /// The target, in GB.
        gb: u64,
        /// Bytes the sync needs.
        needed: u64,
    },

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

    /// Bytes a save may take, priced by [`save_price`]: a save ends before
    /// a block that would take it past them. It is what the split reserves
    /// for a save and all it leaves to the system. LMDB's changed pages are
    /// in the price: they are held in the process's own memory until the
    /// commit, and the measurement counts them.
    pub(crate) save_bytes: u64,

    /// Transactions counted into day rollups per commit when an index
    /// catches up on them.
    pub(crate) catch_up_txs: u64,

    /// For tests: the process aborts after this many rounds of the
    /// catch-up, each a few days committed.
    pub(crate) abort_after_catch_up: Option<u32>,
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
            edge_slice_pairs: edge_slice_pairs(DEFAULT_GB * GB),
            edge_bound: MAX_EDGE_PAIRS,
            target: DEFAULT_GB * GB,
            queues: CEILING,
            save_txs: SAVE_TXS,
            // Without a target, saves end by their count only.
            save_bytes: u64::MAX,
            catch_up_txs: CATCH_UP_TXS,
            abort_after_catch_up: None,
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
    /// Returns an error if the target does not hold what the sync needs or
    /// is over the machine's memory, or the save entered does not fit.
    pub fn new(gb: u64, machine: Option<u64>, save_txs: Option<u64>) -> Result<Self, MemoryError> {
        if let Some(machine) = machine
            && gb.saturating_mul(GB) > machine
        {
            return Err(MemoryError::TooLarge {
                target: gb,
                machine: machine / GB,
            });
        }

        let Ok(shares) = split(gb * GB, save_txs) else {
            let fits = largest_save(gb * GB);
            return Err(match save_txs {
                Some(txs) if fits > 0 => MemoryError::SaveTooLarge {
                    txs,
                    gb,
                    largest: fits,
                },
                _ => MemoryError::TooSmall {
                    gb,
                    needed: smallest_limit(),
                },
            });
        };

        Ok(Self {
            generation: ScriptCache::generation_for(shares.address_cache),
            edge_slice_pairs: edge_slice_pairs(gb * GB),
            edge_bound: MAX_EDGE_PAIRS,
            target: gb * GB,
            queues: shares.queues,
            save_txs: shares.save_txs,
            // Everything the limit leaves: the count entered decides when
            // to save, and the bytes only when memory runs out.
            save_bytes: shares.save + shares.system,
            catch_up_txs: shares.catch_up_txs,
            abort_after_catch_up: None,
        })
    }

    /// The whole target, in bytes, or [`DEFAULT_GB`] without one. A job that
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

    /// The same, with saves of at most `bytes`, priced by [`save_price`].
    /// For tests, whose blocks are too small to reach the share of any
    /// limit.
    #[doc(hidden)]
    #[must_use]
    pub fn with_save_bytes(self, bytes: u64) -> Self {
        Self {
            save_bytes: bytes,
            ..self
        }
    }

    /// The same, with generations of `scripts` scripts in the address
    /// cache. For tests, whose chains are too short to fill the cache of
    /// any limit.
    #[doc(hidden)]
    #[must_use]
    pub fn with_cache_generation(self, scripts: usize) -> Self {
        Self {
            generation: scripts,
            ..self
        }
    }

    /// The same, with `txs` transactions per commit when the day rollups
    /// catch up. For tests, whose chains are too short to need more than
    /// one commit at any limit.
    #[doc(hidden)]
    #[must_use]
    pub fn with_catch_up_txs(self, txs: u64) -> Self {
        Self {
            catch_up_txs: txs,
            ..self
        }
    }

    /// The same, aborting the process after `rounds` rounds of the
    /// catch-up of the day rollups, each a few days committed. For tests of
    /// a catch-up stopped part way.
    #[doc(hidden)]
    #[must_use]
    pub fn abort_after_catch_up(self, rounds: u32) -> Self {
        Self {
            abort_after_catch_up: Some(rounds),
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
        write!(f, "address cache {}", Size(self.address_cache_bytes()))?;
        if self.save_bytes != u64::MAX {
            write!(
                f,
                ", blocks in flight up to {}, a save up to {}",
                Size(SYNC_FLOOR + self.queues.total()),
                Size(self.save_bytes)
            )?;
        }
        Ok(())
    }
}

/// Bytes shown in GB, or in MB under 1 GB.
struct Size(u64);

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        #[expect(clippy::cast_precision_loss, reason = "shown rounded")]
        let bytes = self.0 as f64;
        if self.0 < GB {
            write!(f, "{:.0} MB", bytes / 1e6)
        } else {
            write!(f, "{:.1} GB", bytes / 1e9)
        }
    }
}

/// The largest serialized block the protocol allows.
pub const MAX_BLOCK: u64 = 4_000_000;

/// Bytes of memory per serialized byte of a decoded block, at most. Measured
/// on 2026-12-23 (`tests/memory_use.rs`, each shape in a fresh process):
/// 1.94 to 2.12 for transactions of 215 to 811 bytes, 3.12 for the smallest
/// valid ones, 3.73 in the review's run, and up to 4.64 for blocks made only
/// of transactions of 61 to 64 bytes, which only a lying peer would send.
pub const DECODED: u64 = 5;

/// Bytes of memory per serialized byte of a block prepared for the writer,
/// at most. Measured as [`DECODED`]: 1.06 to 2.12 for transactions of 215
/// to 811 bytes, 4.21 for the smallest valid ones, 5.59 in the review's run.
pub const PREPARED: u64 = 6;

/// Bytes of memory a save takes per transaction, besides its inputs and
/// outputs. Measured on 2026-12-23 (`tests/memory_use.rs`, the process's
/// own memory with LMDB's changed pages and what the allocator keeps): 1,235
/// bytes per transaction of 2 inputs and 2 outputs, 9,076 of 2 and 20,
/// 3,300 of 10 and 2. So about 436 bytes an output and 258 an input, and
/// nothing left for the transaction itself. The prices below keep a margin
/// of 15 to 45 % on all three.
pub const SAVE_TX: u64 = 200;

/// Bytes of memory a save takes per input.
pub const SAVE_INPUT: u64 = 300;

/// Bytes of memory a save takes per output.
pub const SAVE_OUTPUT: u64 = 500;

/// Bytes of memory a save takes for a transaction of `inputs` inputs and
/// `outputs` outputs, at most.
#[must_use]
pub const fn save_price(inputs: u64, outputs: u64) -> u64 {
    SAVE_TX + inputs * SAVE_INPUT + outputs * SAVE_OUTPUT
}

/// What a save is priced at per transaction when sized by a count of
/// transactions: two inputs and three outputs, more than the average of
/// the early chain. A save of heavier transactions ends sooner, by its
/// bytes.
pub const TYPICAL_TX: u64 = save_price(2, 3);

/// The most a save of one block can take: outputs are what a save pays
/// most for per byte of block, and one takes at least 9 bytes.
const BLOCK_SAVE: u64 = MAX_BLOCK / 9 * SAVE_OUTPUT + SAVE_TX;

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
///
/// The helper's copy and the chunk being read are chunks, not blocks: a
/// chunk is cut to about 1 MB by the average size of the blocks before it,
/// so on the chain it holds less than one largest block. A peer that sends
/// a block of 4 MB for every header, which the missing merkle check lets
/// through, can make each of them up to 16 such blocks, 192 MB more.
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
    /// Bytes a save may take, priced by [`save_price`].
    pub save: u64,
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
    limit.saturating_sub(fixed()) / TYPICAL_TX
}

/// The least the sync works in: what it needs besides a save, and a save
/// of one heaviest block.
#[must_use]
pub fn smallest_limit() -> u64 {
    fixed() + BLOCK_SAVE
}

/// What the sync needs besides a save: the process, [`SYNC_FLOOR`], the
/// headers and the smallest address cache.
fn fixed() -> u64 {
    BASE + SYNC_FLOOR + HEADERS * HEADER_BYTES + ScriptCache::bytes(ScriptCache::generation_for(0))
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
    let fixed = fixed();
    let save_txs = save_txs.unwrap_or_else(|| {
        // A tenth of what is left, at most the default.
        let fits = limit.saturating_sub(fixed) / 10 / TYPICAL_TX;
        fits.clamp(1, SAVE_TXS)
    });
    // At least one block of the heaviest kind, which a save always holds.
    let save = save_txs.saturating_mul(TYPICAL_TX).max(BLOCK_SAVE);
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
    let catch_up_txs = (limit - fixed) / 10 / TYPICAL_TX;

    Ok(Split {
        needed,
        save_txs,
        save,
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

        // A target as large as the one assumed without one gets at least
        // its cache; a smaller one may get less.
        let assumed = Memory::new(DEFAULT_GB, None, None).unwrap();
        assert!(assumed.address_cache_bytes() >= Memory::default().address_cache_bytes());
    }

    #[test]
    fn the_usual_run_gets_todays_queues_save_and_cache() {
        // 42 GB with 1,000,000 transactions per save.
        let split = split(42 * GB, Some(1_000_000)).unwrap();
        assert_eq!(split.queues, CEILING);
        assert_eq!(split.save_txs, 1_000_000);
        assert_eq!(split.catch_up_txs, CATCH_UP_TXS);
        assert_eq!(split.address_cache, cache_before(42 * GB));

        // Through the memory the sync is given: the cache of before, and
        // every share within the limit.
        assert_eq!(split.address_cache, 12 * GB);
        let memory = Memory::new(42, None, Some(1_000_000)).unwrap();
        assert_eq!(memory.generation, ScriptCache::generation_for(12 * GB));
        let line = memory.to_string();
        assert!(
            line.starts_with(
                "address cache 9.9 GB, blocks in flight up to 10.9 GB, a save up to 1"
            ),
            "{line}"
        );
        assert!(memory.address_cache_bytes() <= 12 * GB);
        assert_eq!(memory.save_txs(), 1_000_000);
        assert_eq!(memory.queues, CEILING);
        let others = split.needed - split.save + memory.queues.total();
        assert!(others + memory.address_cache_bytes() + memory.save_bytes <= 42 * GB);

        // A stretch of 2 inputs and 20 outputs per transaction still saves
        // at the count entered.
        assert!(memory.save_bytes >= 1_000_000 * save_price(2, 20));
    }

    #[test]
    fn the_memory_given_never_exceeds_the_limit() {
        for gb in MIN_GB..=64 {
            let largest = largest_save(gb * GB);
            for save in [None, Some(1), Some(1_000_000), Some(largest)] {
                let memory = match Memory::new(gb, None, save) {
                    Ok(memory) => memory,
                    Err(MemoryError::SaveTooLarge { .. }) => continue,
                    Err(error) => panic!("{gb} GB: {error}"),
                };
                let split = split(gb * GB, save).unwrap();
                // The smallest cache in what the sync needs is the cache.
                let smallest = ScriptCache::bytes(ScriptCache::generation_for(0));
                // A save may take what the system is left.
                let used = split.needed - smallest - split.save
                    + memory.queues.total()
                    + memory.address_cache_bytes()
                    + memory.save_bytes;
                assert!(used <= gb * GB, "{gb} GB, save {save:?}: {used}");
            }
        }
    }

    /// The smallest limit whose queues get today's lengths.
    const USUAL_FROM_GB: u64 = 23;

    #[test]
    fn every_usual_limit_gets_todays_lengths() {
        // Below, the queues get less than today's lengths, by design.
        assert_ne!(
            split(USUAL_FROM_GB * GB - GB, None).unwrap().queues,
            CEILING
        );
        for gb in USUAL_FROM_GB..=512 {
            let split = split(gb * GB, None).unwrap();
            assert_eq!(split.queues, CEILING, "{gb} GB");
            assert_eq!(split.save_txs, SAVE_TXS, "{gb} GB");
            assert_eq!(
                Memory::new(gb, None, None).unwrap().generation,
                ScriptCache::generation_for((gb - BUFFERS_GB) * GB / 3),
                "{gb} GB: the cache of before"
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
        let needed = smallest_limit();
        assert!(needed < 700_000_000, "{needed}");
        assert!(needed <= MIN_GB * GB && needed > (MIN_GB - 1) * GB);
        let error = split(needed - 1, None).unwrap_err();
        assert_eq!((error.needed, error.limit), (needed, needed - 1));
        assert!(error.to_string().contains(", 1 more"), "{error}");
        let split = split(needed, None).unwrap();
        assert_eq!(split.queues.total(), 0);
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
    fn a_small_limit_is_shown_in_megabytes() {
        let line = Memory::new(MIN_GB, None, None).unwrap().to_string();
        assert!(
            line.starts_with("address cache ") && line.contains(" MB,"),
            "{line}"
        );
        assert!(!line.contains("0.0 GB"), "{line}");
    }

    #[test]
    fn targets_that_do_not_fit_are_refused() {
        let error = Memory::new(0, None, None).unwrap_err();
        assert_eq!(
            error,
            MemoryError::TooSmall {
                gb: 0,
                needed: smallest_limit()
            }
        );
        assert!(error.to_string().ends_with("so 1 GB or more"), "{error}");
        assert!(Memory::new(1, None, None).is_ok());
        assert!(Memory::new(4, None, None).is_ok());
        assert_eq!(
            Memory::new(42, Some(32 * GB + 5), None),
            Err(MemoryError::TooLarge {
                target: 42,
                machine: 32
            })
        );
    }
}
