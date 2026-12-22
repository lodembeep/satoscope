#![deny(missing_docs)]

//! The storage engine (issue #59), which joins the logs, the coins and the
//! sorted tables into the one thing the sync writes and readers ask.
//!
//! So far it holds blocks, links, addresses and their history. Coins, days,
//! reorgs and readers follow.

mod tables;

pub mod ram;

use std::path::Path;

pub use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksValue;
use codec::records::threads::{ThreadsKey, ThreadsValue};
pub use logs::{Block, BlockRecord};
use logs::{LogError, Logs};
use tables::Tables;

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

    /// The logs lack a block they say they have.
    #[error("the logs lack block {0}")]
    Missing(u32),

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

/// The one writer of a folder.
///
/// It holds the folder until it is dropped, so a second writer is refused at
/// once. Its reads include what is appended and not yet saved. After a write
/// that failed it takes no more and answers no reads, since it may hold half
/// of that write: open the folder again, and it is as last saved.
pub struct Engine {
    logs: Logs,
    tables: Tables,
    failed: bool,
}

impl Engine {
    /// Opens the folder as last saved, or creates it if there is none.
    ///
    /// What was appended after the last save is cut off.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if another writer has the folder, and an
    /// error if it holds damaged or unlisted logs or tables, or if a file
    /// cannot be read or written.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, Error> {
        let dir = dir.as_ref();
        let logs = match Logs::create(dir) {
            Err(LogError::AlreadyExists(_)) => Logs::open(dir)?,
            created => created?,
        };
        let tables = Tables::open(dir, &logs)?;

        Ok(Self {
            logs,
            tables,
            failed: false,
        })
    }

    /// Adds the next block and returns its height. It is kept by the next
    /// [`Engine::save`].
    ///
    /// Its new addresses get the ids from [`Engine::next_addr_id`] on, in
    /// order.
    ///
    /// # Errors
    ///
    /// Returns an error, and takes no more blocks, if the block does not fit
    /// what is there or a write fails.
    pub fn append(&mut self, block: Block<'_>) -> Result<Height, Error> {
        self.write(|engine| engine.add(block))
    }

    /// Makes everything appended so far durable, all of it or none.
    ///
    /// # Errors
    ///
    /// Returns an error, and takes no more blocks, if a file cannot be
    /// written or synced.
    pub fn save(&mut self) -> Result<(), Error> {
        self.write(|engine| {
            let sections = engine.tables.write(&engine.logs)?;
            let done = engine.logs.start_commit()?.run(&sections)?;
            engine.logs.finish_commit(done)?;
            engine.tables.committed(&sections)
        })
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
        let height = Height(self.logs.blocks());
        let first = self.next_addr_id();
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
        let rows = self.tables.rows_of(height, block.links)?;

        let new_addresses = block.new_addresses;
        self.logs.append(block)?;
        self.tables.add_addresses(first, new_addresses);
        self.tables.add_rows(rows);

        Ok(height)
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
    /// Returns an error if the table is damaged or cannot be read.
    pub fn balance(&self, addr_id: AddrId) -> Result<u64, Error> {
        self.usable()?;
        Ok(self
            .tables
            .last(addr_id)?
            .map_or(0, |(_, value)| value.balance))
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

    #[test]
    fn the_last_addr_id_is_never_handed_out() {
        // The ids are below the count, so `u32::MAX` is not one of them.
        assert_eq!(after(u32::MAX - 1, 1).unwrap(), u32::MAX);
        assert!(matches!(after(u32::MAX - 1, 2), Err(Error::AddrIdsFull)));
        assert!(matches!(after(u32::MAX, 1), Err(Error::AddrIdsFull)));
    }
}
