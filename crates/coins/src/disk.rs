//! The store over the files of the `sorted` crate, and how it shares its
//! byte budget with them.

use std::path::Path;

use sorted::{Fixed, Options, Store};

use crate::buffer::{self, Buffer};
use crate::{CoinStore, Error, Needs, Section};

/// The saved coins: outpoint to `addr_id` and amount.
pub type CoinsOnDisk = Store<Fixed<36, 12>>;

/// The saved balances: `addr_id` to balance.
pub type BalancesOnDisk = Store<Fixed<4, 8>>;

impl CoinStore<CoinsOnDisk, BalancesOnDisk> {
    /// The bytes needed for `coins` unspent coins and `balances` addresses
    /// that hold some, with up to `changes` coins changing between two
    /// flushes.
    #[must_use]
    pub fn needs(coins: u64, balances: u64, changes: usize) -> Needs {
        let buffer = crate::buffer_needs(changes);
        // A save writes a full buffer, however few rows are saved.
        let rows = buffer::changes_in(buffer::block_bytes());
        let coins = CoinsOnDisk::needs(&Options::hashes(), coins.max(rows));
        let balances = BalancesOnDisk::needs(&Options::ids(), balances.max(rows));

        Needs {
            min: buffer.min + coins.minimum + balances.minimum,
            wanted: buffer.wanted + coins.wanted + balances.wanted,
        }
    }

    /// Opens both tables in `dir` as `section` has them, and deletes the
    /// files a crash left there. `section` must be the one the list holds.
    ///
    /// Since it deletes files, only the writer may call it. A reader must
    /// never open the coins this way.
    ///
    /// Of `budget` bytes, each of the two buffers takes room for `changes`
    /// changed coins, but no more than a quarter, and never less than one
    /// block of the largest size. The tables share the rest: their block indexes
    /// and what a flush or merge collects come first, then the filters of
    /// the coins. The split follows the tables as they grow.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BudgetTooSmall`] if the two buffers, the indexes
    /// and what a save of a full buffer collects do not fit, or an error if a table cannot be opened.
    pub fn open(dir: &Path, section: &Section, budget: u64, changes: usize) -> Result<Self, Error> {
        let smallest = buffer::block_bytes();
        let planned = buffer::bytes_for(changes).min(budget / 4).max(smallest);
        let too_small = |needed| Error::BudgetTooSmall { budget, needed };

        // No filters, so this loads the indexes and nothing else.
        let options = Options {
            ram_bytes: u64::MAX,
            ..Options::ids()
        };
        let mut balances = BalancesOnDisk::open(&dir.join("balances"), &section.balances, options)?;
        let dir_of_coins = dir.join("coins");
        let open_coins = |ram_bytes| {
            let options = Options {
                ram_bytes,
                ..Options::hashes()
            };
            CoinsOnDisk::open(&dir_of_coins, &section.coins, options)
        };
        let beside = balances.held_bytes() + 2 * smallest;
        let mut coins = match open_coins(budget.saturating_sub(beside)) {
            // Not even the indexes fit. With room for them alone, the whole
            // amount that is missing can be told below.
            Err(sorted::Error::Share { needed, .. }) => open_coins(needed)?,
            opened => opened?,
        };

        // What each table needs to save a full buffer of this size.
        let needs = |buffer| {
            let rows = buffer::changes_in(buffer);
            (balances.minimum_bytes(rows), coins.minimum_bytes(rows))
        };
        let (mut balance_bytes, coin_bytes) = needs(planned);
        let spare_bytes = budget.saturating_sub(balance_bytes + coin_bytes);
        let mut taken = buffer::taken_from(planned.min(spare_bytes / 2)).unwrap_or(0);
        if taken < smallest {
            let coin_bytes;
            (balance_bytes, coin_bytes) = needs(smallest);
            let needed = balance_bytes + coin_bytes + 2 * smallest;
            if budget < needed {
                return Err(too_small(needed));
            }
            taken = smallest;
        }
        // Before the buffers are made, so that the filters make room.
        coins.set_ram_bytes(budget - 2 * taken - balance_bytes)?;
        balances.set_ram_bytes(balance_bytes)?;
        let too_small_for_both = || too_small(2 * smallest);
        let buffer = Buffer::new(taken).ok_or_else(too_small_for_both)?;
        let spare = Buffer::new(taken).ok_or_else(too_small_for_both)?;
        coins.sweep()?;
        balances.sweep()?;

        Ok(Self::with(
            coins,
            balances,
            section.replay_from,
            (buffer, spare),
            Some(budget - 2 * taken),
        ))
    }
}
