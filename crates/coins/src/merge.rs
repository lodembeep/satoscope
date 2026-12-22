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
    let merge = if let Some(merge) = coins.prepare_merge()? {
        Merge::Coins(merge)
    } else if let Some(merge) = balances.prepare_merge()? {
        Merge::Balances(merge)
    } else {
        return Ok(None);
    };
    // Its memory is set aside now. A save must not fail for want of what it
    // took, so an error here gives the merge up.
    let full = (buffer.holds(), buffer.holds());
    share_memory(coins, balances, table_bytes, buffer, full)?;

    Ok(Some(merge))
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
