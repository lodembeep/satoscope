#![deny(missing_docs)]

//! The storage engine (issue #59), which joins the logs, the coins and the
//! sorted tables into the one thing the sync writes and readers ask.
//!
//! So far it holds blocks, links, addresses, their history and the unspent
//! coins. Days, reorgs and readers follow.
//!
//! The files hold the blocks that no reorg can reach: all but the newest
//! 101. A save runs on a thread of its own, and so does a merge, while
//! blocks go on being appended. The blocks wait only when a buffer is full
//! and the save before it is not done, when merges hold memory that the next
//! save needs, or, as a last resort, when the tables have as many files as
//! the open file limit allows and merges have to bring them down. [`Engine::waits`] counts which,
//! and [`Engine::pause`] tells another thread while it happens.
//! When the disk runs low, fewer merges run at once, and if not even one
//! fits, what is appended is saved and no more is taken.

mod background;
mod folder;
mod grouping;
mod lookahead;
mod pause;
mod reader;
mod tables;
mod unspent;

pub mod clusters;
pub mod days;
pub mod ram;
pub use folder::is_engine_folder;
pub use grouping::Listed;
pub use lookahead::Lookahead;
pub use pause::{Pause, Reason};
pub use reader::Reader;

use days::{DayWaits, Days};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub use codec::primitives::{AddrId, Height, TxIndex};
pub use codec::records::links::LinksKey;
use codec::records::links::LinksValue;
pub use codec::records::sources::Source;
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::records::undo::UNDO_BLOCKS;
pub use codec::records::utxo::{UtxoKey, UtxoValue};
pub use logs::{Block, BlockRecord};
use logs::{Coins, LogError, Logs};

use background::{Job, Merger, Saving};
use clusters::{Built, GroupsError};
use grouping::Grouping;
use tables::Tables;
use unspent::{COINS, Unspent};

/// The open files a full index needs at most, rounded up.
const OPEN_FILES: u64 = 2048;

/// Free disk space kept beyond what a save and a merge write.
const DISK_MARGIN: u64 = 256 << 20;

/// Bytes a saved row takes, about: history, coins, balances and spends.
const HISTORY_ROW: u64 = 20;
const COIN_ROW: u64 = 56;
const BALANCE_ROW: u64 = 12;
const SPEND_ROW: u64 = 24;

/// Errors of the engine.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The logs failed. [`LogError::InUse`] means another writer has the
    /// folder.
    #[error(transparent)]
    Logs(#[from] LogError),

    /// A table failed.
    #[error(transparent)]
    Tables(#[from] sorted::Error),

    /// The unspent coins failed, or a block's coins do not fit them.
    #[error(transparent)]
    Coins(#[from] coins::Error),

    /// The RAM limit is too small.
    #[error(transparent)]
    Ram(#[from] ram::TooLittle),

    /// The grouping of addresses failed, or has too little memory. The
    /// engine takes blocks all the same.
    #[error(transparent)]
    Grouping(#[from] GroupsError),

    /// The folder has something in it, and the engine did not make it.
    /// Nothing in it was changed.
    #[error(
        "{} is not a folder of the engine and is not empty: give a new or an empty one. \
         Nothing in it was changed",
        .0.display()
    )]
    NotEngineFolder(PathBuf),

    /// The process may not open enough files.
    #[error(
        "the open file limit is {limit}, {needed} are needed and it could not be raised: the hard \
         limit, see ulimit -Hn, has to be {needed} or more"
    )]
    OpenFiles {
        /// The limit of the process.
        limit: u64,
        /// The least that works.
        needed: u64,
    },

    /// The disk is too full to go on. What was appended is saved.
    #[error("{free} bytes are free on the disk, and {needed} are needed to go on")]
    DiskLow {
        /// What is free.
        free: u64,
        /// What has to be.
        needed: u64,
    },

    /// The free space of the disk could not be read.
    #[error("free disk space: {0}")]
    Disk(#[from] std::io::Error),

    /// A save or a merge thread stopped without a result.
    #[error("a save or merge thread stopped without a result")]
    Stopped,

    /// The logs lack a block they say they have.
    #[error("the logs lack block {0}")]
    Missing(u32),

    /// A block's sources are not the coins it spends, one row per
    /// transaction.
    #[error("block {height} names other sources than the coins it spends")]
    Sources {
        /// The block.
        height: u32,
    },

    /// A row of the spends table does not decode.
    #[error("spends table: {0}")]
    Spend(codec::error::CodecError),

    /// A block spends more than an address holds.
    #[error("block {height} takes more from address {addr_id} than it holds")]
    Balance {
        /// The block.
        height: u32,
        /// The address.
        addr_id: u32,
    },

    /// An address already has a row at or after the one a block would add.
    #[error("address {addr_id} already has a row of block {height} or later")]
    OldRow {
        /// The block.
        height: u32,
        /// The address.
        addr_id: u32,
    },

    /// A block's links name an address that has no id.
    #[error("block {height} names address {addr_id}, which has no id")]
    UnknownAddress {
        /// The block.
        height: u32,
        /// The id.
        addr_id: u32,
    },

    /// No `addr_id` is left.
    #[error("no addr_id is left")]
    AddrIdsFull,

    /// A reorg asked for blocks that a save has, or is about to have.
    #[error(
        "cannot go back to block {last}: the blocks below {floor} are settled, so no reorg can \
         remove them"
    )]
    Settled {
        /// The block asked for as the last.
        last: u32,
        /// The first block that can still be removed.
        floor: u32,
    },

    /// An earlier write failed. Open the folder again.
    #[error("an earlier write failed: open the folder again")]
    Failed,
}

/// The number of addresses after `new` more than `count`. `u32::MAX` is
/// never an `addr_id`: the tables mark a delete with it.
fn after(count: u32, new: usize) -> Result<u32, Error> {
    u32::try_from(new)
        .ok()
        .and_then(|new| count.checked_add(new))
        .ok_or(Error::AddrIdsFull)
}

/// The most files the tables may have under the open file limit of the
/// process, which is first raised to [`OPEN_FILES`] where it is lower and can
/// be: half of it. Each file is held open, a merged one for a moment
/// longer by what still reads it, and the logs, the peers and the files
/// being written need the rest. A limit so low that they could run out later
/// is refused at the start.
fn files_for_tables() -> Result<usize, Error> {
    os::allow_open_files(OPEN_FILES);
    let limit = os::open_files_allowed().unwrap_or(OPEN_FILES);
    if limit < OPEN_FILES {
        return Err(Error::OpenFiles {
            limit,
            needed: OPEN_FILES,
        });
    }

    Ok(usize::try_from(limit / 2).unwrap_or(usize::MAX))
}

/// The rows the files of a table's folder hold, about.
fn rows_in(dir: &Path, row_bytes: u64) -> u64 {
    let Ok(files) = fs::read_dir(dir) else {
        return 0;
    };
    let bytes: u64 = files
        .filter_map(|file| file.ok()?.metadata().ok())
        .map(|metadata| metadata.len())
        .sum();

    bytes / row_bytes
}

/// What has to be free to go on: room for the changes in memory twice over,
/// for the next save. Merges take what is free beyond it.
fn disk_needed(waiting: u64) -> u64 {
    waiting.saturating_mul(2).saturating_add(DISK_MARGIN)
}

/// The shares with `coins` no smaller than `floor`, which its buffers were
/// made for. What it takes comes out of what nothing has reserved: the
/// system's file cache first, then the address cache.
fn keep_coins(mut shares: ram::Shares, floor: u64, limit: u64) -> Result<ram::Shares, Error> {
    let short = floor.saturating_sub(shares.coins);
    let from_system = short.min(shares.system);
    let from_cache = (short - from_system).min(shares.address_cache);
    let missing = short - from_system - from_cache;
    if missing > 0 {
        let needed = limit.saturating_add(missing);
        return Err(ram::TooLittle { limit, needed }.into());
    }
    shares.coins += short;
    shares.system -= from_system;
    shares.address_cache -= from_cache;

    Ok(shares)
}

/// What the parts are sized from, beside their files.
#[derive(Debug, Clone, Copy, Default)]
struct Load {
    /// History rows, new addresses and spent coins below the line that no
    /// save has taken.
    rows: u64,
    /// Coins that changed in the store.
    coins: u64,
}

/// How large everything is now.
fn sizes(tables: &Path, logs: &Logs, load: Load) -> ram::Sizes {
    ram::Sizes {
        chain_blocks: u64::from(logs.blocks()),
        coins: rows_in(&tables.join("coins"), COIN_ROW),
        balances: rows_in(&tables.join("balances"), BALANCE_ROW),
        coin_changes: load.coins,
        history_rows: rows_in(&tables.join("history"), HISTORY_ROW),
        addresses: u64::from(logs.addresses()),
        spends: rows_in(&tables.join("spends"), SPEND_ROW),
        rows_per_save: load.rows,
        layers: 0,
        logs: logs.ram_bytes(),
        history_held: 0,
        addresses_held: 0,
        spends_held: 0,
    }
}

