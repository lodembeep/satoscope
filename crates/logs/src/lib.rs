#![deny(missing_docs)]

//! The logs of the storage engine (issue #59): data that only grows, and
//! the list that says how far it is good.
//!
//! - `list`: what is valid. It is replaced by a rename, which is the only
//!   commit point of the whole engine.
//! - `blocks.log`: one fixed-size record per block, at its height.
//! - `links.log`: one frame per block, with a row per transaction.
//! - `days.log`: the frames of each finished day: its links between
//!   addresses and big transactions, then its activity counts and miners.
//! - `addrs/`: the script hash of each address, at its `addr_id`.
//! - `coins/`: one frame per block, with the coins it created and spent.
//!
//! - `lock`: held by the writer.
//!
//! There is one writer, [`Logs`], and any number of readers in any process.
//! A second writer is refused at once with [`LogError::InUse`]. A reader
//! takes a [`Snapshot`] of what is committed, takes no lock and never waits,
//! and the writer never waits for it. The list counts the times the logs
//! were cut: a reader looks at the count after each read, and throws away
//! what it read if it moved. Every read is checked against a checksum, so
//! damage is an error and never data.
//!
//! A save does not hold up appending: [`Logs::start_commit`], then
//! [`Commit::run`] on any thread, then [`Logs::finish_commit`].

use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};

mod frames;
mod segments;
mod snapshot;
mod store;

#[cfg(test)]
mod tests;

pub use frames::{BlockRecord, Coins, DayLinks, DayRecord, Section};
pub use snapshot::Snapshot;
pub use store::{Block, Commit, Committed, DayWriter, Logs, WrittenDay};

/// Errors of the logs.
#[derive(Debug)]
pub enum LogError {
    /// A file operation failed.
    Io(std::io::Error),

    /// Bytes of a file are not what was written.
    Damaged {
        /// The file, from the logs' directory.
        file: String,
        /// Where in its log.
        offset: u64,
        /// What is wrong.
        what: &'static str,
    },

    /// A log ends before the list says it does.
    TooShort {
        /// The file, from the logs' directory.
        file: String,
        /// Bytes its log should hold.
        expected: u64,
        /// Bytes its log holds.
        actual: u64,
    },

    /// There are logs but no list to say what of them is good.
    NoList(PathBuf),

    /// The directory to create logs in already holds some.
    AlreadyExists(PathBuf),

    /// There is no block at this height.
    NoBlock {
        /// The height.
        height: u32,
    },

    /// A cut would go further back than a reorg may.
    TooDeep {
        /// The height that was to be the last block.
        height: u32,
    },

    /// A cut would remove a block that a written day counts, or the block
    /// after it, which ended that day.
    BelowDays {
        /// The height that was to be the last block.
        to: u32,
        /// The last block the days count.
        mark: u32,
    },

    /// Another writer has the logs open.
    InUse(PathBuf),

    /// A save is under way, or one failed and the logs must be opened
    /// again.
    Committing,

    /// The writer kept changing the list while a reader opened the logs:
    /// try again.
    ListChanged,

    /// A cut would leave a part holding blocks or addresses that the logs
    /// would no longer have, or leave out a part that the last list had.
    PartRefusesCut {
        /// The part.
        part: u8,
        /// What it holds.
        what: &'static str,
    },

    /// A part's section does not fit the logs, or is missing although the
    /// last list had one.
    Section {
        /// The part.
        part: u8,
        /// What is wrong.
        what: &'static str,
    },

    /// A day cannot be written.
    Day(&'static str),

    /// What was asked for has been deleted, since no part needed it.
    NotKept {
        /// The log.
        log: &'static str,
        /// The block asked for.
        height: u32,
    },

    /// The snapshot is from before a reorg: take a new one.
    Reorged,

    /// Something does not fit in the formats.
    Full(&'static str),
}

impl LogError {
    fn damaged(file: impl Into<String>, offset: u64, what: &'static str) -> Self {
        Self::Damaged {
            file: file.into(),
            offset,
            what,
        }
    }
}

impl fmt::Display for LogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "log file error: {error}"),
            Self::Damaged { file, offset, what } => {
                write!(f, "{file} is damaged at byte {offset}: {what}")
            }
            Self::TooShort {
                file,
                expected,
                actual,
            } => write!(
                f,
                "{file} is damaged: the log holds {actual} bytes of the {expected} written"
            ),
            Self::NoList(dir) => write!(f, "{} holds logs but no list", dir.display()),
            Self::AlreadyExists(dir) => write!(f, "{} already holds logs", dir.display()),
            Self::NoBlock { height } => write!(f, "there is no block at height {height}"),
            Self::TooDeep { height } => write!(
                f,
                "cannot cut back to block {height}: a reorg cannot go that deep"
            ),
            Self::BelowDays { to, mark } => write!(
                f,
                "cannot cut back to block {to}: the days count the blocks up to {mark}, \
                 and the block after them ended their last day"
            ),
            Self::InUse(dir) => write!(f, "{} already has a writer", dir.display()),
            Self::Committing => write!(
                f,
                "a save is under way, or one failed and the logs must be opened again"
            ),
            Self::ListChanged => write!(f, "the logs changed while being opened: try again"),
            Self::PartRefusesCut { part, what } => {
                write!(f, "cannot cut the logs back, part {part} refuses: {what}")
            }
            Self::Section { part, what } => write!(f, "the section of part {part}: {what}"),
            Self::Day(what) => write!(f, "cannot write the day: {what}"),
            Self::NotKept { log, height } => {
                write!(f, "{log} no longer holds block {height}")
            }
            Self::Reorged => write!(f, "the chain was reorganized: take a new snapshot"),
            Self::Full(what) => write!(f, "too many {what} for the log formats"),
        }
    }
}

impl std::error::Error for LogError {}

impl From<std::io::Error> for LogError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// Makes the files created, renamed and deleted in `dir` durable.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}
