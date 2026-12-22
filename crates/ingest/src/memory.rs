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
        }
    }
}

impl Memory {
    /// Shares a target of `gb` GB, on a machine with `machine` bytes of
    /// memory if that is known.
    ///
    /// # Errors
    ///
    /// Returns an error if the target is under [`MIN_GB`] or over the
    /// machine's memory.
    pub fn new(gb: u64, machine: Option<u64>) -> Result<Self, MemoryError> {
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

        Ok(Self {
            generation: ScriptCache::generation_for((gb - BUFFERS_GB) * GB / 3),
            edge_slice_pairs: edge_slice_pairs(gb * GB),
            edge_bound: MAX_EDGE_PAIRS,
            target: gb * GB,
        })
    }

    /// The whole target, in bytes, or [`MIN_GB`] without one. A job that
    /// runs once the caches are freed, such as the clusters, may use it.
    #[must_use]
    pub fn target_bytes(&self) -> u64 {
        self.target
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
        let memory = Memory::new(42, Some(64 * GB)).unwrap();
        assert!(memory.address_cache_bytes() <= 12 * GB);
        assert!(memory.address_cache_bytes() > 6 * GB);

        let smallest = Memory::new(MIN_GB, None).unwrap();
        assert!(smallest.address_cache_bytes() >= Memory::default().address_cache_bytes());
    }

    #[test]
    fn targets_that_do_not_fit_are_refused() {
        assert_eq!(Memory::new(4, None), Err(MemoryError::TooSmall(4)));
        assert_eq!(
            Memory::new(42, Some(32 * GB + 5)),
            Err(MemoryError::TooLarge {
                target: 42,
                machine: 32
            })
        );
    }
}