/// A save that is done: what it made durable and how long its parts took.
/// Merges looked after between the parts count in them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Saved {
    /// The last block it made durable, or `None` if there was none.
    pub tip: Option<Height>,
    /// Writing the history and address rows.
    pub tables: Duration,
    /// Writing the coins and balances.
    pub coins: Duration,
    /// Making it all durable and deleting what it replaced.
    pub commit: Duration,
    /// What the blocks waited for since the save told of before this one.
    pub waits: Waits,
}

/// How often the blocks waited for one thing, and for how long in all.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Wait {
    /// How often.
    pub count: u64,
    /// How long, in all.
    pub time: Duration,
}

impl Wait {
    fn add(&mut self, from: Instant) {
        self.count += 1;
        self.time += from.elapsed();
    }

    fn since(self, earlier: Self) -> Self {
        Self {
            count: self.count - earlier.count,
            time: self.time.saturating_sub(earlier.time),
        }
    }
}

/// Why the blocks were paused. They go on by themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Waits {
    /// Paused for memory, the RAM limit being full: a save was still being
    /// written when a buffer filled, merges held what a save needs, or a
    /// stopped grouping still held its memory.
    pub memory: Wait,
    /// The disk was low, and what there was got saved before more was
    /// taken.
    pub save: Wait,
    /// The tables had as many files as the open file limit allows, and the
    /// merges had to bring them down.
    pub merges: Wait,
    /// Days that had closed were still being written, when their memory or
    /// the days themselves were needed.
    pub days: DayWaits,
}

impl Waits {
    fn since(self, earlier: Self) -> Self {
        Self {
            memory: self.memory.since(earlier.memory),
            save: self.save.since(earlier.save),
            merges: self.merges.since(earlier.merges),
            days: DayWaits {
                ram: self.days.ram - earlier.days.ram,
                time: self.days.time.saturating_sub(earlier.days.time),
            },
        }
    }
}

/// What [`Engine::prepare_grouping`] found to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preparation {
    /// A grouping is prepared. The sync's address cache may hold this many
    /// bytes from now on.
    Prepared(u64),

    /// Nothing: the chain is too short, or what is saved is grouped already
    /// at this limit.
    UpToDate,

    /// A grouping is under way or waits for a save to name it, so this one
    /// was not taken: ask again after that save.
    Busy,
}

/// The one writer of a folder.
///
/// It holds the folder until it is dropped, so a second writer is refused at
/// once. Its reads include what is appended and not yet saved. After a write
/// that failed it takes no more and answers no reads, since it may hold half
/// of that write: open the folder again, and it is as last saved.
pub struct Engine {
    // The threads first: dropping them waits for them, while the folder is
    // still held.
    save: Option<Job<Saving>>,
    /// The last save that is done and was not asked about.
    saved: Option<Saved>,
    grouping: Grouping,
    /// The merges that run, or nothing while a save has them.
    merger: Merger,
    logs: Logs,
    days: Days,
    /// The coins [`Engine::coin`] found in memory, and in the files.
    coin_reads: [AtomicU64; 2],
    /// The bytes of the days that the last split of the limit counted.
    days_sized: u64,
    tables: Tables,
    unspent: Unspent,
    /// The folder of the tables.
    dir: PathBuf,
    ram_bytes: u64,
    /// How the limit is shared, less what a grouping under way has of it.
    shares: ram::Shares,
    /// How it is shared without that.
    split: ram::Shares,
    /// The blocks the tables and coins have taken.
    blocks: u32,
    /// What has come to the line since the last save began.
    load: Load,
    /// What that was when the last save began.
    last_load: Load,
    /// The most files the tables may have before the blocks wait for merges.
    most_files: usize,
    /// The share the coin buffers were made for.
    coins_floor: u64,
    /// Block headers on the chain, if the sync said.
    headers: u64,
    /// What has to be free on the disk, as of the last save that began.
    disk_needed: u64,
    failed: bool,
    /// What the pause said at each wait that had something to wait for.
    #[cfg(test)]
    waited: Vec<Option<Reason>>,
    /// A save was asked for while one ran: it begins when that one is done.
    save_due: bool,
    /// The waits of the appends, days apart, and what of them was told.
    waits: Waits,
    told: Waits,
    /// What is waited for now.
    pause: Pause,
    /// What the disk has free once a save is done, as if it deleted much.
    #[cfg(test)]
    freed_by_save: Option<u64>,
}

impl Engine {
    /// Opens the folder as last saved, or creates it if there is none, to
    /// work in `ram_bytes` of memory. A folder with something in it that the
    /// engine did not make is refused, and left as it is.
    ///
    /// What was appended after the last save is cut off.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotEngineFolder`] for a folder that is neither empty
    /// nor the engine's, [`Error::Logs`] if another writer has the folder,
    /// [`Error::Ram`] or [`Error::OpenFiles`] if the process has too little
    /// memory or too few files, and an error if it holds damaged or unlisted
    /// logs or tables, or if a file cannot be read or written.
    pub fn open(dir: impl AsRef<Path>, ram_bytes: u64) -> Result<Self, Error> {
        Self::open_for_chain(dir, ram_bytes, 0)
    }

    /// [`Engine::open`] for a sync that knows how many block headers the
    /// chain has, whose hashes it keeps in memory. Without the number, a
    /// limit that is too small for them is found out only later.
    ///
    /// # Errors
    ///
    /// As [`Engine::open`].
    pub fn open_for_chain(
        dir: impl AsRef<Path>,
        ram_bytes: u64,
        headers: u64,
    ) -> Result<Self, Error> {
        // A limit below what any folder needs opens nothing.
        ram::split(ram_bytes, &ram::Sizes::default())?;
        let most_files = files_for_tables()?;
        let dir = dir.as_ref();
        folder::claim(dir)?;
        let mut logs = match Logs::create(dir) {
            Err(LogError::AlreadyExists(_)) => Logs::open(dir)?,
            created => created?,
        };
        let mut days = Days::open(&mut logs)?;
        let pause = Pause::default();
        days.share_pause(&pause);
        let grouping = Grouping::open(dir, logs.sections())?;
        let dir = dir.join("tables");
        let tables = Tables::open(&dir, logs.sections(), ram_bytes)?;
        let section = match logs.sections().iter().find(|section| section.part == COINS) {
            Some(section) => {
                coins::Section::from_bytes(Height(section.replay_from), &section.bytes)?
            }
            None => coins::Section::empty(),
        };
        let mut first = sizes(&dir, &logs, Load::default());
        first.chain_blocks = first.chain_blocks.max(headers);
        let days_sized = days.ram_bytes();
        first.logs += days_sized;
        let shares = ram::split(ram_bytes, &first)?;
        // Each of the two buffers takes a quarter of the share.
        let store = unspent::Coins::open(&dir, &section, shares.coins, usize::MAX)?;
        let [history_from, addresses_from, spends_from] = tables.replay_from();
        let from = history_from
            .min(addresses_from)
            .min(spends_from)
            .min(section.replay_from.0);

        let mut engine = Self {
            save: None,
            saved: None,
            grouping,
            merger: Merger::new(dir.clone()),
            unspent: Unspent::new(store, section.replay_from.0),
            logs,
            days,
            coin_reads: Default::default(),
            days_sized,
            tables,
            dir,
            ram_bytes,
            shares,
            split: shares,
            blocks: from,
            load: Load::default(),
            last_load: Load::default(),
            most_files,
            coins_floor: shares.coins,
            headers,
            disk_needed: 0,
            failed: false,
            #[cfg(test)]
            waited: Vec::new(),
            save_due: false,
            waits: Waits::default(),
            told: Waits::default(),
            pause,
            #[cfg(test)]
            freed_by_save: None,
        };
        engine.share()?;
        engine.replay()?;

        Ok(engine)
    }

    /// Makes what the files lack of the blocks in the logs, as appending
    /// them did.
    fn replay(&mut self) -> Result<(), Error> {
        let [history_from, addresses_from, spends_from] = self.tables.replay_from();
        let coins_from = self.unspent.next();

        for height in self.blocks..self.logs.blocks() {
            let height = Height(height);
            let mut rows = 0;
            if height.0 >= addresses_from {
                let record = self.logs.block(height)?.ok_or(Error::Missing(height.0))?;
                let new = self
                    .logs
                    .new_addresses(height)?
                    .ok_or(Error::Missing(height.0))?;
                rows += new.len() as u64;
                self.tables.add_addresses(record.first_addr_id, &new);
            }
            if height.0 >= history_from {
                let links = self
                    .logs
                    .links_block(height)?
                    .ok_or(Error::Missing(height.0))?;
                let new = self.tables.rows_of(height, &links)?;
                rows += new.len() as u64;
                self.tables.add_rows(new);
            }
            let coins = if height.0 >= coins_from.min(spends_from) {
                let coins = self.logs.coins(height)?;
                Some(coins.ok_or(Error::Missing(height.0))?)
            } else {
                None
            };
            if height.0 >= spends_from
                && let Some(coins) = &coins
            {
                let sources = self
                    .logs
                    .sources_block(height)?
                    .ok_or(Error::Missing(height.0))?;
                let new = tables::spends_of(height, &sources, &coins.spent)?;
                rows += new.len() as u64;
                self.tables.add_spends(new);
            }
            let coins = coins.filter(|_| height.0 >= coins_from);
            self.take(coins, rows)?;
            self.save_if_full()?;
        }

        Ok(())
    }

