//! A save of the frozen changes, which holds the tables while it runs.

use std::sync::Arc;

use codec::primitives::Height;
use sorted::FixedTable;

use crate::buffer::Buffer;
use crate::{Error, Section, share_memory};

/// The changes [`crate::CoinStore::freeze`] set aside, and the tables to
/// write them to. It can go to another thread. There: [`Save::write`], store
/// [`Save::section`], then [`Save::committed`]. Then give it back to
/// [`crate::CoinStore::finish`], whether or not it worked.
///
/// A save that is dropped takes the tables with it: the store then reads on,
/// but saves no more until it is opened again.
#[derive(Debug)]
pub struct Save<C, B> {
    coins: C,
    balances: B,
    changes: Arc<Buffer>,
    /// Height of the first block that `changes` does not hold.
    height: Height,
    table_bytes: Option<u64>,
    written: bool,
}

impl<C: FixedTable<36, 12>, B: FixedTable<4, 8>> Save<C, B> {
    pub(crate) fn new(
        (coins, balances): (C, B),
        changes: Arc<Buffer>,
        height: Height,
        table_bytes: Option<u64>,
    ) -> Self {
        Self {
            coins,
            balances,
            changes,
            height,
            table_bytes,
            written: false,
        }
    }

    /// Writes the changes to the tables.
    ///
    /// # Errors
    ///
    /// Returns an error if a table cannot be written. One table may be
    /// written and the other not, so there is no section to commit then.
    /// Writing again is safe.
    pub fn write(&mut self) -> Result<(), Error> {
        share_memory(
            &mut self.coins,
            &mut self.balances,
            self.table_bytes,
            &self.changes,
            (self.changes.coins.len(), self.changes.balances.len()),
        )?;
        self.changes.write(&mut self.coins, &mut self.balances)?;
        self.written = true;

        Ok(())
    }

    /// Does one step of merging, once the changes are written. Says whether
    /// there was anything to do, in which case there is a new section.
    ///
    /// # Errors
    ///
    /// Returns an error if a table cannot be read or written.
    pub fn merge_step(&mut self) -> Result<bool, Error> {
        if !self.written {
            return Ok(false);
        }
        share_memory(
            &mut self.coins,
            &mut self.balances,
            self.table_bytes,
            &self.changes,
            (0, 0),
        )?;

        Ok(self.coins.merge_step()? || self.balances.merge_step()?)
    }

    /// What the list has to hold once the changes are written.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsaved`] if they are not.
    pub fn section(&self) -> Result<Section, Error> {
        if !self.written {
            return Err(Error::Unsaved);
        }

        Ok(Section::of(&self.coins, &self.balances, self.height))
    }

    /// Lets the tables delete the files that `stored`, the section now in
    /// the list, no longer names.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be deleted.
    pub fn committed(&mut self, stored: &Section) -> Result<(), Error> {
        self.coins.committed(&stored.coins)?;
        self.balances.committed(&stored.balances)?;

        Ok(())
    }

    pub(crate) fn into_tables(self) -> (C, B, bool) {
        (self.coins, self.balances, self.written)
    }
}
