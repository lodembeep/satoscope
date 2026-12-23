//! The engine as another program reads it: a [`Reader`] beside the writer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksValue;
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::{Decode, Encode};
use logs::{BlockRecord, LogError, Snapshot};
use sorted::{AddrDict, Fixed, History, Options, Table};

use crate::days::{self, Bucket, BucketError, Day, EdgeBucket, Level};
use crate::tables::{ADDRESSES, HISTORY, Tables};
use crate::unspent::COINS;
use crate::{Error, rows_in};

/// How often it starts over when the writer changes the files while they are
/// opened.
const TRIES: u32 = 100;

/// The names of the four tables' folders.
const TABLES: [&str; 4] = ["history", "addresses", "coins", "balances"];

/// The engine's folder as last saved, to read while a writer goes on, in
/// this process or another. It locks, creates, changes and deletes nothing.
///
/// It answers as of one save until [`Reader::refresh`]. After a reorg every
/// answer is [`logs::LogError::Reorged`] until then. The files the writer
/// deletes meanwhile take disk space for as long as the reader holds them.
pub struct Reader {
    dir: PathBuf,
    ram_bytes: u64,
    logs: Snapshot,
    tables: Tables,
    coins: sorted::Snapshot<Fixed<36, 12>>,
    balances: sorted::Snapshot<Fixed<4, 8>>,
    /// What the blocks past the coin tables did to each coin they name.
    newer: HashMap<UtxoKey, Option<UtxoValue>>,
}

impl Reader {
    /// Opens the folder to read, keeping the block indexes and filters of
    /// the tables within `ram_bytes`. The newest blocks, which are in no
    /// table yet, are read from the logs into memory beside that.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if the logs are not there, are damaged, or
    /// kept changing, and an error if the tables are damaged or their
    /// indexes do not fit.
    pub fn open(dir: impl AsRef<Path>, ram_bytes: u64) -> Result<Self, Error> {
        Self::at(dir.as_ref(), ram_bytes, None)
    }

    /// Takes in what the writer has saved since, opening again only the
    /// tables that changed. On an error it stays as it was.
    ///
    /// # Errors
    ///
    /// As [`Reader::open`].
    pub fn refresh(&mut self) -> Result<(), Error> {
        *self = Self::at(&self.dir, self.ram_bytes, Some(self))?;

        Ok(())
    }

    fn at(dir: &Path, ram_bytes: u64, old: Option<&Self>) -> Result<Self, Error> {
        for _ in 0..TRIES {
            match Self::load(dir, ram_bytes, old) {
                // The writer committed or cut in between.
                Err(Error::Tables(sorted::Error::Gone(_)) | Error::Logs(LogError::Reorged)) => {}
                loaded => return loaded,
            }
        }

        Err(LogError::ListChanged.into())
    }

    fn load(dir: &Path, ram_bytes: u64, old: Option<&Self>) -> Result<Self, Error> {
        let logs = Snapshot::open(dir)?;
        let part = |logs: &Snapshot, part| {
            let section = logs.sections().iter().find(|section| section.part == part);
            section.map(|section| (section.replay_from, section.bytes.clone()))
        };
        let (history_from, history) = part(&logs, HISTORY).unwrap_or_default();
        let (addresses_from, addresses) = part(&logs, ADDRESSES).unwrap_or_default();
        let coins = match part(&logs, COINS) {
            Some((from, bytes)) => coins::Section::from_bytes(Height(from), &bytes)?,
            None => coins::Section::empty(),
        };

        // Each table's share of the memory goes by its size.
        let folder = dir.join("tables");
        let sizes = TABLES.map(|table| rows_in(&folder.join(table), 1) + 1);
        let total: u128 = sizes.iter().map(|&size| u128::from(size)).sum();
        let share = |table: usize| {
            let share = u128::from(ram_bytes) * u128::from(sizes[table]) / total;
            u64::try_from(share).unwrap_or(u64::MAX)
        };

        // A table that has not changed stays open.
        let old_bytes = |id| {
            old.and_then(|old| part(&old.logs, id))
                .map(|(_, bytes)| bytes)
        };
        let old_coins = old.and_then(|old| {
            let (from, bytes) = part(&old.logs, COINS)?;
            coins::Section::from_bytes(Height(from), &bytes).ok()
        });
        let history_table = match old {
            Some(old) if old_bytes(HISTORY).as_ref() == Some(&history) => old.tables.history_view(),
            _ => open::<History>(&folder.join(TABLES[0]), &history, Options::ids(), share(0))?,
        };
        let addresses_table = match old {
            Some(old) if old_bytes(ADDRESSES).as_ref() == Some(&addresses) => {
                old.tables.addresses_view()
            }
            _ => open::<AddrDict>(
                &folder.join(TABLES[1]),
                &addresses,
                Options::hashes(),
                share(1),
            )?,
        };
        let coins_table = match (old, &old_coins) {
            (Some(old), Some(before)) if before.coins == coins.coins => old.coins.clone(),
            _ => open(
                &folder.join(TABLES[2]),
                &coins.coins,
                Options::hashes(),
                share(2),
            )?,
        };
        let balances_table = match (old, &old_coins) {
            (Some(old), Some(before)) if before.balances == coins.balances => old.balances.clone(),
            _ => open(
                &folder.join(TABLES[3]),
                &coins.balances,
                Options::ids(),
                share(3),
            )?,
        };

        let tables = Tables::reader(history_table, addresses_table, history_from, addresses_from);
        let mut reader = Self {
            dir: dir.to_path_buf(),
            ram_bytes,
            logs,
            tables,
            coins: coins_table,
            balances: balances_table,
            newer: HashMap::new(),
        };
        reader.replay(coins.replay_from.0)?;

        Ok(reader)
    }

