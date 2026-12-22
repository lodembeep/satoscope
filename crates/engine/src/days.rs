//! The counts of each day and the miner tags (issue #59, step 5).
//!
//! [`Days::follow`] goes after every appended block. It counts the blocks
//! that no reorg can reach, one at a time from the logs, and writes a day
//! with [`Logs::append_day`] as soon as a block of a later day is one of
//! them. The next save commits it.
//!
//! Nothing of its own is kept on disk. After a restart it reads again the
//! blocks past the last day written.
//!
//! Readers ask [`bucket`] for a day, week, month or year, and
//! [`Snapshot::is_miner`] for a tag. Both stop at the last day written.

use std::collections::{HashMap, HashSet};

use codec::primitives::{AddrId, Height};
pub use codec::records::rollups::{Day, DayRollupValue, Level};
use codec::records::rollups::{bucket_is_complete, sum_by_id};
use codec::records::undo::UNDO_BLOCKS;
use logs::{DayRecord, LogError, Logs, Snapshot};

/// Bytes an address takes while its day is counted and written, about: its
/// place in the map, its row and its bytes in the frame.
const ADDRESS_BYTES: u64 = 64;

/// The day being counted.
struct Open {
    day: Day,
    rows: HashMap<AddrId, DayRollupValue>,
    miners: HashSet<AddrId>,
}

/// Counts the days of one writer's logs.
pub struct Days {
    /// The next block to count.
    next: u32,
    /// The hash of the block before it, if one was counted.
    last_hash: Option<[u8; 32]>,
    /// The day of that block, until it is written.
    open: Option<Open>,
    /// The most addresses a day has had.
    most: usize,
}

/// The first block after the last day written.
fn first_open(logs: &Logs) -> u32 {
    logs.rollup_mark().map_or(0, |mark| mark.height.0 + 1)
}

impl Days {
    /// Goes on from the last day written in `logs`.
    #[must_use]
    pub fn new(logs: &Logs) -> Self {
        Self {
            next: first_open(logs),
            last_hash: None,
            open: None,
            most: 0,
        }
    }

    /// Counts the blocks that have got out of reach of a reorg, and writes
    /// the days they close. Call it after every appended block. Each call
    /// then counts one block at most; the first one after a restart counts
    /// all those past the last day written.
    ///
    /// # Errors
    ///
    /// Returns an error if the logs cannot be read or written, or are
    /// damaged. Open the folder again then.
    pub fn follow(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        // Two reorgs with no block between them reach further than one, and
        // could take away a block that is counted and not written.
        if let Some(hash) = self.last_hash {
            let record = logs.block(Height(self.next - 1))?;
            if record.is_none_or(|record| record.hash != hash) {
                *self = Self {
                    most: self.most,
                    ..Self::new(logs)
                };
            }
        }

        // A block is out of reach once `UNDO_BLOCKS` blocks are above it.
        while u64::from(self.next) + u64::from(UNDO_BLOCKS) < u64::from(logs.blocks()) {
            self.count(logs)?;
        }

        Ok(())
    }

    /// Counts the next block, after writing the day before it if the block
    /// starts a new one.
    fn count(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        let height = Height(self.next);
        let (Some(record), Some(links)) = (logs.block(height)?, logs.links_block(height)?) else {
            return Err(LogError::NoBlock { height: height.0 });
        };
        let previous = match &self.open {
            Some(open) => Some(open.day),
            None => logs.rollup_mark().map(|mark| mark.day),
        };
        let day = Day::of_block(previous, record.header_time);

        if let Some(open) = self.open.as_ref().filter(|open| open.day < day) {
            let mut rows: Vec<_> = open.rows.iter().map(|(&id, &row)| (id, row)).collect();
            rows.sort_unstable_by_key(|row| row.0);
            let mut miners: Vec<_> = open.miners.iter().copied().collect();
            miners.sort_unstable();
            logs.append_day(&DayRecord {
                day: open.day,
                last_height: Height(height.0 - 1),
                rows,
                miners,
            })?;
            self.most = self.most.max(open.rows.len());
            self.open = None;
        }

        let open = self.open.get_or_insert_with(|| Open {
            day,
            rows: HashMap::new(),
            miners: HashSet::new(),
        });
        for (number, row) in links.iter().enumerate() {
            let coinbase = number == 0;
            // The inputs of a coinbase row are coins it made unspendable,
            // not ones it spent.
            if !coinbase {
                for entry in &row.inputs {
                    open.rows.entry(entry.addr_id).or_default().as_input += 1;
                }
            }
            for entry in &row.outputs {
                open.rows.entry(entry.addr_id).or_default().as_output += 1;
                if coinbase {
                    open.miners.insert(entry.addr_id);
                }
            }
        }
        self.next += 1;
        self.last_hash = Some(record.hash);

        Ok(())
    }

    /// The RAM counting takes, in bytes: for the open day, or for the
    /// largest day written so far if that is more.
    #[must_use]
    pub fn ram_bytes(&self) -> u64 {
        let open = self.open.as_ref().map_or(0, |open| open.rows.len());

        self.most.max(open) as u64 * ADDRESS_BYTES
    }
}

/// The counts of one bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket {
    /// Its first day.
    pub start: Day,

    /// The first day of the next bucket.
    pub next: Day,

    /// Each address with a count in the bucket and the sum of its days, by
    /// `addr_id`.
    pub rows: Vec<(AddrId, DayRollupValue)>,

    /// Whether every day of the bucket is written, or has no block.
    pub complete: bool,
}

/// Why a bucket cannot be given.
#[derive(Debug, thiserror::Error)]
pub enum BucketError {
    /// The logs failed. [`LogError::Reorged`] means: take a new snapshot.
    #[error(transparent)]
    Logs(#[from] LogError),

    /// A sum does not fit in a u32.
    #[error("a count of address {addr_id} does not fit in 32 bits")]
    Overflow {
        /// The address.
        addr_id: u32,
    },
}

/// Adds up the written days of the bucket of `level` that holds `day`.
///
/// # Errors
///
/// Returns [`BucketError::Logs`] if the logs cannot be read, are damaged or
/// had a reorg, and [`BucketError::Overflow`] if a sum is too large.
pub fn bucket(logs: &Snapshot, level: Level, day: Day) -> Result<Bucket, BucketError> {
    let (start, next) = (level.start(day), level.next(day));
    let mark = logs.rollup_mark();

    let mut rows = Vec::new();
    for record in logs.days(start..next) {
        rows.extend(record?.rows);
    }
    let rows = sum_by_id(rows).map_err(|addr_id| BucketError::Overflow { addr_id: addr_id.0 })?;

    // The block after the last day written ended that day, so no day before
    // its own can still get a block.
    let horizon = match mark {
        Some(mark) => logs
            .block(Height(mark.height.0 + 1))?
            .map(|record| Day::of_block(Some(mark.day), record.header_time)),
        None => None,
    };

    Ok(Bucket {
        start,
        next,
        rows,
        complete: bucket_is_complete(level, day, mark, horizon),
    })
}
