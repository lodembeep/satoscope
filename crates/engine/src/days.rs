//! The counts of each day, the miner tags and the links between addresses
//! (issue #59, step 5, and #25).
//!
//! [`Days::follow`] takes every appended block. It counts a block once no
//! reorg can reach it, and writes a day with
//! [`Logs::append_day_with_links`] as soon as a block of a later day is
//! counted. The next save commits it.
//!
//! The blocks still within reach of a reorg and those of the open day are
//! held in memory, as the ids each transaction names, so nothing is read
//! back while blocks come. Nothing of its own is kept on disk:
//! [`Days::open`] reads again the blocks past the last day written.
//!
//! The links of a day are written in slices of input addresses, each as
//! large as [`Days::set_slice_bytes`] allows, with one pass over the day's
//! blocks for each. A transaction with more than [`MAX_EDGE_PAIRS`] links
//! is only listed, and [`edges`] works its links out from its row.
//!
//! Readers ask [`bucket`] for the counts and [`edges`] for the links of a
//! day, week, month or year, and [`Snapshot::is_miner`] for a tag. All stop
//! at the last day written.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::edges::{DayEdges, MAX_EDGE_PAIRS, pairs};
use codec::records::links::{LinksEntry, LinksKey, LinksValue};
pub use codec::records::rollups::{Day, DayRollupValue, Level};
use codec::records::rollups::{bucket_is_complete, sum_by_id};
use codec::records::undo::UNDO_BLOCKS;
use logs::{DayLinks, DayRecord, LogError, Logs, Snapshot};

use crate::ram::{DAY_SLICE_MIN, LINK_BYTES};

/// Bytes an address takes while its day is counted and written, about: its
/// place in the map, its row and its bytes in the frame.
const ADDRESS_BYTES: u64 = 64;

/// What is needed of a block to count it.
struct Sides {
    header_time: u32,
    /// The inputs and outputs of each transaction.
    lens: Vec<(u32, u32)>,
    /// Their addresses, the inputs of a transaction before its outputs.
    ids: Vec<AddrId>,
}

impl Sides {
    fn new(header_time: u32, links: &[LinksValue]) -> Self {
        let count = |side: &[LinksEntry]| u32::try_from(side.len()).unwrap_or(u32::MAX);
        let lens: Vec<_> = links
            .iter()
            .map(|row| (count(&row.inputs), count(&row.outputs)))
            .collect();
        let mut ids = Vec::with_capacity(
            links
                .iter()
                .map(|row| row.inputs.len() + row.outputs.len())
                .sum(),
        );
        for row in links {
            ids.extend(
                row.inputs
                    .iter()
                    .chain(&row.outputs)
                    .map(|entry| entry.addr_id),
            );
        }

        Self {
            header_time,
            lens,
            ids,
        }
    }

    /// The inputs and outputs of each transaction.
    fn txs(&self) -> impl Iterator<Item = (&[AddrId], &[AddrId])> {
        let mut ids = self.ids.as_slice();

        self.lens.iter().map(move |&(inputs, outputs)| {
            let (inputs, rest) = ids.split_at(inputs as usize);
            let (outputs, rest) = rest.split_at(outputs as usize);
            ids = rest;
            (inputs, outputs)
        })
    }

    fn bytes(&self) -> u64 {
        (size_of::<Self>() + size_of_val(&*self.lens) + size_of_val(&*self.ids)) as u64
    }
}

/// The day being counted.
struct Open {
    day: Day,
    rows: HashMap<AddrId, DayRollupValue>,
    miners: HashSet<AddrId>,
    /// The height of its first block.
    first: u32,
    blocks: Vec<Sides>,
    /// Bytes of `blocks`.
    bytes: u64,
}

impl Open {
    fn ram_bytes(&self) -> u64 {
        self.rows.len() as u64 * ADDRESS_BYTES + self.bytes
    }

    fn add(&mut self, sides: Sides) {
        for (number, (inputs, outputs)) in sides.txs().enumerate() {
            let coinbase = number == 0;
            // The inputs of a coinbase row are coins it made unspendable,
            // not ones it spent.
            if !coinbase {
                for &addr_id in inputs {
                    self.rows.entry(addr_id).or_default().as_input += 1;
                }
            }
            for &addr_id in outputs {
                self.rows.entry(addr_id).or_default().as_output += 1;
                if coinbase {
                    self.miners.insert(addr_id);
                }
            }
        }
        self.bytes += sides.bytes();
        self.blocks.push(sides);
    }

    /// The day's links, a slice at a time, each of at most `max_pairs`
    /// links unless one input address has more.
    fn links(&self, max_pairs: usize) -> impl Iterator<Item = Result<DayLinks, LogError>> + '_ {
        // The first input address of the next slice.
        let mut from = Some(AddrId(0));
        let mut big = None;
        let mut row = LinksValue {
            inputs: Vec::new(),
            outputs: Vec::new(),
        };

