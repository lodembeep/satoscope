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

/// Picks a merge that a save of a full buffer still fits beside, of those
/// whose size on the disk `accept` takes. The table with more runs is looked
/// at first.
pub(crate) fn prepare<C: FixedTable<36, 12>, B: FixedTable<4, 8>>(
    coins: &mut C,
    balances: &mut B,
    table_bytes: Option<u64>,
    buffer: &Buffer,
    accept: &mut dyn FnMut(u64) -> bool,
) -> Result<Option<Merge<C, B>>, Error> {
    share_memory(coins, balances, table_bytes, buffer, (0, 0))?;
    // A merge's memory is set aside when it is picked. A save must not fail
    // for want of what it took, so one that leaves a full buffer's save no
    // room is given up.
    let full = (buffer.holds(), buffer.holds());
    let balances_first = balances.most_runs() > coins.most_runs();
    let mut short = None;
    for balances_turn in [balances_first, !balances_first] {
        let merge = if balances_turn {
            balances.prepare_merge()?.map(Merge::<C, B>::Balances)
        } else {
            coins.prepare_merge()?.map(Merge::Coins)
        };
        let Some(merge) = merge else { continue };
        if !accept(merge.bytes()) {
            continue;
        }
        // One that does not fit is dropped, and the other table is tried.
        match share_memory(coins, balances, table_bytes, buffer, full) {
            Ok(()) => return Ok(Some(merge)),
            Err(error) => short = Some(error),
        }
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
