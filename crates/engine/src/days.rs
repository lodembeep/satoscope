//! The counts of each day, the miner tags and the links between addresses
//! (issue #59, step 5, and #25).
//!
//! [`Days::follow`] takes every appended block. It counts a block once no
//! reorg can reach it, and closes a day as soon as a block of a later day is
//! counted.
//!
//! A closed day is written on a thread of its own, from memory, so blocks go
//! on being appended. Days that close while it writes wait in a queue, in
//! memory. A day is in the logs, whole, only once [`Days::follow`] or
//! [`Days::collect`] finds it done, and the save after that commits it. A
//! save never waits for it: one that begins before leaves it out, and after
//! a crash or a close the days not written are counted again from the
//! blocks. The blocks wait for the thread only while the days take more
//! memory than [`Days::set_room_bytes`] gave them.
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

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::edges::{DayEdges, MAX_EDGE_PAIRS, pairs};
use codec::records::links::{LinksEntry, LinksKey, LinksValue};
use codec::records::rollups::bucket_is_complete;
pub use codec::records::rollups::{Day, DayRollupValue, Level};
use codec::records::undo::UNDO_BLOCKS;
use logs::{DayLinks, DayWriter, LogError, Logs, Snapshot, WrittenDay};

use crate::pause::{Pause, Reason};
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
    /// What it takes: the room the map has made, not only what is in it.
    fn ram_bytes(&self) -> u64 {
        self.rows.capacity() as u64 * ADDRESS_BYTES + self.bytes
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

/// Writes a counted day: its links a slice at a time, then its rows and
/// miners.
fn write(mut writer: DayWriter, open: Open, max_pairs: usize) -> Result<WrittenDay, LogError> {
    for part in open.links(max_pairs) {
        match part? {
            // A slice is as large as the writer's limit allows. A reader's
            // may be much smaller, and it takes a frame at a time.
            DayLinks::Edges(edges) if edges.len() > EDGE_FRAME_LINKS => {
                for frame in edges.chunks(EDGE_FRAME_LINKS) {
                    writer.links(&DayLinks::Edges(frame.to_vec()))?;
                }
            }
            part => writer.links(&part)?,
        }
    }
    let Open { rows, miners, .. } = open;
    let mut rows: Vec<_> = rows.into_iter().collect();
    rows.sort_unstable_by_key(|row| row.0);
    let mut miners: Vec<_> = miners.into_iter().collect();
    miners.sort_unstable();

    writer.close(rows, miners)
}

/// The most links of one frame of a day's links.
const EDGE_FRAME_LINKS: usize = 65_536;

/// The thread that writes a day.
struct Writing {
    thread: JoinHandle<Result<WrittenDay, LogError>>,
    /// Bytes the day takes until the thread is done.
    bytes: u64,
}

/// The times the blocks waited for a day to be written.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DayWaits {
    /// The days took more memory than they had room for.
    pub ram: u64,

    /// How long was waited, [`Days::finish`] included.
    pub time: Duration,
}

/// Counts the days of one writer's logs.
pub struct Days {
    /// The next block to count.
    next: u32,
    /// The blocks from `next` on.
    newest: VecDeque<Sides>,
    /// The day of the block before `next`, until it is written.
    open: Option<Open>,
    /// The day being written, if one is.
    writing: Option<Writing>,
    /// The closed days that wait for it, oldest first, each with the height
    /// of its last block.
    queued: VecDeque<(Open, Height)>,
    /// The most bytes a day has taken.
    most: u64,
    /// The most addresses a day has had. The map of the next one starts
    /// with room for them, so that it does not grow while blocks wait.
    most_addresses: usize,
    /// The most links in a slice of a day.
    slice_pairs: usize,
    /// The most bytes the days may take while one is written.
    room: u64,
    waits: DayWaits,
    /// Told while the blocks wait for a day.
    pause: Pause,
    /// Set when what is counted no longer fits the logs, after an error:
    /// read them again before going on.
    stale: bool,
    /// The thread of the next day to be written starts once this is told.
    #[cfg(test)]
    gate: Option<std::sync::mpsc::Receiver<()>>,
    /// Told when a wait for that thread begins, so that a test can hold it
    /// until then.
    #[cfg(test)]
    on_wait: Option<std::sync::mpsc::Sender<()>>,
    /// Makes the next day to be written fail.
    #[cfg(test)]
    fail: bool,
}

impl Drop for Days {
    fn drop(&mut self) {
        // No thread writes to the folder after it is let go. The day is not
        // added, and is counted again from the blocks.
        if let Some(writing) = self.writing.take() {
            #[cfg(test)]
            self.tell_waiting();
            drop(writing.thread.join());
        }
    }
}

fn pairs_in(bytes: u64) -> usize {
    usize::try_from(bytes / LINK_BYTES)
        .unwrap_or(usize::MAX)
        .max(1)
}

