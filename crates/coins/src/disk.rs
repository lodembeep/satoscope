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
        let coins = CoinsOnDisk::needs(&Options::hashes(), coins);
        let balances = BalancesOnDisk::needs(&Options::ids(), balances);

        Needs {
            min: buffer.min + coins.minimum + balances.minimum,
            wanted: buffer.wanted + coins.wanted + balances.wanted,
        }
    }

    /// Opens both tables in `dir` as `section` has them, and deletes the
    /// files a crash left there. `section` must be the one the list holds.
    ///
    /// Of `budget` bytes, the buffer takes room for `changes` changed coins,
    /// but no more than half. The rest goes to the tables' block indexes,
    /// which are always loaded, and then to the filters of the coins.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BudgetTooSmall`] if the indexes and the smallest
    /// buffer do not fit, or an error if a table cannot be opened.
    pub fn open(dir: &Path, section: &Section, budget: u64, changes: usize) -> Result<Self, Error> {
        let planned = buffer::bytes_for(changes)
            .min(budget / 2)
            .max(buffer::MIN_BYTES);
        let options = Options {
            ram_bytes: budget.saturating_sub(planned),
            ..Options::hashes()
        };
        let coins = CoinsOnDisk::open(&dir.join("coins"), &section.coins, options)?;
        // No filters, so its share only has to hold its indexes.
        let balances = Options {
            ram_bytes: budget,
            ..Options::ids()
        };
        let balances = BalancesOnDisk::open(&dir.join("balances"), &section.balances, balances)?;

        // Indexes that take more than their share come out of the buffer.
        let held = coins.held_bytes() + balances.held_bytes();
        let buffer =
            Buffer::new(planned.min(budget.saturating_sub(held))).ok_or(Error::BudgetTooSmall {
                budget,
                needed: held + buffer::MIN_BYTES,
            })?;
        coins.sweep()?;
        balances.sweep()?;

        Ok(Self {
            coins,
            balances,
            buffer,
            next: section.replay_from,
            replay_from: section.replay_from,
        })
    }
}