    /// Counts in the next block, whose history and addresses the tables
    /// have, and moves the block that has come to the line into the coins.
    fn take(&mut self, coins: Option<Coins>, rows: u64) -> Result<(), Error> {
        match coins {
            Some(coins) => self.unspent.add(coins.created, coins.spent, rows),
            // The coins have it already.
            None => self.load.rows += rows,
        }
        self.blocks += 1;
        let settled = self.unspent.settle(self.line())?;
        self.load.rows += settled.rows;
        self.load.coins += settled.coins;

        Ok(())
    }

    /// The first block a reorg can still reach: what is below goes to the
    /// files.
    fn line(&self) -> u32 {
        self.blocks.saturating_sub(UNDO_BLOCKS + 1)
    }

    /// Adds the next block and returns its height. It is kept by the next
    /// save that begins after it.
    ///
    /// Its new addresses get the ids from [`Engine::next_addr_id`] on, in
    /// order. A save that [`Engine::start_save`] only noted begins here once
    /// the one before is done, with no wait. If a buffer is full after the
    /// block, a save begins too. A full buffer is the RAM limit being full,
    /// so if the save before still runs, the call waits for it. It can also
    /// wait for merges that have fallen behind and for the day being
    /// written. [`Engine::pause`] says which wait it is in.
    ///
    /// # Errors
    ///
    /// Returns an error, and takes no more blocks, if the block does not fit
    /// what is there, or a write, a save or a merge fails.
    ///
    /// Returns [`Error::DiskLow`] if the disk is too full: the block is not
    /// taken, what was appended before it is saved, and appending works
    /// again once there is room.
    pub fn append(&mut self, block: Block<'_>) -> Result<Height, Error> {
        self.usable()?;
        if self.short_of_disk()?.is_some() {
            // Saved while there is still room for it, which also deletes
            // what was replaced, often enough to go on.
            let paused = self.pause.begin(Reason::Save);
            self.save_for_room()?;
            let mut short = self.short_of_disk()?;
            // A merge holds the disk it writes, and frees the files it read
            // with the save after it. The disk is not full while what the
            // merges hold would be enough.
            while let Some((free, needed)) = short {
                if self.merger.holds(needed.saturating_sub(free)) {
                    self.write(Self::wait_for_a_merge)?;
                } else if !self.merger.owes_space() {
                    break;
                }
                self.save_for_room()?;
                short = self.short_of_disk()?;
            }
            self.waits.save.add(paused.from);
            if let Some((free, needed)) = short {
                return Err(Error::DiskLow { free, needed });
            }
        }
        self.write(|engine| engine.add(block))
    }

    /// Saves to make room on the disk. Merges, too, then leave room only for
    /// what waits now, and not for what the save has just written.
    fn save_for_room(&mut self) -> Result<(), Error> {
        self.save()?;
        self.merger.keep_free = self.needed_now();

        Ok(())
    }

    /// What is free on the disk and what is needed, if too little is free to
    /// go on.
    fn short_of_disk(&mut self) -> Result<Option<(u64, u64)>, Error> {
        let free = self.free_disk_bytes()?;
        let needed = self.needed_now();
        if free < needed {
            return Ok(Some((free, needed)));
        }
        let merge = self.write(Self::stuck_merge)?;

        Ok(merge.map(|merge| (free, needed.saturating_add(merge))))
    }

    /// What has to be free on the disk to take a block: room for what waits
    /// to be written. While a save runs it is what that save began with,
    /// since it is still writing it. Once it is done, what it wrote is on
    /// the disk and no room is asked for it again.
    fn needed_now(&self) -> u64 {
        if self.save.is_some() {
            self.disk_needed
        } else {
            disk_needed(self.unwritten())
        }
    }

    /// The bytes of the changes that the next save writes.
    fn unwritten(&self) -> u64 {
        let rows = self.load.rows.saturating_mul(ram::ROW_BYTES);

        self.unspent.store.buffer_bytes().saturating_add(rows)
    }

    /// The disk space of a merge that the sync cannot go on without, if a
    /// slice has too many runs and no merge at all fits.
    fn stuck_merge(&mut self) -> Result<Option<u64>, Error> {
        if self.save.is_some() || !self.too_many_files() {
            return Ok(None);
        }
        self.merge()?;

        Ok(self.merger.short.filter(|_| self.merger.is_idle()))
    }

    /// The bytes free for the folder's disk.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Disk`] if it cannot be read.
    pub fn free_disk_bytes(&self) -> Result<u64, Error> {
        self.merger.free_bytes()
    }

    /// Says how many block headers the chain has, which the sync keeps the
    /// hashes of, and shares the RAM limit again.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Ram`], and takes no more blocks, if the limit is
    /// too small for them.
    pub fn set_chain_headers(&mut self, headers: u64) -> Result<(), Error> {
        self.headers = headers;
        self.write(Self::share)
    }

    /// Makes everything appended so far durable, all of it or none, before
    /// it returns.
    ///
    /// # Errors
    ///
    /// Returns an error, and takes no more blocks, if a file cannot be
    /// written or synced.
    pub fn save(&mut self) -> Result<(), Error> {
        self.write(|engine| {
            engine.begin_save()?;
            engine.finish_save()
        })
    }

    /// Begins to make everything appended so far durable, on another thread,
    /// and returns `true`. It does not wait for a save that still runs: then
    /// it returns `false`, and a save begins once that one is done, at the
    /// next [`Engine::append`] or [`Engine::take_saved`] that finds it so,
    /// or when the RAM limit is full. [`Engine::wait`] and [`Engine::save`]
    /// make it at once. An engine dropped before that has not made it: the
    /// next one goes on from the last save that finished, as after a crash.
    /// So an end that is meant calls [`Engine::save`].
    ///
    /// # Errors
    ///
    /// Returns an error, and takes no more blocks, if the save before failed
    /// or this one cannot begin.
    pub fn start_save(&mut self) -> Result<bool, Error> {
        self.write(|engine| {
            if engine.save.as_ref().is_some_and(|save| !save.is_done()) {
                engine.save_due = true;
                return Ok(false);
            }
            engine.begin_save()?;

            Ok(true)
        })
    }

    /// Waits for the save that runs, and for one asked for that has not
    /// begun.
    ///
    /// # Errors
    ///
    /// Returns an error, and takes no more blocks, if a save fails.
    pub fn wait(&mut self) -> Result<(), Error> {
        self.write(|engine| {
            engine.finish_save()?;
            if engine.save_due {
                engine.begin_save()?;
                engine.finish_save()?;
            }
            Ok(())
        })
    }

    /// The last save that is done since this was asked, or `None` if none
    /// is. It does not wait for one that runs, and begins the one that is
    /// due after it.
    ///
    /// # Errors
    ///
    /// Returns an error, and takes no more blocks, if the save failed.
    pub fn take_saved(&mut self) -> Result<Option<Saved>, Error> {
        self.write(|engine| {
            if engine.save.as_ref().is_some_and(Job::is_done) {
                engine.finish_save()?;
            }
            if engine.save_due && engine.save.is_none() {
                engine.begin_save()?;
            }
            let waits = engine.waits();
            Ok(engine.saved.take().map(|saved| {
                let told = std::mem::replace(&mut engine.told, waits);
                Saved {
                    waits: waits.since(told),
                    ..saved
                }
            }))
        })
    }

    /// Says, from any thread, whether the appends are paused now and why.
    #[must_use]
    pub fn pause(&self) -> Pause {
        self.pause.clone()
    }

    /// What the appends have waited for since the folder was opened.
    #[must_use]
    pub fn waits(&self) -> Waits {
        Waits {
            days: self.days.waits(),
            ..self.waits
        }
    }

    /// Waits until the counts, edges and miner tags of every day that has
    /// closed are in what the next save makes durable: a save alone does
    /// not wait for a day that is still being written. For the end of a run.
    ///
    /// # Errors
    ///
    /// Returns an error, and takes no more blocks, if a day cannot be
    /// written.
    pub fn finish_days(&mut self) -> Result<(), Error> {
        self.write(|engine| Ok(engine.days.finish(&mut engine.logs)?))
    }

    /// The `CoinJoin` limit of the groups one can read: those the last save
    /// named, or the default if there are none.
    #[must_use]
    pub fn coinjoin_min(&self) -> u32 {
        self.grouping.coinjoin_min()
    }

    /// The `CoinJoin` limit of the groups one can read, or `None` if there
    /// are none.
    #[must_use]
    pub fn grouped_coinjoin_min(&self) -> Option<u32> {
        self.grouping.grouped_coinjoin_min()
    }