impl Days {
    /// Reads the blocks of `logs` past the last day written, and writes the
    /// days they close. It waits for all but the last of them.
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
            writing: None,
            queued: VecDeque::new(),
            most: 0,
            most_addresses: 0,
            slice_pairs: pairs_in(DAY_SLICE_MIN),
            room: u64::MAX,
            waits: DayWaits::default(),
            pause: Pause::default(),
            stale: false,
            #[cfg(test)]
            gate: None,
            #[cfg(test)]
            on_wait: None,
            #[cfg(test)]
            fail: false,
        };
        days.load(logs)?;
        // No blocks have waited yet.
        days.waits = DayWaits::default();

        Ok(days)
    }

    /// The memory a slice of a day's links may take while the day is
    /// written: `Shares::day_slice`.
    pub fn set_slice_bytes(&mut self, bytes: u64) {
        self.slice_pairs = pairs_in(bytes);
    }

    /// The most memory the days may take, by [`Days::ram_bytes`], while one
    /// is being written. Past it, [`Days::follow`] waits for days to be
    /// written until they fit. Without a call, there is no limit.
    pub fn set_room_bytes(&mut self, bytes: u64) {
        self.room = bytes;
    }

    /// Has the waits for a day told to who reads `pause`.
    pub(crate) fn share_pause(&mut self, pause: &Pause) {
        self.pause = pause.clone();
    }

    /// The times the blocks have waited since the folder was opened.
    #[must_use]
    pub fn waits(&self) -> DayWaits {
        self.waits
    }

    #[cfg(test)]
    fn tell_waiting(&mut self) {
        if let Some(go) = self.on_wait.take() {
            let _ = go.send(());
        }
    }

    /// Adds the day being written to the logs if its thread is done, and
    /// starts the next one that waits. It does not wait. Call it before a
    /// save begins.
    ///
    /// # Errors
    ///
    /// As [`Days::finish`].
    pub fn collect(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        if self
            .writing
            .as_ref()
            .is_some_and(|writing| writing.thread.is_finished())
        {
            self.join(logs, Reason::Days)?;
        }

        self.write_next(logs)
    }

    /// Waits for every closed day to be written and adds them to the logs.
    /// Only for when all of them have to be there: a save does not wait. A
    /// day that a reorg has brought back within reach is left for later.
    ///
    /// # Errors
    ///
    /// Returns the error that kept a day from being written. Neither it nor
    /// the ones after it are in the logs then, and the next call of
    /// [`Days::follow`] counts them again.
    pub fn finish(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        self.write_next(logs)?;
        while self.writing.is_some() {
            self.join(logs, Reason::Days)?;
            self.write_next(logs)?;
        }

        Ok(())
    }

    /// Waits for the day being written, if one is, and adds it to the logs.
    /// `why` is told while it waits.
    fn join(&mut self, logs: &mut Logs, why: Reason) -> Result<(), LogError> {
        let Some(writing) = self.writing.take() else {
            return Ok(());
        };
        let paused = (!writing.thread.is_finished()).then(|| self.pause.begin(why));
        #[cfg(test)]
        self.tell_waiting();
        let start = Instant::now();
        let written = writing.thread.join().unwrap_or_else(|_| {
            Err(io::Error::other("the thread that writes a day stopped").into())
        });
        self.waits.time += start.elapsed();
        drop(paused);
        let added = written.and_then(|day| logs.finish_day(day));
        if added.is_err() {
            self.stale = true;
            // A later day must not be written without this one.
            self.queued.clear();
        }

        added
    }

    /// Takes the block just appended to `logs`, counts the blocks that have
    /// got out of reach of a reorg, and starts writing the days they close.
    /// Call it after every appended block.
    ///
    /// # Errors
    ///
    /// Returns an error if a day cannot be written, or, after reorgs that
    /// took away a counted block, if the logs cannot be read. The error of
    /// a day's thread can come from a later call than the one that started
    /// it. Nothing is counted wrong afterwards: the next call takes no
    /// block from its arguments, but reads them all again from the logs.
    pub fn follow(
        &mut self,
        logs: &mut Logs,
        header_time: u32,
        links: &[LinksValue],
    ) -> Result<(), LogError> {
        self.collect(logs)?;
        let Some(height) = logs.blocks().checked_sub(1) else {
            return Ok(());
        };
        // Below the blocks held, a reorg has taken a counted block away:
        // two with no block between them reach further than one. Above
        // them, a block was not followed. Read again in both cases.
        let at = height
            .checked_sub(self.next)
            .map(|at| at as usize)
            .filter(|&at| at <= self.newest.len() && !self.stale);
        let Some(at) = at else {
            return self.load(logs);
        };
        // Blocks at this height and above went with a reorg.
        self.newest.truncate(at);
        self.newest.push_back(Sides::new(header_time, links));
        self.settle(logs)?;

        // The memory is full: days are written until what is left fits.
        while self.ram_bytes() > self.room && self.make_room(logs)? {}

        Ok(())
    }

    /// Waits for the day being written, for the memory it holds, and starts
    /// the next one. Says whether there was one to wait for.
    pub(crate) fn make_room(&mut self, logs: &mut Logs) -> Result<bool, LogError> {
        if self.writing.is_none() {
            return Ok(false);
        }
        self.waits.ram += 1;
        self.join(logs, Reason::Memory)?;
        self.write_next(logs)?;

        Ok(true)
    }

    /// Starts again from the last day written.
    fn load(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        // The day being written first: what is read starts after it. One
        // that failed is read again here, as are those that waited.
        self.queued.clear();
        self.join(logs, Reason::Days)?;
        self.stale = true;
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
            // Read back one day at a time, however many are not written.
            while !self.queued.is_empty() && self.writing.is_some() {
                self.join(logs, Reason::Days)?;
                self.write_next(logs)?;
            }
        }
        self.stale = false;

        Ok(())
    }

    /// Counts the blocks held that are out of reach of a reorg: those with
    /// `UNDO_BLOCKS` blocks above them.
    fn settle(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        while u64::from(self.next) + u64::from(UNDO_BLOCKS) < u64::from(logs.blocks()) {
            let Some(sides) = self.newest.pop_front() else {
                break;
            };
            if let Err(error) = self.count(logs, sides) {
                // The block is in neither `newest` nor a day.
                self.stale = true;
                return Err(error);
            }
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

        if self.open.as_ref().is_some_and(|open| open.day < day) {
            self.close(logs)?;
        }

        let first = self.next;
        let addresses = self.most_addresses;
        self.open
            .get_or_insert_with(|| Open {
                day,
                rows: HashMap::with_capacity(addresses),
                miners: HashSet::new(),
                first,
                blocks: Vec::new(),
                bytes: 0,
            })
            .add(sides);
        self.next += 1;

        Ok(())
    }

    /// Queues the open day, whose last block is the one before `next`, and
    /// starts writing it if no day is being written.
    fn close(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        if let Some(mut open) = self.open.take() {
            self.most = self.most.max(open.ram_bytes());
            self.most_addresses = self.most_addresses.max(open.rows.len());
            // It may wait long, and a quiet day has the room of the busiest.
            open.rows.shrink_to_fit();
            open.miners.shrink_to_fit();
            self.queued.push_back((open, Height(self.next - 1)));
        }
        self.collect(logs)?;
        self.write_next(logs)
    }

    /// Starts the thread that writes the oldest day queued, if no day is
    /// being written. A day that closed out of a reorg's reach can be within
    /// it again once a reorg has shortened the chain: it waits until the
    /// chain has grown, and is read again if the reorg went into it.
    fn write_next(&mut self, logs: &mut Logs) -> Result<(), LogError> {
        let blocks = u64::from(logs.blocks());
        let out_of_reach = |last: Height| u64::from(last.0) + u64::from(UNDO_BLOCKS) + 1 < blocks;
        if self.writing.is_some()
            || !self
                .queued
                .front()
                .is_some_and(|&(_, last)| out_of_reach(last))
        {
            return Ok(());
        }
        let Some((open, last_height)) = self.queued.pop_front() else {
            return Ok(());
        };
        let writer = match logs.start_day(open.day, last_height) {
            Ok(writer) => writer,
            Err(error) => {
                self.stale = true;
                self.queued.clear();
                return Err(error);
            }
        };
        let bytes = open.ram_bytes();

        let max_pairs = self.slice_pairs;
        #[cfg(test)]
        let (gate, fail) = (self.gate.take(), std::mem::take(&mut self.fail));
        let thread = thread::Builder::new()
            .name("day".to_owned())
            .spawn(move || {
                #[cfg(test)]
                {
                    if let Some(gate) = gate {
                        // A test that never tells it fails, and does not hang.
                        let _ = gate.recv_timeout(Duration::from_secs(60));
                    }
                    if fail {
                        return Err(io::Error::other("made to fail").into());
                    }
                }
                write(writer, open, max_pairs)
            })?;
        self.writing = Some(Writing { thread, bytes });

        Ok(())
    }

    /// The RAM counting takes, in bytes: the day being written, those that
    /// wait for it, the open day, or the largest one so far if that was
    /// more, and the blocks a reorg can still reach. The slice being written
    /// is not in it.
    #[must_use]
    pub fn ram_bytes(&self) -> u64 {
        let newest: u64 = self.newest.iter().map(Sides::bytes).sum();
        let open = self.open.as_ref().map_or(0, Open::ram_bytes);

        let writing = self.writing.as_ref().map_or(0, |writing| writing.bytes);

        writing + self.queued_bytes() + self.most.max(open) + newest
    }

    /// The part of [`Days::ram_bytes`] that the queued days take.
    #[must_use]
    pub fn queued_bytes(&self) -> u64 {
        self.queued.iter().map(|(open, _)| open.ram_bytes()).sum()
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

/// The rows of one pass over a bucket: of the keys from `from` on, the
/// smallest `most`.
pub(crate) struct Smallest<K = AddrId, V = DayRollupValue> {
    /// Added up only now and then.
    rows: Vec<(K, V)>,
    most: usize,
    /// The first key of this pass, `None` in the first one.
    from: Option<K>,
    /// The smallest key left for a later pass.
    left: Option<K>,
    /// The length at which the rows are next added up.
    sum_at: usize,
    plus: fn(V, V) -> Option<V>,
}

/// The fewest rows worth adding up before the end of a pass.
const SUM_MIN: usize = 1 << 16;

impl<K: Copy + Ord, V: Copy> Smallest<K, V> {
    /// Whether a count of `key` is taken in this pass.
    pub(crate) fn wants(&self, key: K) -> bool {
        self.from.is_none_or(|from| key >= from) && self.left.is_none_or(|left| key < left)
    }

    /// Takes a count, if this pass wants it. An error is the key whose sum
    /// does not fit.
    pub(crate) fn add(&mut self, key: K, value: V) -> Result<(), K> {
        if !self.wants(key) {
            return Ok(());
        }
        if self.rows.len() == self.rows.capacity() {
            // Never past `sum_at`, as growing by itself would.
            let more = self.rows.len().max(16).min(self.sum_at - self.rows.len());
            self.rows.reserve_exact(more);
        }
        self.rows.push((key, value));
        if self.rows.len() >= self.sum_at {
            self.sum()?;
        }

        Ok(())
    }

    /// Adds up the rows of each key, and leaves all but the smallest `most`.
    fn sum(&mut self) -> Result<(), K> {
        self.rows.sort_unstable_by_key(|row| row.0);
        let plus = self.plus;
        let mut overflow = None;
        self.rows.dedup_by(|row, kept| {
            if row.0 != kept.0 {
                return false;
            }
            if let Some(sum) = plus(kept.1, row.1) {
                kept.1 = sum;
            } else {
                overflow = Some(kept.0);
            }
            true
        });
        if let Some(key) = overflow {
            return Err(key);
        }
        if let Some(&(key, _)) = self.rows.get(self.most) {
            self.left = Some(key);
            self.rows.truncate(self.most);
        }
        // Twice the keys held, so that sorting stays cheap, and never more
        // than twice `most` rows.
        self.sum_at = self
            .rows
            .len()
            .saturating_mul(2)
            .max(SUM_MIN)
            .min(self.most.saturating_mul(2));

        Ok(())
    }
}

/// Gives a pass every count of a bucket.
type Pass<'a, E, K, V> = Box<dyn FnMut(&mut Smallest<K, V>) -> Result<(), E> + 'a>;

/// The counts of one bucket by key, in key order, made in passes over its
/// days, so that a bucket of any size takes the same memory. Each pass reads
/// every day again and adds up the next keys it has room for. Beside that
/// room, it holds what one day is read by: its counts, or one frame of its
/// links.
///
/// The keys are addresses for the counts ([`rows`]), and links, as (from,
/// to), for [`edge_rows`].
///
/// It ends early only after giving an error: what came before is then a part
/// of the bucket, not an answer. A reorg between two passes is such an
/// error.
///
/// A pass over a large bucket is not cheap. Estimates, not measured: the
/// busiest year of the whole chain has some 250 to 350 million rows of
/// counts to read, 3 to 4 GB. With some 200 million ids in it, that year
/// takes 5 passes with 1 GB and about 50 with 100 MB. A year of links might
/// have around a billion distinct pairs, a guess, which is some 25 passes
/// with 1 GB. Up to block 100,000 a year is one pass. To do it in one pass
/// at any size, the logs would have to keep a day in small frames, and the
/// days be merged.
pub struct Rows<'a, E = BucketError, K = AddrId, V = DayRollupValue> {
    /// The first day of the bucket.
    pub start: Day,

    /// The first day of the next bucket.
    pub next: Day,

    /// Whether every day of the bucket is written, or has no block.
    pub complete: bool,

    pass: Pass<'a, E, K, V>,
    overflow: fn(K) -> E,
    held: Smallest<K, V>,
    /// Rows of `held` given out.
    at: usize,
    /// No pass is left to make.
    last: bool,
}

/// The links of one bucket, each with the number of transactions that made
/// it.
pub type EdgeRows<'a> = Rows<'a, BucketError, (AddrId, AddrId), u32>;

impl<'a, E, K: Copy + Ord, V: Copy> Rows<'a, E, K, V> {
    /// The rows `pass` gives, added up by `plus` with at most about `bytes`
    /// of memory, and never fewer than one key a pass.
    pub(crate) fn new(
        (start, next, complete): (Day, Day, bool),
        bytes: u64,
        plus: fn(V, V) -> Option<V>,
        overflow: fn(K) -> E,
        pass: impl FnMut(&mut Smallest<K, V>) -> Result<(), E> + 'a,
    ) -> Self {
        // Twice `most` rows are held at most.
        let row = 2 * size_of::<(K, V)>() as u64;
        let most = usize::try_from(bytes / row).unwrap_or(usize::MAX).max(1);

        Self {
            start,
            next,
            complete,
            pass: Box::new(pass),
            overflow,
            held: Smallest {
                rows: Vec::new(),
                most,
                from: None,
                left: None,
                sum_at: SUM_MIN.min(most.saturating_mul(2)),
                plus,
            },
            at: 0,
            last: false,
        }
    }
}

#[cfg(test)]
impl<E, K, V> Rows<'_, E, K, V> {
    /// The keys a pass has room for.
    pub(crate) fn most(&self) -> usize {
        self.held.most
    }
}