    /// Reads the blocks that are not in the tables.
    fn replay(&mut self, coins_from: u32) -> Result<(), Error> {
        let (history_from, addresses_from) = self.tables.replay_from();
        let from = history_from.min(addresses_from).min(coins_from);

        for height in from..self.logs.blocks() {
            let height = Height(height);
            let missing = || Error::Missing(height.0);
            if height.0 >= addresses_from {
                let record = self.logs.block(height)?.ok_or_else(missing)?;
                let new = self.logs.new_addresses(height)?.ok_or_else(missing)?;
                self.tables.add_addresses(record.first_addr_id, &new);
            }
            if height.0 >= history_from {
                let links = self.logs.links_block(height)?.ok_or_else(missing)?;
                let rows = self.tables.rows_of(height, &links)?;
                self.tables.add_rows(rows);
            }
            if height.0 >= coins_from {
                let coins = self.logs.coins(height)?.ok_or_else(missing)?;
                for (key, coin) in coins.created {
                    self.newer.insert(key, Some(coin));
                }
                for (key, _) in coins.spent {
                    self.newer.insert(key, None);
                }
            }
        }

        Ok(())
    }

    /// `answer`, unless a reorg has made it wrong.
    fn checked<T>(&self, answer: T) -> Result<T, Error> {
        self.logs.check()?;

        Ok(answer)
    }

    /// The height of the last block, or `None` if there is none.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] after a reorg, as every answer below does.
    pub fn tip(&self) -> Result<Option<Height>, Error> {
        self.checked(self.logs.blocks().checked_sub(1).map(Height))
    }

    /// The `addr_id` the next new address gets: all below it are taken.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] after a reorg.
    pub fn next_addr_id(&self) -> Result<AddrId, Error> {
        self.checked(AddrId(self.logs.addresses()))
    }

    /// The `addr_id` of a script hash, or `None` if it has none.
    ///
    /// # Errors
    ///
    /// Returns an error if the table cannot be read, or after a reorg.
    pub fn addr_id(&self, script_hash: &[u8; 32]) -> Result<Option<AddrId>, Error> {
        let addr_id = self.tables.addr_id(script_hash)?;

        self.checked(addr_id)
    }

    /// The balance of an address, zero if it holds no coin.
    ///
    /// # Errors
    ///
    /// Returns an error if a table cannot be read, or after a reorg.
    pub fn balance(&self, addr_id: AddrId) -> Result<u64, Error> {
        let balance = if let Some((_, value)) = self.tables.unsaved_last(addr_id) {
            value.balance
        } else {
            let row = self.balances.get(&addr_id.encode())?;
            row.map_or(0, u64::from_be_bytes)
        };

        self.checked(balance)
    }

    /// The transactions of an address with its balance after each, oldest
    /// first.
    ///
    /// # Errors
    ///
    /// Returns an error if the history cannot be read, or after a reorg.
    pub fn history(&self, addr_id: AddrId) -> Result<Vec<(ThreadsKey, ThreadsValue)>, Error> {
        let rows = self.tables.history(addr_id)?;

        self.checked(rows)
    }

    /// An unspent coin, or `None` if it is unknown or spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the coins cannot be read, or after a reorg.
    pub fn coin(&self, key: &UtxoKey) -> Result<Option<UtxoValue>, Error> {
        let coin = if let Some(&coin) = self.newer.get(key) {
            coin
        } else {
            let row = self.coins.get(&key.encode())?;
            row.map(|row| UtxoValue::decode(&row))
                .transpose()
                .map_err(coins::Error::from)?
        };

        self.checked(coin)
    }

    /// The block at a height.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if it cannot be read, or after a reorg.
    pub fn block(&self, height: Height) -> Result<Option<BlockRecord>, Error> {
        Ok(self.logs.block(height)?)
    }

    /// The addresses and amounts of a transaction.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if it cannot be read, or after a reorg.
    pub fn links(&self, height: Height, tx: TxIndex) -> Result<Option<LinksValue>, Error> {
        Ok(self.logs.links(height, tx)?)
    }

    /// The counts of the bucket of `level` that holds `day`, of the days
    /// written.
    ///
    /// # Errors
    ///
    /// As [`days::bucket`].
    pub fn bucket(&self, level: Level, day: Day) -> Result<Bucket, BucketError> {
        days::bucket(&self.logs, level, day)
    }

    /// The links between addresses of the bucket of `level` that holds
    /// `day`, of the days written.
    ///
    /// # Errors
    ///
    /// As [`days::edges`].
    pub fn edges(&self, level: Level, day: Day) -> Result<EdgeBucket, BucketError> {
        days::edges(&self.logs, level, day)
    }

    /// Whether the address mined, as of the last day written.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] after a reorg.
    pub fn is_miner(&self, addr_id: AddrId) -> Result<bool, Error> {
        self.checked(self.logs.is_miner(addr_id))
    }
}

/// One table as `section` names it, to read only.
fn open<T: Table>(
    dir: &Path,
    section: &[u8],
    options: Options,
    ram_bytes: u64,
) -> Result<sorted::Snapshot<T>, Error> {
    // A folder without a save has no tables yet.
    let options = Options {
        ram_bytes,
        ..options
    };

    Ok(sorted::Snapshot::open(dir, section, options)?)
}
