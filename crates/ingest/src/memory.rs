//! How much memory the sync is given, and how it is shared.
//!
//! The amount is a target for satoscope as a whole, not a hard limit. The
//! sync's own buffers take about [`BUFFERS_GB`]. Of what is left, a third
//! goes to the address cache, which is reserved up front, and the rest is
//! left to the system, which caches the database files in it. That cache
//! belongs to the system, which may give it more or less.

use std::fmt;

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
}

impl Default for Memory {
    /// Without a target: an address cache of about 1.2 GB.
    fn default() -> Self {
        Self {
            generation: ScriptCache::generation_for(13 * GB / 10),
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
        })
    }

    /// Bytes the address cache takes once full.
    #[must_use]
    pub fn address_cache_bytes(&self) -> u64 {
        ScriptCache::bytes(self.generation)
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