impl<E, K: Copy + Ord, V: Copy> Iterator for Rows<'_, E, K, V> {
    type Item = Result<(K, V), E>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(&row) = self.held.rows.get(self.at) {
                self.at += 1;
                return Some(Ok(row));
            }
            if self.last {
                return None;
            }
            if let Some(left) = self.held.left.take() {
                self.held.from = Some(left);
            }
            self.held.rows.clear();
            self.at = 0;
            let passed =
                (self.pass)(&mut self.held).and_then(|()| self.held.sum().map_err(self.overflow));
            if let Err(error) = passed {
                self.held.rows.clear();
                self.last = true;
                return Some(Err(error));
            }
            self.last = self.held.left.is_none();
        }
    }
}

/// The sum of two counts of an address, if it fits.
pub(crate) fn add_counts(a: DayRollupValue, b: DayRollupValue) -> Option<DayRollupValue> {
    Some(DayRollupValue {
        as_input: a.as_input.checked_add(b.as_input)?,
        as_output: a.as_output.checked_add(b.as_output)?,
    })
}

fn overflow(addr_id: AddrId) -> BucketError {
    BucketError::Overflow { addr_id: addr_id.0 }
}

/// The counts of [`bucket`] a few at a time, with at most about `bytes` of
/// memory beside one day.
///
/// # Errors
///
/// Returns [`BucketError::Logs`] if the logs cannot be read, are damaged or
/// had a reorg. What the iterator returns can fail the same way, and with
/// [`BucketError::Overflow`] if a sum is too large.
pub fn rows(logs: &Snapshot, level: Level, day: Day, bytes: u64) -> Result<Rows<'_>, BucketError> {
    let (start, next) = (level.start(day), level.next(day));
    let complete = is_complete(logs, level, day)?;

    Ok(Rows::new(
        (start, next, complete),
        bytes,
        add_counts,
        overflow,
        move |held| {
            for record in logs.days(start..next) {
                for (id, value) in record?.rows {
                    held.add(id, value).map_err(overflow)?;
                }
            }
            Ok(())
        },
    ))
}