    /// The `CoinJoin` limit of the grouping prepared, under way or waiting
    /// for the save that names it, if there is one. To keep the limit last
    /// chosen, pass it to [`Engine::prepare_grouping`], and
    /// [`Engine::coinjoin_min`] if there is none.
    #[must_use]
    pub fn pending_coinjoin_min(&self) -> Option<u32> {
        self.grouping.pending_coinjoin_min()
    }

    /// The first of the two calls that group the addresses spent together
    /// in what is saved. A transaction with at least `coinjoin_min` input
    /// addresses and outputs of one value is a likely `CoinJoin` and joins
    /// nothing. Another limit than the groups have makes them again from
    /// what is saved, and readers see the old ones until a save names the
    /// new ones. It sets aside a part of the sync's address cache
    /// and says the most the cache may hold from now on: shrink it to that,
    /// then call [`Engine::start_grouping`]. It never waits.
    ///
    /// It takes half of the address cache's share, or what it needs if that
    /// is more, until it is done.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Grouping`] if `coinjoin_min` is under 2, with nothing
    /// changed, if the share does not hold it, or the error of the grouping
    /// before if it was not asked about. Blocks are taken all the same.
    #[must_use = "the grouping waits for start_grouping"]
    pub fn prepare_grouping(&mut self, coinjoin_min: u32) -> Result<Preparation, Error> {
        self.usable()?;
        clusters::check_limit(coinjoin_min)?;
        self.grouping.collect(false);
        self.grouping.take_failure()?;
        if self.grouping.busy() {
            return Ok(Preparation::Busy);
        }
        self.lend();
        let cache = self.split.address_cache;
        let saved = self.logs.snapshot();
        let planned = self.grouping.plan(saved, cache, coinjoin_min)?;
        self.lend();

        Ok(if planned {
            Preparation::Prepared(self.shares.address_cache)
        } else {
            Preparation::UpToDate
        })
    }

    /// The second call: starts the grouping that was prepared, on a thread
    /// of its own, and returns the last block it takes. `cache_bytes` is
    /// what the sync's address cache holds now. `None` if none is prepared.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Grouping`] if the cache holds more than it may. The
    /// grouping stays prepared.
    pub fn start_grouping(&mut self, cache_bytes: u64) -> Result<Option<Height>, Error> {
        self.usable()?;
        let most = self.shares.address_cache;
        if self.grouping.planned() && cache_bytes > most {
            let held = cache_bytes;
            return Err(GroupsError::CacheNotShrunk { held, most }.into());
        }

        Ok(self.grouping.start())
    }

    /// Waits for the grouping under way, if one is, and returns what the
    /// last one made, once. The next save names it: until then readers see
    /// the one before. For the end of a run.
    ///
    /// # Errors
    ///
    /// Returns the error that kept it from being made, or
    /// [`GroupsError::NotStarted`] for one that was prepared and never
    /// started. Blocks are taken all the same.
    pub fn finish_grouping(&mut self) -> Result<Option<Built>, Error> {
        self.usable()?;
        if self.grouping.give_up_plan() {
            self.lend();
            return Err(GroupsError::NotStarted.into());
        }
        self.grouping.collect(true);
        self.lend();

        self.grouping.take_done().transpose()
    }

    /// Removes the blocks above `last`, for a reorg: what follows is
    /// appended as before. It is durable when it returns, with everything
    /// appended up to `last`. A save that runs is waited for first. With
    /// the tip as `last` there is nothing to remove, and nothing is written.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Settled`] or [`Error::Logs`], and changes nothing,
    /// if `last` is above the tip or further back than a reorg may go.
    /// Returns an error, and takes no more blocks, if a save or a write
    /// fails.
    pub fn cut_to(&mut self, last: Height) -> Result<(), Error> {
        self.wait()?;

        let first_removed = last.0.saturating_add(1);
        let [history_from, addresses_from, spends_from] = self.tables.replay_from();
        let floor = self
            .unspent
            .next()
            .max(history_from)
            .max(addresses_from)
            .max(spends_from);
        if first_removed < floor {
            return Err(Error::Settled {
                last: last.0,
                floor,
            });
        }
        // A cut that removes nothing would still send every reader away.
        if first_removed == self.logs.blocks() {
            return Ok(());
        }
        // None if `last` is above the tip.
        let removed = self.logs.block(Height(first_removed))?;
        // The files stay as they are, so each part's section does too.
        let sections = self.logs.sections().to_vec();
        if let Err(error) = self.logs.cut_to(last, &sections) {
            // These change nothing.
            self.failed = !matches!(
                error,
                LogError::NoBlock { .. }
                    | LogError::TooDeep { .. }
                    | LogError::BelowDays { .. }
                    | LogError::PartRefusesCut { .. }
            );
            return Err(error.into());
        }
        if let Some(record) = removed {
            self.tables.cut(first_removed, record.first_addr_id);
            self.unspent.cut(first_removed);
            self.blocks = first_removed;
        }

        Ok(())
    }

    /// Runs a write. A failed one may have left half of itself in memory, so
    /// none follows it.
    fn write<T>(&mut self, write: impl FnOnce(&mut Self) -> Result<T, Error>) -> Result<T, Error> {
        self.usable()?;
        let result = write(self);
        self.failed = result.is_err();
        result
    }

