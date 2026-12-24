//! How much memory the sync is given.
//!
//! The limit entered is shared by the engine ([`engine::ram::split`]). What
//! is here decides first: which limits are refused and how many transactions
//! go in a save when none is entered ([`split`]).

use std::fmt;

use crate::script_cache::ScriptCache;

/// Memory the sync's own buffers take, in GB: blocks downloaded ahead,
/// the queues between the stages, the coins and rows of a batch.
pub const BUFFERS_GB: u64 = 6;

/// Smallest target, in GB: the least that holds what the sync needs,
/// [`smallest_limit`], about 0.66 GB, rounded up to a whole GB.
pub const MIN_GB: u64 = 1;

/// What the sync assumes without a target, in GB.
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

/// The memory the sync was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    /// The target, in bytes.
    target: u64,

    /// Transactions per save.
    save_txs: u64,
}

impl Default for Memory {
    fn default() -> Self {
        Self {
            target: DEFAULT_GB * GB,
            save_txs: SAVE_TXS,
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
            target: gb * GB,
            save_txs: shares.save_txs,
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
}

/// How a run into the engine shares the limit entered, for its first line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineMemory {
    /// The limit, in bytes.
    pub limit: u64,
    /// The engine's split of it.
    pub shares: engine::ram::Shares,
}

impl fmt::Display for EngineMemory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shares = &self.shares;
        write!(
            f,
            "Memory: {} GB in all, as a limit the engine shares out. address cache {}, blocks in \
             flight up to {}, coins and balances up to {}, history and addresses up to {}. What \
             a part does not use is left to the system's file cache.",
            self.limit / GB,
            Size(shares.address_cache),
            Size(SYNC_FLOOR + shares.queues.total()),
            Size(shares.coins),
            Size(shares.history + shares.addresses + shares.buffers)
        )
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

/// The sizes of blocks in memory and what follows from them have one copy,
/// the engine's, so that both splits of a RAM limit count the same.
pub use engine::ram::{DECODED, MAX_BLOCK, PREPARED, SYNC_FLOOR};

/// Bytes of memory a save is priced at per transaction, besides its inputs
/// and outputs. The three prices decide the refusals and the default number
/// of transactions per save. They were measured on 2026-12-23 on the index
/// the engine replaced, with a margin of 15 to 45 %.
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

/// The most each queue holds beyond [`SYNC_FLOOR`], from the lengths today:
/// 250 blocks ahead with chunks of up to 16 for a helper and the reader,
/// and 100 blocks being received; 64 blocks in each of two queues; a lookup batch
/// of 8; 24 blocks looked up ahead.
pub const CEILING: Queues = Queues {
    ahead: engine::ram::CEILING.ahead,
    downloaded: engine::ram::CEILING.downloaded,
    prepared: engine::ram::CEILING.prepared,
    looked_up: engine::ram::CEILING.looked_up,
};

/// Transactions per save when none is entered, at most.
pub const SAVE_TXS: u64 = 200_000;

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
    /// The address cache.
    pub address_cache: u64,
    /// Left to the system, which caches the database files in it.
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
    Ok(Split {
        needed,
        save_txs,
        save,
        queues,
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
    fn a_third_of_what_the_buffers_leave_goes_to_the_addresses() {
        let cache = split(42 * GB, None).unwrap().address_cache;
        assert_eq!(cache, 12 * GB);

        // A target as large as the one assumed without one gets a cache of
        // about 1.3 GB.
        let assumed = split(DEFAULT_GB * GB, None).unwrap().address_cache;
        assert!(assumed >= 13 * GB / 10, "{assumed}");
    }

    #[test]
    fn the_usual_run_gets_todays_queues_save_and_cache() {
        // 42 GB with 1,000,000 transactions per save.
        let split = split(42 * GB, Some(1_000_000)).unwrap();
        assert_eq!(split.queues, CEILING);
        assert_eq!(split.save_txs, 1_000_000);
        assert_eq!(split.address_cache, cache_before(42 * GB));

        assert_eq!(split.address_cache, 12 * GB);
        let memory = Memory::new(42, None, Some(1_000_000)).unwrap();
        assert_eq!(memory.save_txs(), 1_000_000);
        assert_eq!(memory.target_bytes(), 42 * GB);

        // A stretch of 2 inputs and 20 outputs per transaction still saves
        // at the count entered.
        assert!(split.save + split.system >= 1_000_000 * save_price(2, 20));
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
                split.address_cache,
                (gb - BUFFERS_GB) * GB / 3,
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
    fn a_small_size_is_shown_in_megabytes() {
        assert_eq!(Size(GB - 1_000_000).to_string(), "999 MB");
        assert_eq!(Size(GB + GB / 2).to_string(), "1.5 GB");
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