/// Adds up the written days of the bucket of `level` that holds `day`, all
/// at once: [`rows`] is for a bucket too large for that.
///
/// # Errors
///
/// Returns [`BucketError::Logs`] if the logs cannot be read, are damaged or
/// had a reorg, and [`BucketError::Overflow`] if a sum is too large.
pub fn bucket(logs: &Snapshot, level: Level, day: Day) -> Result<Bucket, BucketError> {
    let mut found = rows(logs, level, day, u64::MAX)?;
    let all = found.by_ref().collect::<Result<_, _>>()?;

    Ok(Bucket {
        start: found.start,
        next: found.next,
        rows: all,
        complete: found.complete,
    })
}

/// The links of [`edges`] a few at a time, in passes, with at most about
/// `bytes` of memory beside one frame of a day's links ([`Rows`] has what
/// that costs). The links of a transaction with too many to count are worked
/// out from its row again in each pass.
///
/// # Errors
///
/// Returns [`BucketError::Logs`] if the logs cannot be read, are damaged or
/// had a reorg. What the iterator returns can fail the same way, and with
/// [`BucketError::Overflow`] if a sum is too large.
pub fn edge_rows(
    logs: &Snapshot,
    level: Level,
    day: Day,
    bytes: u64,
) -> Result<EdgeRows<'_>, BucketError> {
    let (start, next) = (level.start(day), level.next(day));
    let complete = is_complete(logs, level, day)?;

    Ok(Rows::new(
        (start, next, complete),
        bytes,
        u32::checked_add,
        edge_overflow,
        move |held| {
            for day in (start.0..next.0).map(Day) {
                for part in logs.day_links(day) {
                    match part? {
                        DayLinks::Edges(edges) => {
                            for (from, to, count) in edges {
                                held.add((from, to), count).map_err(edge_overflow)?;
                            }
                        }
                        DayLinks::Big(big) => {
                            for (height, tx_index) in big {
                                let Some(row) = logs.links(height, tx_index)? else {
                                    return Err(LogError::NoBlock { height: height.0 }.into());
                                };
                                for pair in pairs(&LinksKey { height, tx_index }, &row) {
                                    held.add(pair, 1).map_err(edge_overflow)?;
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        },
    ))
}

fn edge_overflow((from, _): (AddrId, AddrId)) -> BucketError {
    overflow(from)
}

/// Adds up the links of the written days of the bucket of `level` that holds
/// `day`, those of its big transactions included.
///
/// # Errors
///
/// As [`bucket`].
pub fn edges(logs: &Snapshot, level: Level, day: Day) -> Result<EdgeBucket, BucketError> {
    let mut found = edge_rows(logs, level, day, u64::MAX)?;
    let all = found.by_ref().collect::<Result<_, _>>()?;

    Ok(EdgeBucket {
        start: found.start,
        next: found.next,
        rows: all,
        complete: found.complete,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::mpsc::{Sender, channel};

    use super::*;

    /// Holds the thread of the next day written until it is told to go.
    fn hold(days: &mut Days) -> Sender<()> {
        let (go, gate) = channel();
        days.gate = Some(gate);

        go
    }

    /// Waits for the thread of the day being written to be done.
    fn done(days: &Days) {
        while !days.writing.as_ref().unwrap().thread.is_finished() {
            thread::sleep(Duration::from_millis(1));
        }
    }

    /// How many coinbases day `day` counts: one for each of its blocks.
    fn counted(logs: &Snapshot, day: u32) -> u32 {
        logs.day(Day(day)).unwrap().unwrap().rows[0].1.as_output
    }

    fn open(dir: &Path) -> (Logs, Days) {
        let mut logs = match Logs::create(dir) {
            Err(LogError::AlreadyExists(_)) => Logs::open(dir).unwrap(),
            created => created.unwrap(),
        };
        let days = Days::open(&mut logs).unwrap();

        (logs, days)
    }

    /// Appends a block of `day` and lets the days follow.
    fn mine(logs: &mut Logs, days: &mut Days, day: u32) -> Result<(), LogError> {
        let height = logs.blocks();
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&height.to_be_bytes());
        let links = [LinksValue {
            inputs: Vec::new(),
            outputs: vec![LinksEntry {
                addr_id: AddrId(day),
                amount: 1,
            }],
        }];
        logs.append(logs::Block {
            hash,
            header_time: day * 86_400,
            bits: 0,
            links: &links,
            sources: &[Vec::new()],
            new_addresses: &[],
            created: &[],
            spent: &[],
        })?;
        days.follow(logs, day * 86_400, &links)
    }

    /// Appends a block of day 10 and 101 of day 11: day 10 is closed, and
    /// being written.
    fn close_a_day(logs: &mut Logs, days: &mut Days) {
        mine(logs, days, 10).unwrap();
        for _ in 0..101 {
            mine(logs, days, 11).unwrap();
        }
    }

    fn save(logs: &mut Logs) {
        let done = logs.start_commit().unwrap().run(&[]).unwrap();
        logs.finish_commit(done).unwrap();
    }

    fn written(logs: &Snapshot, day: u32) -> bool {
        logs.day(Day(day)).unwrap().is_some()
    }

    #[test]
    fn blocks_and_saves_go_on_while_a_day_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        let go = hold(&mut days);
        close_a_day(&mut logs, &mut days);
        for _ in 0..5 {
            mine(&mut logs, &mut days, 11).unwrap();
        }
        days.collect(&mut logs).unwrap();
        save(&mut logs);
        // Not half of it, in the logs or in what was saved.
        assert!(!written(&logs, 10) && !written(&logs.snapshot(), 10));
        assert!(!logs.is_miner(AddrId(10)));
        assert!(logs.day_links(Day(10)).next().is_none());

        // Once it is done, the next look puts it in.
        go.send(()).unwrap();
        done(&days);
        days.collect(&mut logs).unwrap();
        assert!(written(&logs, 10) && logs.is_miner(AddrId(10)));
        assert!(!written(&logs.snapshot(), 10));
        save(&mut logs);
        assert!(written(&logs.snapshot(), 10));
        assert_eq!(days.waits().ram, 0);
    }

    #[test]
    fn a_reorg_while_a_day_is_written_cannot_cut_into_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        let go = hold(&mut days);
        mine(&mut logs, &mut days, 10).unwrap();
        mine(&mut logs, &mut days, 10).unwrap();
        for _ in 0..101 {
            mine(&mut logs, &mut days, 11).unwrap();
        }
        // Block 1 is the last of the day being written. A first reorg
        // brings the tip near it, and a second would take it.
        logs.cut_to(Height(2), &[]).unwrap();
        assert!(matches!(
            logs.cut_to(Height(0), &[]),
            Err(LogError::BelowDays { mark: 1, .. })
        ));
        // A counted block of the open day went: it is read again, after the
        // day being written is in.
        go.send(()).unwrap();
        for _ in 0..101 {
            mine(&mut logs, &mut days, 12).unwrap();
        }
        days.finish(&mut logs).unwrap();
        assert!(written(&logs, 10) && written(&logs, 11));
        assert_eq!(counted(&logs, 11), 1);
    }

    #[test]
    fn closing_while_a_day_is_written_waits_and_counts_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        let go = hold(&mut days);
        close_a_day(&mut logs, &mut days);
        save(&mut logs);
        drop(logs);
        // The thread still holds the folder.
        assert!(matches!(Logs::open(dir.path()), Err(LogError::InUse(_))));
        // It is told only by the wait itself, and the folder is free only
        // once it has ended.
        days.on_wait = Some(go);
        drop(days);

        // What was not written in time is written again from the blocks.
        let (mut logs, mut days) = open(dir.path());
        assert!(!written(&logs, 10));
        days.finish(&mut logs).unwrap();
        assert!(written(&logs, 10));
    }

    /// Appends the blocks that close days 11 to 13 after day 10.
    fn close_more_days(logs: &mut Logs, days: &mut Days) {
        for day in [12, 13, 14] {
            for _ in 0..101 {
                mine(logs, days, day).unwrap();
            }
        }
    }

    #[test]
    fn days_that_close_while_one_is_written_wait_in_a_queue() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        let go = hold(&mut days);
        close_a_day(&mut logs, &mut days);
        // No block waits, however many days close.
        close_more_days(&mut logs, &mut days);
        assert_eq!(days.queued.len(), 3);
        assert!(days.queued_bytes() > 0);
        assert_eq!(days.waits(), DayWaits::default());
        assert!(!written(&logs, 10) && !written(&logs, 11));

        go.send(()).unwrap();
        days.finish(&mut logs).unwrap();
        assert!(days.queued.is_empty());
        let counts = [10, 11, 12, 13].map(|day| counted(&logs, day));
        assert_eq!(counts, [1, 101, 101, 101]);
    }

    #[test]
    fn a_quiet_day_in_the_queue_keeps_no_room_of_a_busy_one() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        // As after a day of 200,000 addresses.
        days.most_addresses = 200_000;
        let go = hold(&mut days);
        close_a_day(&mut logs, &mut days);
        for day in 12..15 {
            for _ in 0..101 {
                mine(&mut logs, &mut days, day).unwrap();
            }
        }
        assert!(!days.queued.is_empty());
        for (open, _) in &days.queued {
            assert!(open.ram_bytes() < 100_000, "{}", open.ram_bytes());
        }
        go.send(()).unwrap();
        days.finish(&mut logs).unwrap();
    }

    #[test]
    fn a_queued_day_that_a_reorg_nears_waits_until_the_chain_grows() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        let go = hold(&mut days);
        close_a_day(&mut logs, &mut days);
        for _ in 0..101 {
            mine(&mut logs, &mut days, 12).unwrap();
        }
        assert_eq!(days.queued.len(), 1);
        // The reorg leaves day 11 whole, but near the tip.
        logs.cut_to(Height(110), &[]).unwrap();
        go.send(()).unwrap();
        days.finish(&mut logs).unwrap();
        assert!(written(&logs, 10) && !written(&logs, 11));
        assert_eq!(days.queued.len(), 1);

        for _ in 0..101 {
            mine(&mut logs, &mut days, 12).unwrap();
        }
        days.finish(&mut logs).unwrap();
        assert_eq!(counted(&logs, 11), 101);
    }

    #[test]
    fn days_queued_at_a_stop_are_written_after_the_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        let go = hold(&mut days);
        close_a_day(&mut logs, &mut days);
        close_more_days(&mut logs, &mut days);
        assert_eq!(days.queued.len(), 3);
        // Everything is saved while four days are not written.
        save(&mut logs);
        drop(logs);
        days.on_wait = Some(go);
        drop(days);

        let (mut logs, mut days) = open(dir.path());
        assert!(days.queued.is_empty());
        days.finish(&mut logs).unwrap();
        let counts = [10, 11, 12, 13].map(|day| counted(&logs, day));
        assert_eq!(counts, [1, 101, 101, 101]);
    }

    #[test]
    fn days_that_take_more_than_their_room_are_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        days.set_room_bytes(0);
        close_a_day(&mut logs, &mut days);
        assert_eq!(days.waits().ram, 1);
        assert!(written(&logs, 10));
    }

    #[test]
    fn a_day_that_fails_is_told_by_a_later_block_and_nothing_shifts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        days.fail = true;
        close_a_day(&mut logs, &mut days);
        done(&days);
        // The call that finds out takes a block, and fails.
        assert!(matches!(
            mine(&mut logs, &mut days, 11),
            Err(LogError::Io(_))
        ));
        assert!(!written(&logs, 10));
        save(&mut logs);

        // The same block again, as a caller might: the arguments are not
        // counted a second time.
        let links = logs
            .links_block(Height(logs.blocks() - 1))
            .unwrap()
            .unwrap();
        days.follow(&mut logs, 11 * 86_400, &links).unwrap();
        for _ in 0..101 {
            mine(&mut logs, &mut days, 12).unwrap();
        }
        days.finish(&mut logs).unwrap();
        assert_eq!((counted(&logs, 10), counted(&logs, 11)), (1, 102));
    }

    #[test]
    fn a_day_that_fails_while_the_next_one_waits_for_it_shifts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        days.fail = true;
        let go = hold(&mut days);
        close_a_day(&mut logs, &mut days);
        for _ in 0..101 {
            mine(&mut logs, &mut days, 12).unwrap();
        }
        assert_eq!(days.queued.len(), 1);
        // Day 10 fails with day 11 in the queue: neither is written, and no
        // block is lost.
        go.send(()).unwrap();
        done(&days);
        assert!(mine(&mut logs, &mut days, 12).is_err());
        assert!(days.queued.is_empty());
        for _ in 0..101 {
            mine(&mut logs, &mut days, 13).unwrap();
        }
        days.finish(&mut logs).unwrap();
        assert_eq!([10, 11, 12].map(|day| counted(&logs, day)), [1, 101, 102]);
    }

    /// Appends a block of `day` that pays `ids`.
    fn pay(logs: &mut Logs, days: &mut Days, day: u32, ids: &[u32]) {
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&logs.blocks().to_be_bytes());
        let outputs = ids.iter().map(|&id| LinksEntry {
            addr_id: AddrId(id),
            amount: 1,
        });
        let links = [LinksValue {
            inputs: Vec::new(),
            outputs: outputs.collect(),
        }];
        logs.append(logs::Block {
            hash,
            header_time: day * 86_400,
            bits: 0,
            links: &links,
            sources: &[Vec::new()],
            new_addresses: &[],
            created: &[],
            spent: &[],
        })
        .unwrap();
        days.follow(logs, day * 86_400, &links).unwrap();
    }

    /// Three written days of one month, saved.
    fn three_days(dir: &Path) -> Logs {
        let (mut logs, mut days) = open(dir);
        pay(&mut logs, &mut days, 10, &[1, 2, 3, 4, 5]);
        pay(&mut logs, &mut days, 11, &[3, 4]);
        pay(&mut logs, &mut days, 12, &[1, 3, 5]);
        for _ in 0..101 {
            pay(&mut logs, &mut days, 13, &[9]);
        }
        days.finish(&mut logs).unwrap();
        save(&mut logs);

        logs
    }

    /// The bytes that give a pass room for `ids`.
    fn room(ids: u64) -> u64 {
        ids * 2 * size_of::<(AddrId, DayRollupValue)>() as u64
    }

    #[test]
    fn a_bucket_read_in_passes_is_the_same_rows_in_the_same_order() {
        let dir = tempfile::tempdir().unwrap();
        let logs = three_days(dir.path()).snapshot();
        let whole = bucket(&logs, Level::Month, Day(10)).unwrap();
        let counts: Vec<_> = whole
            .rows
            .iter()
            .map(|(id, value)| (id.0, value.as_output))
            .collect();
        assert_eq!(counts, [(1, 2), (2, 1), (3, 3), (4, 2), (5, 2)]);

        // With room for 2, id 3 is the first left out of the first pass.
        for ids in 0..=6 {
            let found = rows(&logs, Level::Month, Day(10), room(ids)).unwrap();
            assert_eq!(
                (found.start, found.next, found.complete),
                (whole.start, whole.next, whole.complete)
            );
            let found: Vec<_> = found.map(Result::unwrap).collect();
            assert_eq!(found, whole.rows, "room for {ids}");
        }
    }

    #[test]
    fn a_reorg_between_two_passes_is_an_error_and_not_a_shorter_answer() {
        let dir = tempfile::tempdir().unwrap();
        let mut logs = three_days(dir.path());
        let snapshot = logs.snapshot();
        let mut found = rows(&snapshot, Level::Month, Day(10), room(1)).unwrap();
        assert_eq!(found.next().unwrap().unwrap().0, AddrId(1));

        logs.cut_to(Height(logs.blocks() - 2), &[]).unwrap();
        assert!(matches!(
            found.next(),
            Some(Err(BucketError::Logs(LogError::Reorged)))
        ));
        assert!(found.next().is_none());
    }

    #[test]
    fn a_sum_past_32_bits_is_told_wherever_it_is_added_up() {
        let big = DayRollupValue {
            as_input: u32::MAX,
            as_output: 0,
        };
        // Added up in the middle of a pass, and at its end.
        for ids in [1, 8] {
            let head = (Day(0), Day(1), true);
            let mut found = Rows::new(head, room(ids), add_counts, overflow, |held| {
                held.add(AddrId(7), big).map_err(overflow)?;
                held.add(AddrId(7), big).map_err(overflow)
            });
            assert!(matches!(
                found.next(),
                Some(Err(BucketError::Overflow { addr_id: 7 }))
            ));
            assert!(found.next().is_none());
        }
    }

    #[test]
    fn links_written_in_one_large_frame_read_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let (mut logs, mut days) = open(dir.path());
        for _ in 0..102 {
            pay(&mut logs, &mut days, 0, &[1]);
        }
        // As before the frames had a largest size: one for the whole slice.
        let links: Vec<_> = (0..70_000)
            .map(|i| (AddrId(i / 100), AddrId(1_000 + i % 100), 1 + i % 3))
            .collect();
        assert!(links.len() > EDGE_FRAME_LINKS);
        let mut writer = logs.start_day(Day(0), Height(0)).unwrap();
        writer.links(&DayLinks::Edges(links.clone())).unwrap();
        let written = writer.close(Vec::new(), Vec::new()).unwrap();
        logs.finish_day(written).unwrap();
        save(&mut logs);

        let snapshot = logs.snapshot();
        assert!(snapshot.largest_day().unwrap() >= 12 * 70_000);
        let room = 1_000 * 2 * size_of::<((AddrId, AddrId), u32)>() as u64;
        let found = edge_rows(&snapshot, Level::Day, Day(0), room).unwrap();
        let found: Vec<_> = found
            .map(Result::unwrap)
            .map(|((from, to), count)| (from, to, count))
            .collect();
        assert_eq!(found, links);
    }
}