    fn usable(&self) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        Ok(())
    }

    fn add(&mut self, block: Block<'_>) -> Result<Height, Error> {
        if self.save.as_ref().is_some_and(Job::is_done) {
            self.finish_save()?;
        }
        self.merge()?;

        let height = Height(self.logs.blocks());
        let first = self.next_addr_id()?;
        let count = after(first.0, block.new_addresses.len())?;
        for row in block.links {
            for entry in row.inputs.iter().chain(&row.outputs) {
                if entry.addr_id.0 >= count {
                    return Err(Error::UnknownAddress {
                        height: height.0,
                        addr_id: entry.addr_id.0,
                    });
                }
            }
        }
        // An address taken as new twice would split its history.
        debug_assert!(
            block
                .new_addresses
                .iter()
                .all(|script_hash| matches!(self.tables.addr_id(script_hash), Ok(None))),
            "block {} names a known address as new",
            height.0
        );
        let rows = self.tables.rows_of(height, block.links)?;
        self.unspent
            .check(block.created, block.spent, count, height.0)?;
        if block.sources.len() != block.links.len() {
            return Err(Error::Sources { height: height.0 });
        }
        let spends = tables::spends_of(height, block.sources, block.spent)?;

        let new_addresses = block.new_addresses;
        let (header_time, links) = (block.header_time, block.links);
        let coins = Coins {
            created: block.created.to_vec(),
            spent: block.spent.to_vec(),
        };
        self.logs.append(block)?;
        self.days.follow(&mut self.logs, header_time, links)?;
        let made = (rows.len() + new_addresses.len() + spends.len()) as u64;
        self.tables.add_addresses(first, new_addresses);
        self.tables.add_rows(rows);
        self.tables.add_spends(spends);
        self.take(Some(coins), made)?;
        self.save_if_full()?;

        Ok(height)
    }

    /// Begins a save if a buffer of what waits for one is full, or if one is
    /// due and none runs. A full buffer is where the blocks wait for a slow
    /// disk, and nowhere else.
    fn save_if_full(&mut self) -> Result<(), Error> {
        let store = &self.unspent.store;
        let rows = self.load.rows.saturating_mul(ram::ROW_BYTES);
        let full = store.buffer_bytes() >= store.buffer_room()
            || (rows > 0 && rows >= self.shares.buffers / 2);
        let running = self.save.as_ref().is_some_and(|save| !save.is_done());
        if full && running {
            let paused = self.pause.begin(Reason::Memory);
            self.finish_save()?;
            self.waits.memory.add(paused.from);
        }
        if full || (self.save_due && !running) {
            self.begin_save()?;
        }

        Ok(())
    }

    fn begin_save(&mut self) -> Result<(), Error> {
        self.finish_save()?;
        self.save_due = false;
        self.merge()?;
        self.catch_up()?;
        self.grouping.collect(false);
        self.share()?;

        let line = self.line();
        let [_, addresses_from, _] = self.tables.replay_from();
        let first_kept = match self.logs.block(Height(line.max(addresses_from)))? {
            Some(record) => record.first_addr_id,
            None => AddrId(self.logs.addresses()),
        };
        let rows = self.tables.below(line, first_kept);
        // Merges that the save starts leave it room for these rows.
        let most = rows.into_iter().max().unwrap_or(0);
        self.merger.save_rows = self.merger.save_rows.max(most);
        self.make_room(rows)?;
        let tables = self.tables.freeze(line, first_kept)?;
        let coins = self.unspent.store.freeze()?;
        // A day whose thread is done goes into this save; one that is still
        // being written is not waited for.
        self.days.collect(&mut self.logs)?;
        let commit = self.logs.start_commit()?;
        let merger = self.merger.take();
        let tip = self.tip()?;
        let named = self.grouping.name();
        let save = background::start_save(tables, coins, merger, commit, named, tip);
        self.save = Some(save);
        self.last_load = std::mem::take(&mut self.load);

        Ok(())
    }

    /// Waits for the save that runs, and takes its parts back.
    fn finish_save(&mut self) -> Result<(), Error> {
        let Some(save) = self.save.take() else {
            return Ok(());
        };
        #[cfg(test)]
        if !save.is_done() {
            self.waiting(self.merger.save_gate.clone());
        }
        let done = save.wait()?;
        self.logs.finish_commit(done.committed)?;
        self.tables.finish(done.tables);
        self.unspent.store.finish(done.coins);
        self.merger = done.merger;
        self.saved = Some(done.saved);
        #[cfg(test)]
        {
            self.merger.late = false;
            // The old files of a merge go once a save has installed it.
            if let Some(free) = self.freed_by_save
                && self.merger.is_idle()
                && !self.merger.owes_space()
            {
                self.merger.free_disk = Some(free);
            }
        }

        Ok(())
    }

    /// What the parts are sized from, as everything is now.
    fn sizes_now(&self) -> (Load, ram::Sizes) {
        let load = Load {
            rows: self.load.rows.max(self.last_load.rows),
            coins: self.load.coins.max(self.last_load.coins),
        };
        let mut sizes = sizes(&self.dir, &self.logs, load);
        sizes.chain_blocks = sizes.chain_blocks.max(self.headers);
        sizes.logs += self.days.ram_bytes();
        sizes.layers = self.tables.unsaved() * ram::ROW_BYTES + self.unspent.ram_bytes();
        [sizes.history_held, sizes.addresses_held, sizes.spends_held] = self.tables.held();

        (load, sizes)
    }

    /// The least share of the coins: their buffers, which stay as they were
    /// made, and what the tables need now. Never more than the share the
    /// buffers were made for, which was generous while the other parts held
    /// next to nothing.
    fn coin_floor(&self, sizes: &ram::Sizes) -> u64 {
        let buffers = 2 * self.unspent.store.buffer_room();

        self.coins_floor
            .min(buffers.saturating_add(ram::coins_minimum(sizes)))
    }

    /// Shares the RAM limit again, as large as everything is now.
    fn share(&mut self) -> Result<(), Error> {
        // If the limit cannot be shared, the days that wait to be written
        // give their memory back first. Then the merges, which drop the
        // rows that take room in the indexes until they run.
        let mut paused = None;
        let (load, mut shares) = loop {
            let (load, sizes) = self.sizes_now();
            let days = self.days.ram_bytes();
            let split = ram::split(self.ram_bytes, &sizes)
                .map_err(Error::from)
                .and_then(|shares| keep_coins(shares, self.coin_floor(&sizes), self.ram_bytes));
            match split {
                Ok(shares) => {
                    self.days_sized = days;
                    break (load, shares);
                }
                Err(error) => {
                    if self.days.make_room(&mut self.logs)? {
                        continue;
                    }
                    if let Some(stores) = self.tables.stores() {
                        self.merger.start(stores, &mut self.unspent.store)?;
                    }
                    if self.merger.is_idle() {
                        return Err(error);
                    }
                    paused.get_or_insert_with(|| self.pause.begin(Reason::Memory));
                    self.wait_for_a_merge()?;
                }
            }
        };
        // Merges that run hold memory of the shares as they were, and the
        // coins do not say how much.
        while !self.merger.is_idle() {
            match keep_coins(shares, self.shares.coins, self.ram_bytes) {
                Ok(kept)
                    if self
                        .tables
                        .fits([kept.history, kept.addresses, kept.spends]) =>
                {
                    shares = kept;
                    break;
                }
                _ => {
                    paused.get_or_insert_with(|| self.pause.begin(Reason::Memory));
                    self.wait_for_a_merge()?;
                }
            }
        }
        if let Some(paused) = paused {
            self.waits.memory.add(paused.from);
        }
        // A quarter of the readers' part each: history, addresses, spends
        // and coins.
        let views = shares.readers / 4;
        let tables = [shares.history, shares.addresses, shares.spends];
        self.tables.share(tables, views)?;
        self.unspent.store.set_views_bytes(views);
        self.unspent.store.set_budget(shares.coins)?;
        self.days.set_slice_bytes(shares.day_slice);
        self.split = shares;
        self.refit();
        self.disk_needed = disk_needed(self.unwritten());
        self.merger.keep_free = self.disk_needed;
        self.merger.save_rows = load.rows;

        Ok(())
    }

    /// Lends out of a new split. A rebuild that its address cache no longer
    /// holds gives up. It keeps its memory until its thread has ended, and
    /// if the system's part does not hold the rest either, the blocks wait
    /// for that: the only other way is past the limit.
    fn refit(&mut self) {
        if self.grouping.bytes() > self.split.address_cache {
            self.grouping.give_up();
            let spare = self.split.address_cache.saturating_add(self.split.system);
            if self.grouping.bytes() > spare {
                let paused = self
                    .grouping
                    .runs()
                    .then(|| self.pause.begin(Reason::Memory));
                self.grouping.collect(true);
                if let Some(paused) = paused {
                    self.waits.memory.add(paused.from);
                }
            }
        }
        self.lend();
    }

    /// Takes what is set aside for a grouping out of the address cache's
    /// share, and what that does not hold, of one that was told to stop, out
    /// of the system's part.
    fn lend(&mut self) {
        let mut shares = self.split;
        let from_cache = self.grouping.bytes().min(shares.address_cache);
        shares.address_cache -= from_cache;
        let rest = self.grouping.bytes() - from_cache;
        shares.system = shares.system.saturating_sub(rest);
        self.shares = shares;
        // The days may also take what the system was left.
        let room = self.days_sized.saturating_add(shares.system);
        self.days.set_room_bytes(room);
    }

    /// Puts the merges that are done in place and starts those that are
    /// due, while no save has the tables. A save looks after them itself.
    fn merge(&mut self) -> Result<(), Error> {
        let Some(stores) = self.tables.stores() else {
            return Ok(());
        };
        if self.merger.step(stores, &mut self.unspent.store)? {
            self.tables.refresh();
        }

        Ok(())
    }

    /// Waits for one merge and puts it in place. No save may have the
    /// tables.
    fn wait_for_a_merge(&mut self) -> Result<(), Error> {
        #[cfg(test)]
        self.waiting(self.merger.merge_gate.clone());
        let stores = self.tables.stores().ok_or(Error::Failed)?;
        self.merger.wait_one(stores, &mut self.unspent.store)?;
        self.tables.refresh();

        Ok(())
    }

    /// Notes what a test reads of a wait, from inside it, and only then
    /// lets what is waited for go on.
    #[cfg(test)]
    fn waiting(&mut self, gate: Option<background::Gate>) {
        self.waited.push(self.pause.now().map(|(reason, _)| reason));
        if let Some(gate) = gate {
            gate.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// Waits for merges while the tables have more files than the open file
    /// limit leaves them.
    fn catch_up(&mut self) -> Result<(), Error> {
        let mut paused = None;
        while self.too_many_files() {
            if let Some(stores) = self.tables.stores() {
                self.merger.start(stores, &mut self.unspent.store)?;
            }
            if self.merger.is_idle() {
                break;
            }
            paused.get_or_insert_with(|| self.pause.begin(Reason::Merges));
            self.wait_for_a_merge()?;
        }
        if let Some(paused) = paused {
            self.waits.merges.add(paused.from);
        }

        Ok(())
    }

    fn too_many_files(&self) -> bool {
        self.table_files() > self.most_files
    }

    /// The files of every table, each of which is held open.
    fn table_files(&self) -> usize {
        let (coins, balances) = self.unspent.store.snapshots();

        self.tables.files() + coins.files() + balances.files()
    }

    /// Waits for merges until the save of the tables has the memory it
    /// takes beside those that still run.
    fn make_room(&mut self, [history_rows, addresses, spends]: [u64; 3]) -> Result<(), Error> {
        let mut paused = None;
        while !self.merger.is_idle() {
            let stores = self.tables.stores().ok_or(Error::Failed)?;
            if stores.history.minimum_bytes(history_rows) <= self.shares.history
                && stores.addresses.minimum_bytes(addresses) <= self.shares.addresses
                && stores.spends.minimum_bytes(spends) <= self.shares.spends
            {
                break;
            }
            paused.get_or_insert_with(|| self.pause.begin(Reason::Memory));
            self.wait_for_a_merge()?;
        }
        if let Some(paused) = paused {
            self.waits.memory.add(paused.from);
        }

        Ok(())
    }

    /// The `addr_id` of a script hash, or `None` if it has none.
    ///
    /// # Errors
    ///
    /// Returns an error if the table is damaged or cannot be read, or after
    /// a write that failed, like every read below.
    pub fn addr_id(&self, script_hash: &[u8; 32]) -> Result<Option<AddrId>, Error> {
        self.usable()?;
        self.tables.addr_id(script_hash)
    }

    /// The balance of an address, 0 if it has no history.
    ///
    /// # Errors
    ///
    /// Returns an error if a table is damaged or cannot be read.
    pub fn balance(&self, addr_id: AddrId) -> Result<u64, Error> {
        self.usable()?;
        match self.tables.unsaved_last(addr_id) {
            Some((_, value)) => Ok(value.balance),
            None => self.unspent.balance(addr_id),
        }
    }

    /// An unspent coin, or `None` if it is unknown or spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the coins are damaged or cannot be read.
    pub fn coin(&self, key: &UtxoKey) -> Result<Option<UtxoValue>, Error> {
        self.usable()?;
        let (coin, in_memory) = self.unspent.find(key)?;
        if coin.is_some() {
            self.coin_reads[usize::from(!in_memory)].fetch_add(1, Ordering::Relaxed);
        }

        Ok(coin)
    }

    /// The coins [`Engine::coin`] has found so far: those memory had, and
    /// those read from the files.
    #[must_use]
    pub fn coin_reads(&self) -> (u64, u64) {
        let [memory, files] = &self.coin_reads;

        (
            memory.load(Ordering::Relaxed),
            files.load(Ordering::Relaxed),
        )
    }

    /// The transactions of an address with its balance after each, oldest
    /// first.
    ///
    /// # Errors
    ///
    /// Returns an error if the table is damaged or cannot be read.
    pub fn history(&self, addr_id: AddrId) -> Result<Vec<(ThreadsKey, ThreadsValue)>, Error> {
        self.usable()?;
        self.tables.history(addr_id)
    }

    /// The coins of `addr_id` that transaction `tx` of the block at `height`
    /// made and that are spent: the output position and the spender of each,
    /// by position.
    ///
    /// # Errors
    ///
    /// Returns an error if the table is damaged or cannot be read.
    pub fn spends(
        &self,
        addr_id: AddrId,
        height: Height,
        tx: TxIndex,
    ) -> Result<Vec<(u32, LinksKey)>, Error> {
        self.usable()?;
        let made = LinksKey {
            height,
            tx_index: tx,
        };
        self.tables.spends(addr_id, made)
    }

    /// The saved tables as they are now, for other threads to read ahead of
    /// the writer. Cheap: nothing is read or copied.
    #[must_use]
    pub fn lookahead(&self) -> Lookahead {
        let (coins, balances) = self.unspent.store.snapshots();
        let history = self.tables.history_view();
        let addresses = self.tables.addresses_view();

        Lookahead::new(history, addresses, coins, balances)
    }

    /// How the RAM limit is shared, as of the last save that began. The
    /// sync takes the budgets of its queues from here.
    #[must_use]
    pub fn shares(&self) -> &ram::Shares {
        &self.shares
    }

    /// The coins transaction `tx` of the block at `height` spends, or `None`
    /// if there is no such transaction.
    ///
    /// # Errors
    ///
    /// As [`Engine::links`].
    pub fn sources(&self, height: Height, tx: TxIndex) -> Result<Option<Vec<Source>>, Error> {
        self.usable()?;
        Ok(self.logs.sources(height, tx)?)
    }

    /// The last block, or `None` if there is none.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Failed`] after a write that failed, which may have
    /// counted half a block, like every read below.
    pub fn tip(&self) -> Result<Option<Height>, Error> {
        self.usable()?;
        Ok(self.logs.blocks().checked_sub(1).map(Height))
    }

    /// The `addr_id` the next new address gets.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Failed`], as [`Engine::tip`] does.
    pub fn next_addr_id(&self) -> Result<AddrId, Error> {
        self.usable()?;
        Ok(AddrId(self.logs.addresses()))
    }

    /// The block at `height`, or `None` above the tip.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if the record is damaged or cannot be read.
    pub fn block(&self, height: Height) -> Result<Option<BlockRecord>, Error> {
        self.usable()?;
        Ok(self.logs.block(height)?)
    }

    /// The row of transaction `tx` of the block at `height`, or `None` if
    /// there is no such transaction.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if the block's rows are damaged or cannot be
    /// read.
    pub fn links(&self, height: Height, tx: TxIndex) -> Result<Option<LinksValue>, Error> {
        self.usable()?;
        Ok(self.logs.links(height, tx)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::background::Gate;

    #[test]
    fn the_last_addr_id_is_never_handed_out() {
        // The ids are below the count, so `u32::MAX` is not one of them.
        assert_eq!(after(u32::MAX - 1, 1).unwrap(), u32::MAX);
        assert!(matches!(after(u32::MAX - 1, 2), Err(Error::AddrIdsFull)));
        assert!(matches!(after(u32::MAX, 1), Err(Error::AddrIdsFull)));
    }

    /// Appends a block whose coinbase pays one new address.
    fn pay(engine: &mut Engine) -> Result<Height, Error> {
        let time = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
        pay_at(engine, time)
    }

    fn pay_at(engine: &mut Engine, header_time: u32) -> Result<Height, Error> {
        let number = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
        let addr_id = engine.next_addr_id().unwrap();
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&number.to_be_bytes());
        let key = UtxoKey {
            txid: hash,
            vout: 0,
        };
        let entry = codec::records::links::LinksEntry {
            addr_id,
            amount: 50,
        };

        engine.append(Block {
            hash,
            header_time,
            bits: 0,
            links: &[LinksValue {
                inputs: Vec::new(),
                outputs: vec![entry],
            }],
            sources: &[Vec::new()],
            new_addresses: &[hash],
            created: &[(
                key,
                UtxoValue {
                    addr_id,
                    amount: 50,
                    made: LinksKey {
                        height: Height(number),
                        tx_index: TxIndex(0),
                    },
                },
            )],
            spent: &[],
        })
    }

    #[test]
    fn coins_are_counted_as_read_from_memory_or_from_the_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        // The coin of the block at `number`.
        let key = |number: u32| {
            let mut txid = [0; 32];
            txid[..4].copy_from_slice(&number.to_be_bytes());
            UtxoKey { txid, vout: 0 }
        };
        let found = |engine: &Engine, number| engine.coin(&key(number)).unwrap().is_some();
        pay(&mut engine).unwrap();
        assert!(found(&engine, 0));
        assert_eq!(engine.coin_reads(), (1, 0));

        // Block 0 is in the files once no reorg can reach it.
        for _ in 0..110 {
            pay(&mut engine).unwrap();
        }
        engine.save().unwrap();
        assert!(found(&engine, 0) && found(&engine, 110));
        assert_eq!(engine.coin_reads(), (2, 1));
        // What is not there is neither.
        assert!(!found(&engine, 5_000));
        assert_eq!(engine.coin_reads(), (2, 1));
    }

    /// Many unmerged runs take more memory than their rows would as one. The
    /// shares follow them, so no save fails or waits for that while the
    /// limit is nearly empty.
    #[test]
    fn unmerged_runs_fit_the_history_share() {
        use codec::records::links::LinksEntry;
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        engine.merger.hold = true;
        engine.most_files = usize::MAX;
        for number in 0..700_u32 {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&number.to_be_bytes());
            let new: &[[u8; 32]] = if number == 0 { &[[7; 32]] } else { &[] };
            engine
                .append(Block {
                    hash,
                    header_time: number,
                    bits: 0,
                    links: &[LinksValue {
                        inputs: Vec::new(),
                        outputs: vec![LinksEntry {
                            addr_id: AddrId(0),
                            amount: 1,
                        }],
                    }],
                    sources: &[Vec::new()],
                    new_addresses: new,
                    created: &[],
                    spent: &[],
                })
                .unwrap();
            engine.save().unwrap();
        }
        assert_eq!(engine.waits().memory.count, 0);
    }

    /// What was generous while the engine was empty is given back: the coin
    /// share at open does not stay reserved when other parts have grown, as
    /// the newest blocks do when they are full ones.
    #[test]
    fn the_coins_give_back_room_they_were_given_while_empty() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1_000_000_000).unwrap();
        // Takes 400 MB, so little is left beside the minimums.
        engine.set_chain_headers(2_300_000).unwrap();
        engine
            .append(Block {
                hash: [1; 32],
                header_time: 1,
                bits: 0,
                links: &[],
                sources: &[],
                new_addresses: &[],
                created: &[],
                spent: &[],
            })
            .unwrap();
        engine.save().unwrap();
    }

    #[test]
    fn a_limit_of_next_to_nothing_is_too_little_ram() {
        let dir = tempfile::tempdir().unwrap();
        for bytes in [0, 1, 100] {
            let error = Engine::open(dir.path().join("engine"), bytes)
                .err()
                .unwrap();
            assert!(matches!(error, Error::Ram(_)), "{bytes}: {error}");
        }
        assert!(!dir.path().join("engine").exists());
    }

    #[test]
    fn an_empty_path_is_no_folder() {
        let error = Engine::open("", 1 << 30).err().unwrap();
        assert!(matches!(error, Error::NotEngineFolder(_)), "{error}");
    }

    #[test]
    fn the_blocks_wait_for_merges_that_are_too_far_behind() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        // Only waiting for merges gets them done here.
        engine.merger.hold = true;
        engine.most_files = 100;
        for _ in 0..150 {
            pay(&mut engine).unwrap();
        }

        let mut most = 0;
        for _ in 0..200 {
            pay(&mut engine).unwrap();
            engine.save().unwrap();
            most = most.max(engine.table_files());
        }
        // Past the cap by no more than a save adds.
        assert!(most <= 110, "{most} files");
        assert!(engine.waits().merges.count > 0);
        assert_eq!(engine.balance(AddrId(0)).unwrap(), 50);
        assert_eq!(engine.history(AddrId(60)).unwrap().len(), 1);
    }

    /// Appends a block that pays 200 new addresses and spends half the coins
    /// of the block before.
    fn busy(engine: &mut Engine) {
        let number = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
        let first = engine.next_addr_id().unwrap().0;
        let hash = |number: u32, output: u32| {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&number.wrapping_mul(2_654_435_761).to_be_bytes());
            hash[4..8].copy_from_slice(&number.to_be_bytes());
            hash[8..12].copy_from_slice(&output.to_be_bytes());
            hash
        };
        let key = |block: u32, vout| UtxoKey {
            txid: hash(block, 0),
            vout,
        };
        let coin = |made, addr_id| UtxoValue {
            addr_id: AddrId(addr_id),
            amount: 1,
            made: LinksKey {
                height: Height(made),
                tx_index: TxIndex(0),
            },
        };
        let entry = |addr_id| codec::records::links::LinksEntry {
            addr_id: AddrId(addr_id),
            amount: 1,
        };
        let new: Vec<[u8; 32]> = (0..200).map(|output| hash(number, output)).collect();
        let created: Vec<_> = (0..200)
            .map(|vout| (key(number, vout), coin(number, first + vout)))
            .collect();
        let spent: Vec<_> = match number.checked_sub(1) {
            Some(before) => (0..100)
                .map(|vout| (key(before, vout), coin(before, first - 200 + vout)))
                .collect(),
            None => Vec::new(),
        };
        let links = [LinksValue {
            inputs: spent
                .iter()
                .map(|(_, coin)| entry(coin.addr_id.0))
                .collect(),
            outputs: (first..first + 200).map(entry).collect(),
        }];

        engine
            .append(Block {
                hash: hash(number, 0),
                header_time: number,
                bits: 0,
                links: &links,
                sources: &[spent.iter().map(|&(_, coin)| coin.into()).collect()],
                new_addresses: &new,
                created: &created,
                spent: &spent,
            })
            .unwrap();
    }

    #[test]
    fn merges_keep_up_with_a_save_after_every_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        engine.merger.slow_save = std::time::Duration::from_millis(3);

        for _ in 0..450 {
            busy(&mut engine);
            // Every save is made, and runs beside the next block.
            engine.wait().unwrap();
            engine.start_save().unwrap();
        }
        engine.wait().unwrap();

        let (coins, balances) = engine.unspent.store.snapshots();
        let runs = [
            engine.tables.most_runs(),
            coins.most_runs(),
            balances.most_runs(),
        ];
        let waits = engine.waits();
        eprintln!("{waits:?}, runs: {runs:?}");
        assert_eq!((waits.memory.count, waits.merges.count), (0, 0));
        assert_eq!(engine.balance(AddrId(0)).unwrap(), 0);
        assert_eq!(engine.balance(AddrId(100)).unwrap(), 1);
    }

    #[test]
    fn the_blocks_pause_for_memory_and_say_so() {
        // The least that can be split, and a little for the data.
        let least = ram::split(0, &ram::Sizes::default()).unwrap_err().needed;
        let limit = least + (64 << 20);
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), limit).unwrap();
        // Held back until a wait for them begins.
        engine.merger.merge_gate = Some(Gate::default());
        while engine.merger.is_idle() {
            busy(&mut engine);
            engine.save().unwrap();
        }
        assert_eq!(engine.waits(), Waits::default());
        engine.take_saved().unwrap();
        engine.waited.clear();

        // As if the merges that run had started when the coins had more than
        // the limit can leave them now. No data this small makes a merge
        // hold that much.
        engine.shares.coins = limit;
        busy(&mut engine);
        engine.start_save().unwrap();
        assert_eq!(engine.waited.first(), Some(&Some(Reason::Memory)));
        assert_eq!(engine.pause().now(), None);
        assert!(engine.save.is_some(), "it did not go on by itself");

        // It went on by itself, once the merges had let go.
        let shares = engine.shares();
        let parts = [
            shares.sync,
            shares.layers,
            shares.logs,
            shares.day_slice,
            shares.readers,
            shares.coins,
            shares.history,
            shares.addresses,
            shares.buffers,
            shares.address_cache,
            shares.system,
        ];
        assert!(parts.iter().sum::<u64>() <= limit, "{shares:?}");
        engine.wait().unwrap();
        let told = engine.take_saved().unwrap().unwrap().waits;
        assert_eq!(told.memory.count, 1);
        assert!(told.memory.time > Duration::ZERO, "{told:?}");
        assert_eq!(engine.waits().memory, told.memory);

        // Told once.
        engine.save().unwrap();
        let next = engine.take_saved().unwrap().unwrap().waits;
        assert_eq!(next.memory, Wait::default());
        busy(&mut engine);
    }

    #[test]
    fn a_slow_save_pauses_the_blocks_only_once_the_ram_is_full() {
        // Room for some blocks beside a save, and not for many.
        let least = ram::split(0, &ram::Sizes::default()).unwrap_err().needed;
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), least + (48 << 20)).unwrap();
        for _ in 0..110 {
            busy(&mut engine);
        }
        engine.save().unwrap();
        let before = engine.waits();
        // The save is not done before something waits for it.
        engine.merger.save_gate = Some(Gate::default());
        engine.waited.clear();
        assert!(engine.start_save().unwrap());

        let mut taken = 0;
        while engine.waits().memory == before.memory {
            assert!(engine.waited.is_empty(), "block {taken} waited unsaid");
            // Neither waits for the save that runs.
            assert!(!engine.start_save().unwrap());
            assert!(engine.waited.is_empty(), "start_save waited");
            busy(&mut engine);
            taken += 1;
            assert!(taken < 100, "the RAM never filled");
        }
        // The blocks went on by themselves, and the pause was told while it
        // lasted.
        assert!(taken > 10, "{taken} blocks came in beside the save");
        assert_eq!(engine.waited.first(), Some(&Some(Reason::Memory)));
        assert_eq!(engine.pause().now(), None);
        let waits = engine.waits();
        assert_eq!(waits.memory.count, before.memory.count + 1);
        assert_eq!(waits.save, before.save);

        // What was asked for is made.
        let tip = engine.tip().unwrap();
        engine.start_save().unwrap();
        engine.wait().unwrap();
        assert_eq!(engine.take_saved().unwrap().unwrap().tip, tip);
    }

    /// However large a batch the sync saves at, the engine holds no more
    /// than its write buffers: full ones are saved without being asked.
    #[test]
    fn full_buffers_are_saved_without_being_asked() {
        let least = ram::split(0, &ram::Sizes::default()).unwrap_err().needed;
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), least + (64 << 20)).unwrap();
        let mut saved = 0;
        for _ in 0..200 {
            busy(&mut engine);
            let store = &engine.unspent.store;
            assert!(store.buffer_bytes() < store.buffer_room());
            let rows = engine.load.rows * ram::ROW_BYTES;
            assert!(rows == 0 || rows < engine.shares.buffers / 2);
            saved += usize::from(engine.take_saved().unwrap().is_some());
        }
        // One that still runs counts too: the disk may be slow.
        assert!(saved > 0 || engine.save.is_some(), "no save began");
    }

    #[test]
    fn a_save_asked_for_beside_another_begins_when_that_one_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        pay(&mut engine).unwrap();
        let gate = Gate::default();
        engine.merger.save_gate = Some(gate.clone());
        assert!(engine.start_save().unwrap());
        pay(&mut engine).unwrap();
        assert!(!engine.start_save().unwrap());
        gate.store(true, std::sync::atomic::Ordering::Release);

        // Nobody waits, and the second save is made all the same.
        let mut tips = Vec::new();
        while tips.len() < 2 {
            if let Some(saved) = engine.take_saved().unwrap() {
                tips.push(saved.tip);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(tips, [Some(Height(0)), Some(Height(1))]);
        assert_eq!(engine.waits(), Waits::default());
    }

    #[test]
    fn a_full_disk_saves_what_there_is_and_takes_no_more() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        for _ in 0..3 {
            pay(&mut engine).unwrap();
        }

        engine.merger.free_disk = Some(DISK_MARGIN - 1);
        assert!(matches!(pay(&mut engine), Err(Error::DiskLow { .. })));
        assert_eq!(engine.tip().unwrap(), Some(Height(2)));
        assert_eq!(engine.balance(AddrId(2)).unwrap(), 50);
        drop(engine);

        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        assert_eq!(engine.tip().unwrap(), Some(Height(2)));
        engine.merger.free_disk = Some(0);
        assert!(matches!(pay(&mut engine), Err(Error::DiskLow { .. })));
        engine.merger.free_disk = None;
        assert_eq!(pay(&mut engine).unwrap(), Height(3));
    }

    #[test]
    fn a_save_that_frees_enough_disk_lets_the_blocks_go_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        pay(&mut engine).unwrap();

        engine.merger.free_disk = Some(0);
        engine.freed_by_save = Some(1 << 30);
        assert_eq!(pay(&mut engine).unwrap(), Height(1));
    }

    #[test]
    fn a_merge_that_finishes_after_a_save_is_freed_by_one_more() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        engine.merger.hold = true;
        for _ in 0..150 {
            pay(&mut engine).unwrap();
        }
        // A run a save, until merges are due.
        for _ in 0..8 {
            pay(&mut engine).unwrap();
            engine.save().unwrap();
        }
        let stores = engine.tables.stores().unwrap();
        engine
            .merger
            .start(stores, &mut engine.unspent.store)
            .unwrap();
        assert!(!engine.merger.is_idle());
        // Every one: a merge that still ran after the saves would keep the
        // old files, and the disk as full as it was.
        while !engine.merger.all_done() {
            std::thread::yield_now();
        }

        engine.merger.late = true;
        engine.merger.free_disk = Some(0);
        engine.freed_by_save = Some(1 << 30);
        assert_eq!(pay(&mut engine).unwrap(), Height(158));
    }

    #[test]
    fn a_merge_still_running_is_waited_for_before_the_disk_is_called_full() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        engine.merger.hold = true;
        for _ in 0..150 {
            pay(&mut engine).unwrap();
        }
        // A run a save, until merges are due.
        for _ in 0..8 {
            pay(&mut engine).unwrap();
            engine.save().unwrap();
        }
        let gate = background::Gate::default();
        engine.merger.merge_gate = Some(gate.clone());
        let stores = engine.tables.stores().unwrap();
        engine
            .merger
            .start(stores, &mut engine.unspent.store)
            .unwrap();
        assert!(!engine.merger.is_idle());

        // Far more is missing than the merge holds: the disk is full, and
        // the merge is not waited for.
        engine.merger.free_disk = Some(0);
        assert!(matches!(pay(&mut engine), Err(Error::DiskLow { .. })));
        assert!(!gate.load(std::sync::atomic::Ordering::Acquire));

        // What the merge has written so far took the disk just below what
        // is needed. It gives back what it reads once it is done and saved.
        engine.merger.free_disk = Some(DISK_MARGIN - 1);
        engine.freed_by_save = Some(1 << 30);
        assert_eq!(pay(&mut engine).unwrap(), Height(158));
    }

    #[test]
    fn room_for_what_a_save_has_written_is_not_asked_for_again() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        for _ in 0..150 {
            pay(&mut engine).unwrap();
        }
        engine.save().unwrap();
        for _ in 0..10 {
            pay(&mut engine).unwrap();
        }

        // Room beyond the margin for next to nothing, and after a save next
        // to nothing is all that waits to be written.
        engine.merger.free_disk = Some(DISK_MARGIN + 1);
        assert_eq!(pay(&mut engine).unwrap(), Height(160));
        // Nor do the merges keep it free.
        assert_eq!(engine.merger.keep_free, DISK_MARGIN);
    }

    #[test]
    fn a_disk_with_no_room_for_a_merge_stops_the_blocks_once_one_is_needed() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        engine.most_files = 12;
        pay(&mut engine).unwrap();
        engine.save().unwrap();
        // Room for the saves of so little, and for no merge.
        let free = engine.disk_needed + 100;
        engine.merger.free_disk = Some(free);

        let stopped = loop {
            let saved = pay(&mut engine).and_then(|_| engine.save());
            if let Err(error) = saved {
                break error;
            }
            assert!(
                engine.tip().unwrap() < Some(Height(400)),
                "it never stopped"
            );
        };
        assert!(matches!(stopped, Error::DiskLow { .. }), "{stopped}");

        let tip = engine.tip().unwrap();
        engine.merger.free_disk = None;
        pay(&mut engine).unwrap();
        assert!(engine.tip().unwrap() > tip);
        engine.save().unwrap();
        engine.catch_up().unwrap();
        assert!(!engine.too_many_files());
    }

    #[test]
    fn the_days_no_reorg_can_reach_are_written_and_saved() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        // 24 blocks a day.
        for block in 0..150 {
            pay_at(&mut engine, block * 3600).unwrap();
        }
        engine.finish_days().unwrap();
        engine.save().unwrap();
        drop(engine);

        // Blocks 0 to 49 are out of reach: days 0 and 1 are closed.
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        let logs = logs::Snapshot::open(dir.path()).unwrap();
        let tags = |logs: &logs::Snapshot, id| logs.is_miner(AddrId(id));
        assert!(logs.day(days::Day(1)).unwrap().is_some());
        assert!(logs.day(days::Day(2)).unwrap().is_none());
        assert!(tags(&logs, 47) && !tags(&logs, 48));

        // The open day is read again from the logs.
        for block in 150..180 {
            pay_at(&mut engine, block * 3600).unwrap();
        }
        engine.finish_days().unwrap();
        engine.save().unwrap();
        let logs = logs::Snapshot::open(dir.path()).unwrap();
        assert!(logs.day(days::Day(2)).unwrap().is_some());
        assert!(tags(&logs, 71) && !tags(&logs, 72));
    }

    #[test]
    fn reading_ahead_beside_the_writer_is_never_wrong_and_never_holds_it() {
        let hash = |number: u32| {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&number.to_be_bytes());
            hash
        };
        let key = move |number| UtxoKey {
            txid: hash(number),
            vout: 0,
        };
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        for _ in 0..150 {
            pay(&mut engine).unwrap();
        }
        engine.save().unwrap();

        // Block 10 is in the files, and block 149 is not.
        let first = engine.lookahead();
        assert_eq!(first.addr_id(&hash(10)), Some(AddrId(10)));
        assert_eq!(first.coin(&key(10)).unwrap().addr_id, AddrId(10));
        assert_eq!(first.addr_id(&hash(149)), None);
        assert_eq!(first.coin(&key(149)), None);

        let (send, receive) = std::sync::mpsc::channel::<Lookahead>();
        let reading = std::thread::spawn(move || {
            let mut found = 0;
            for ahead in receive {
                for number in (0..230).step_by(5) {
                    if let Some(addr_id) = ahead.addr_id(&hash(number)) {
                        assert_eq!(addr_id, AddrId(number));
                        found += 1;
                    }
                    if let Some(coin) = ahead.coin(&key(number)) {
                        assert_eq!(coin.addr_id, AddrId(number));
                    }
                    ahead.touch(AddrId(number));
                }
            }
            found
        });
        // Enough saves for several merges to replace files under the reads.
        for _ in 0..80 {
            pay(&mut engine).unwrap();
            engine.start_save().unwrap();
            send.send(engine.lookahead()).unwrap();
            engine.wait().unwrap();
        }
        drop(send);
        assert!(reading.join().unwrap() > 0);
        engine.wait().unwrap();

        // Its files were replaced since: it reads them still, or nothing.
        assert!(matches!(first.addr_id(&hash(10)), Some(AddrId(10)) | None));
        assert_eq!(engine.waits().memory.count + engine.waits().merges.count, 0);
        assert_eq!(engine.balance(AddrId(10)).unwrap(), 50);
    }

    #[test]
    fn a_save_that_is_done_is_told_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        assert_eq!(engine.take_saved().unwrap(), None);
        pay(&mut engine).unwrap();
        engine.merger.slow_save = Duration::from_millis(50);
        engine.start_save().unwrap();
        // Appended after the save began, so it does not hold it.
        pay(&mut engine).unwrap();

        let saved = loop {
            if let Some(saved) = engine.take_saved().unwrap() {
                break saved;
            }
        };
        assert_eq!(saved.tip, Some(Height(0)));
        assert_eq!(engine.take_saved().unwrap(), None);

        engine.save().unwrap();
        assert_eq!(engine.take_saved().unwrap().unwrap().tip, Some(Height(1)));
    }

    #[test]
    fn the_coins_keep_the_share_their_buffers_were_made_for() {
        let sizes = ram::Sizes::default();
        let shares = ram::split(1 << 30, &sizes).unwrap();

        let floor = shares.coins + shares.system + 1;
        let kept = keep_coins(shares, floor, 1 << 30).unwrap();
        assert_eq!(kept.coins, floor);
        assert_eq!(kept.system, 0);
        assert_eq!(kept.address_cache, shares.address_cache - 1);
        // Nothing is gained when the share is large enough.
        assert_eq!(keep_coins(shares, 0, 1 << 30).unwrap(), shares);

        let floor = shares.coins + shares.system + shares.address_cache + 1;
        assert!(matches!(
            keep_coins(shares, floor, 1 << 30),
            Err(Error::Ram(_))
        ));
    }
}
