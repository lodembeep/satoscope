//! Merges of the two saved tables, run while blocks and saves go on.

use sorted::FixedTable;

use crate::buffer::Buffer;
use crate::{Error, share_memory};

/// A merge of one of the two tables, picked and not yet run. Dropping it
/// gives it up.
pub enum Merge<C: FixedTable<36, 12>, B: FixedTable<4, 8>> {
    /// Of the coins.
    Coins(C::Merge),
    /// Of the balances.
    Balances(B::Merge),
}

/// A merge that has run, to be installed where the tables are: in the
/// [`crate::CoinStore`], or in the [`crate::Save`] that has them.
pub enum Merged<C: FixedTable<36, 12>, B: FixedTable<4, 8>> {
    /// Of the coins.
    Coins(C::Merged),
    /// Of the balances.
    Balances(B::Merged),
}

impl<C: FixedTable<36, 12>, B: FixedTable<4, 8>> Merge<C, B> {
    /// The most free disk space it takes.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        match self {
            Self::Coins(merge) => C::merge_bytes(merge),
            Self::Balances(merge) => B::merge_bytes(merge),
        }
    }

    /// Writes the merged files, on any thread.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or written.
    pub fn run(self) -> Result<Merged<C, B>, Error> {
        Ok(match self {
            Self::Coins(merge) => Merged::Coins(C::run_merge(merge)?),
            Self::Balances(merge) => Merged::Balances(B::run_merge(merge)?),
        })
    }
}

/// Picks a merge that a save of a full buffer still fits beside.
pub(crate) fn prepare<C: FixedTable<36, 12>, B: FixedTable<4, 8>>(
    coins: &mut C,
    balances: &mut B,
    table_bytes: Option<u64>,
    buffer: &Buffer,
) -> Result<Option<Merge<C, B>>, Error> {
    share_memory(coins, balances, table_bytes, buffer, (0, 0))?;
    // A merge's memory is set aside when it is picked. A save must not fail
    // for want of what it took, so one that leaves a full buffer's save no
    // room is given up.
    let full = (buffer.holds(), buffer.holds());
    let mut short = None;
    if let Some(merge) = coins.prepare_merge()? {
        match share_memory(coins, balances, table_bytes, buffer, full) {
            Ok(()) => return Ok(Some(Merge::Coins(merge))),
            Err(error) => short = Some(error),
        }
    }
    // The smaller table's merge may fit where the other's did not.
    if let Some(merge) = balances.prepare_merge()? {
        share_memory(coins, balances, table_bytes, buffer, full)?;
        return Ok(Some(Merge::Balances(merge)));
    }

    short.map_or(Ok(None), Err)
}

pub(crate) fn install<C: FixedTable<36, 12>, B: FixedTable<4, 8>>(
    coins: &mut C,
    balances: &mut B,
    table_bytes: Option<u64>,
    buffer: &Buffer,
    merged: Merged<C, B>,
) -> Result<(), Error> {
    share_memory(coins, balances, table_bytes, buffer, (0, 0))?;
    match merged {
        Merged::Coins(merged) => coins.install(merged)?,
        Merged::Balances(merged) => balances.install(merged)?,
    }

    Ok(())
}