        std::iter::from_fn(move || {
            if let Some(big) = big.take() {
                return Some(Ok(DayLinks::Big(big)));
            }
            let mut slice = DayEdges::new(MAX_EDGE_PAIRS, from?, max_pairs);
            for (height, block) in (self.first..).zip(&self.blocks) {
                for (tx_index, (inputs, outputs)) in (0..).zip(block.txs()) {
                    // Amounts make no difference to the links.
                    let entry = |&addr_id| LinksEntry { addr_id, amount: 0 };
                    row.inputs.clear();
                    row.inputs.extend(inputs.iter().map(entry));
                    row.outputs.clear();
                    row.outputs.extend(outputs.iter().map(entry));
                    let key = LinksKey {
                        height: Height(height),
                        tx_index: TxIndex(tx_index),
                    };
                    let Ok(added) = slice.add(&key, &row) else {
                        from = None;
                        return Some(Err(LogError::Full("transactions of one link in a day")));
                    };
                    slice = added;
                }
            }
            from = slice.end();
            // Only the first slice has them.
            if !slice.big.is_empty() {
                big = Some(
                    slice
                        .big
                        .iter()
                        .map(|key| (key.height, key.tx_index))
                        .collect(),
                );
            }

            Some(Ok(DayLinks::Edges(
                slice
                    .counts
                    .into_iter()
                    .map(|((from, to), count)| (from, to, count))
                    .collect(),
            )))
        })
    }
}

/// Counts the days of one writer's logs.
pub struct Days {
    /// The next block to count.
    next: u32,
    /// The blocks from `next` on.
    newest: VecDeque<Sides>,
    /// The day of the block before `next`, until it is written.
    open: Option<Open>,
    /// The most bytes a day has taken.
    most: u64,
    /// The most links in a slice of a day.
    slice_pairs: usize,
}

fn pairs_in(bytes: u64) -> usize {
    usize::try_from(bytes / LINK_BYTES)
        .unwrap_or(usize::MAX)
        .max(1)
}

impl Days {
    /// Reads the blocks of `logs` past the last day written, and writes the
    /// days they close.
    ///
    /// # Errors
    ///
    /// Returns an error if the logs cannot be read or written, or are
    /// damaged.
    pub fn open(logs: &mut Logs) -> Result<Self, LogError> {
        let mut days = Self {
            next: 0,
            newest: VecDeque::new(),
            open: None,
            most: 0,
            slice_pairs: pairs_in(DAY_SLICE_MIN),
        };
        days.load(logs)?;

        Ok(days)
    }

    /// The memory a slice of a day's links may take while the day is
    /// written: `Shares::day_slice`.
    pub fn set_slice_bytes(&mut self, bytes: u64) {
        self.slice_pairs = pairs_in(bytes);
    }

    /// Takes the block just appended to `logs`, counts the blocks that have
    /// got out of reach of a reorg, and writes the days they close. Call it
    /// after every appended block.
    ///
    /// # Errors
    ///
    /// Returns an error if a day cannot be written, or, after reorgs that
    /// took away a counted block, if the logs cannot be read. Open the
    /// folder again then.
    pub fn follow(
        &mut self,
        logs: &mut Logs,
        header_time: u32,
        links: &[LinksValue],
    ) -> Result<(), LogError> {
        let Some(height) = logs.blocks().checked_sub(1) else {
            return Ok(());
        };
        // Below the blocks held, a reorg has taken a counted block away:
        // two with no block between them reach further than one. Above
        // them, a block was not followed. Read again in both cases.
        let at = height
            .checked_sub(self.next)
            .map(|at| at as usize)
            .filter(|&at| at <= self.newest.len());
        let Some(at) = at else {
            return self.load(logs);
        };
        // Blocks at this height and above went with a reorg.
        self.newest.truncate(at);
        self.newest.push_back(Sides::new(header_time, links));

        self.settle(logs)
    }

    /// Starts again from the last day written.
    fn load(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        self.next = logs.rollup_mark().map_or(0, |mark| mark.height.0 + 1);
        self.newest.clear();
        self.open = None;

        for height in self.next..logs.blocks() {
            let height = Height(height);
            let (Some(record), Some(links)) = (logs.block(height)?, logs.links_block(height)?)
            else {
                return Err(LogError::NoBlock { height: height.0 });
            };
            self.newest
                .push_back(Sides::new(record.header_time, &links));
            self.settle(logs)?;
        }

        Ok(())
    }

    /// Counts the blocks held that are out of reach of a reorg: those with
    /// `UNDO_BLOCKS` blocks above them.
    fn settle(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        while u64::from(self.next) + u64::from(UNDO_BLOCKS) < u64::from(logs.blocks()) {
            let Some(sides) = self.newest.pop_front() else {
                break;
            };
            self.count(logs, sides)?;
        }

        Ok(())
    }

