#![deny(missing_docs)]

//! The storage engine (issue #59), which joins the logs, the coins and the
//! sorted tables into the one thing the sync writes and readers ask.
//!
//! So far it holds the logs only: a folder is opened, blocks are appended
//! and a save commits them. The tables follow.

use std::path::Path;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksValue;
pub use logs::{Block, BlockRecord};
use logs::{LogError, Logs};

/// Errors of the engine.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The logs failed. [`LogError::InUse`] means another writer has the
    /// folder.
    #[error(transparent)]
    Logs(#[from] LogError),
}

/// The one writer of a folder.
///
/// It holds the folder until it is dropped, so a second writer is refused at
/// once. Its reads include what is appended and not yet saved. After a call
/// that failed, open the folder again: it is then as last saved.
#[derive(Debug)]
pub struct Engine {
    logs: Logs,
}

impl Engine {
    /// Opens the folder as last saved, or creates it if there is none.
    ///
    /// What was appended after the last save is cut off.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if another writer has the folder, if it holds
    /// damaged or unlisted logs, or if a file cannot be read or written.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, Error> {
        let logs = match Logs::create(&dir) {
            Err(LogError::AlreadyExists(_)) => Logs::open(&dir)?,
            created => created?,
        };

        Ok(Self { logs })
    }

    /// Adds the next block and returns its height. It is kept by the next
    /// [`Engine::save`].
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if the block does not fit in the formats or a
    /// write fails.
    pub fn append(&mut self, block: Block<'_>) -> Result<Height, Error> {
        Ok(self.logs.append(block)?)
    }

    /// Makes everything appended so far durable, all of it or none.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if a file cannot be written or synced.
    pub fn save(&mut self) -> Result<(), Error> {
        let done = self.logs.start_commit()?.run(&[])?;
        Ok(self.logs.finish_commit(done)?)
    }

    /// The last block, or `None` if there is none.
    #[must_use]
    pub fn tip(&self) -> Option<Height> {
        self.logs.blocks().checked_sub(1).map(Height)
    }

    /// The `addr_id` the next new address gets.
    #[must_use]
    pub fn next_addr_id(&self) -> AddrId {
        AddrId(self.logs.addresses())
    }

    /// The block at `height`, or `None` above the tip.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if the record is damaged or cannot be read.
    pub fn block(&self, height: Height) -> Result<Option<BlockRecord>, Error> {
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
        Ok(self.logs.links(height, tx)?)
    }
}
