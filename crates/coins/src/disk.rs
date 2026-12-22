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
        // A flush writes up to `changes` rows, however few are saved.
        let changes_rows = changes as u64;
        let coins = CoinsOnDisk::needs(&Options::hashes(), coins.max(changes_rows));
        let balances = BalancesOnDisk::needs(&Options::ids(), balances.max(changes_rows));

        Needs {
            min: buffer.min + coins.minimum + balances.minimum,
            wanted: buffer.wanted + coins.wanted + balances.wanted,
        }
    }

    /// Opens both tables in `dir` as `section` has them, and deletes the
    /// files a crash left there. `section` must be the one the list holds.
    ///
    /// Of `budget` bytes, the buffer takes room for `changes` changed coins,
    /// but no more than half. The tables share the rest: their block indexes
    /// and what a flush or merge collects come first, then the filters of
    /// the coins. The split follows the tables as they grow.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BudgetTooSmall`] if the indexes, one flush and the
    /// smallest buffer do not fit, or an error if a table cannot be opened.
    pub fn open(dir: &Path, section: &Section, budget: u64, changes: usize) -> Result<Self, Error> {
        let planned = buffer::bytes_for(changes)
            .min(budget / 2)
            .max(buffer::MIN_BYTES);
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
        let beside = balances.held_bytes() + buffer::MIN_BYTES;
        let mut coins = match open_coins(budget.saturating_sub(beside)) {
            // Not even the indexes fit. With room for them alone, the whole
            // amount that is missing can be told below.
            Err(sorted::Error::Share { needed, .. }) => open_coins(needed)?,
            opened => opened?,
        };

        let balance_bytes = balances.minimum_bytes(changes as u64);
        let least = balance_bytes + coins.minimum_bytes(changes as u64);
        let taken = buffer::taken_from(planned.min(budget.saturating_sub(least)))
            .ok_or_else(|| too_small(least + buffer::MIN_BYTES))?;
        // Before the buffer is made, so that the filters make room for it.
        coins.set_ram_bytes(budget - taken - balance_bytes)?;
        balances.set_ram_bytes(balance_bytes)?;
        let buffer = Buffer::new(taken).ok_or_else(|| too_small(least + buffer::MIN_BYTES))?;
        coins.sweep()?;
        balances.sweep()?;

        Ok(Self {
            coins,
            balances,
            buffer,
            next: section.replay_from,
            replay_from: section.replay_from,
            table_bytes: Some(budget - taken),
        })
    }
}