    /// Counts the next block, after writing the day before it if the block
    /// starts a new one.
    fn count(&mut self, logs: &mut Logs, sides: Sides) -> Result<(), LogError> {
        let previous = match &self.open {
            Some(open) => Some(open.day),
            None => logs.rollup_mark().map(|mark| mark.day),
        };
        let day = Day::of_block(previous, sides.header_time);

        if let Some(open) = self.open.as_ref().filter(|open| open.day < day) {
            let mut rows: Vec<_> = open.rows.iter().map(|(&id, &row)| (id, row)).collect();
            rows.sort_unstable_by_key(|row| row.0);
            let mut miners: Vec<_> = open.miners.iter().copied().collect();
            miners.sort_unstable();
            logs.append_day_with_links(
                &DayRecord {
                    day: open.day,
                    last_height: Height(self.next - 1),
                    rows,
                    miners,
                },
                open.links(self.slice_pairs),
            )?;
            self.most = self.most.max(open.ram_bytes());
            self.open = None;
        }

        let first = self.next;
        self.open
            .get_or_insert_with(|| Open {
                day,
                rows: HashMap::new(),
                miners: HashSet::new(),
                first,
                blocks: Vec::new(),
                bytes: 0,
            })
            .add(sides);
        self.next += 1;

        Ok(())
    }

    /// The RAM counting takes, in bytes: the open day, or the largest one
    /// so far if that was more, and the blocks a reorg can still reach. The
    /// slices written are not in it.
    #[must_use]
    pub fn ram_bytes(&self) -> u64 {
        let newest: u64 = self.newest.iter().map(Sides::bytes).sum();
        let open = self.open.as_ref().map_or(0, Open::ram_bytes);

        self.most.max(open) + newest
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

/// The links of one bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeBucket {
    /// Its first day.
    pub start: Day,

    /// The first day of the next bucket.
    pub next: Day,

    /// Each link with the number of transactions that made it, big ones
    /// included, by (from, to).
    pub rows: Vec<((AddrId, AddrId), u32)>,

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

/// Whether every day of the bucket that holds `day` is written, or has no
/// block.
fn is_complete(logs: &Snapshot, level: Level, day: Day) -> Result<bool, LogError> {
    let mark = logs.rollup_mark();
    // The block after the last day written ended that day, so no day before
    // its own can still get a block.
    let horizon = match mark {
        Some(mark) => logs
            .block(Height(mark.height.0 + 1))?
            .map(|record| Day::of_block(Some(mark.day), record.header_time)),
        None => None,
    };

    Ok(bucket_is_complete(level, day, mark, horizon))
}

/// Adds up the written days of the bucket of `level` that holds `day`.
///
/// # Errors
///
/// Returns [`BucketError::Logs`] if the logs cannot be read, are damaged or
/// had a reorg, and [`BucketError::Overflow`] if a sum is too large.
pub fn bucket(logs: &Snapshot, level: Level, day: Day) -> Result<Bucket, BucketError> {
    let (start, next) = (level.start(day), level.next(day));

    let mut rows = Vec::new();
    for record in logs.days(start..next) {
        rows.extend(record?.rows);
    }
    let rows = sum_by_id(rows).map_err(|addr_id| BucketError::Overflow { addr_id: addr_id.0 })?;

    Ok(Bucket {
        start,
        next,
        rows,
        complete: is_complete(logs, level, day)?,
    })
}

/// Adds up the links of the written days of the bucket of `level` that holds
/// `day`, those of its big transactions included.
///
/// # Errors
///
/// As [`bucket`].
pub fn edges(logs: &Snapshot, level: Level, day: Day) -> Result<EdgeBucket, BucketError> {
    let (start, next) = (level.start(day), level.next(day));

    let mut counts: BTreeMap<(AddrId, AddrId), u32> = BTreeMap::new();
    let mut add = |pair: (AddrId, AddrId), count: u32| {
        let sum = counts.entry(pair).or_default();
        *sum = sum
            .checked_add(count)
            .ok_or(BucketError::Overflow { addr_id: pair.0.0 })?;
        Ok::<_, BucketError>(())
    };
    for day in (start.0..next.0).map(Day) {
        for part in logs.day_links(day) {
            match part? {
                DayLinks::Edges(edges) => {
                    for (from, to, count) in edges {
                        add((from, to), count)?;
                    }
                }
                DayLinks::Big(big) => {
                    for (height, tx_index) in big {
                        let Some(row) = logs.links(height, tx_index)? else {
                            return Err(LogError::NoBlock { height: height.0 }.into());
                        };
                        for pair in pairs(&LinksKey { height, tx_index }, &row) {
                            add(pair, 1)?;
                        }
                    }
                }
            }
        }
    }

    Ok(EdgeBucket {
        start,
        next,
        rows: counts.into_iter().collect(),
        complete: is_complete(logs, level, day)?,
    })
}
