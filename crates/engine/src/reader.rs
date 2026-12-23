//! The engine as another program reads it: a [`Reader`] beside the writer.

use crate::clusters::{Groups, GroupsError};
use crate::grouping::{FOLDER, Listed};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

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
///
/// The block indexes and filters of the tables stay within the RAM given,
/// also while it takes in a save. The newest blocks, which are in no table
/// yet, are read from the logs into memory beside that, and are there twice
/// while it takes in a save. The grouping of addresses keeps nothing in
/// memory: each question reads the pages it needs.
pub struct Reader {
    dir: PathBuf,
    ram_bytes: u64,
    logs: Snapshot,
    tables: Tables,
    coins: sorted::Snapshot<Fixed<36, 12>>,
    balances: sorted::Snapshot<Fixed<4, 8>>,
    /// What the blocks past the coin tables did to each coin they name.
    newer: HashMap<UtxoKey, Option<UtxoValue>>,
    /// The grouping of addresses the list names, its files held open.
    grouping: Option<(Listed, Arc<Groups>)>,
}

impl Reader {
    /// Opens the folder to read, keeping the block indexes and filters of
    /// the tables within `ram_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if the logs are not there, are damaged, or
    /// kept changing, and an error if the tables are damaged or their
    /// indexes do not fit.
    pub fn open(dir: impl AsRef<Path>, ram_bytes: u64) -> Result<Self, Error> {
        let reader = Self::at(dir.as_ref(), ram_bytes, None)?;
        reader.share_out()?;

        Ok(reader)
    }

    /// Takes in what the writer has saved since, opening only the files it
    /// does not have open. On an error it stays on the save it was on.
    ///
    /// The new block indexes are read while the old save is still open, so
    /// the old filters are dropped first where the two do not fit together.
    ///
    /// # Errors
    ///
    /// As [`Reader::open`]. [`sorted::Error::Share`] here means that the
    /// new indexes do not fit beside the old ones: drop this reader and open
    /// another to take the save in. If only a filter of the new save cannot
    /// be read, the save is taken in all the same, and the error returned.
    pub fn refresh(&mut self) -> Result<(), Error> {
        let mut loaded = Self::at(&self.dir, self.ram_bytes, Some(self));
        if matches!(loaded, Err(Error::Tables(sorted::Error::Share { .. }))) {
            self.drop_filters()?;
            loaded = Self::at(&self.dir, self.ram_bytes, Some(self));
        }
        match loaded {
            Ok(new) => {
                *self = new;
                self.share_out()
            }
            Err(error) => {
                // Its filters come back, if they were dropped.
                self.share_out()?;
                Err(error)
            }
        }
    }

    fn at(dir: &Path, ram_bytes: u64, old: Option<&Self>) -> Result<Self, Error> {
        for _ in 0..TRIES {
            match Self::load(dir, ram_bytes, old) {
                // The writer committed or cut in between.
                Err(
                    Error::Tables(sorted::Error::Gone(_))
                    | Error::Grouping(GroupsError::Gone { .. })
                    | Error::Logs(LogError::Reorged),
                ) => {}
                loaded => return loaded,
            }
        }

        Err(LogError::ListChanged.into())
    }

    /// The folder as last saved, with no filter read for the files that
    /// `old` does not have open.
    fn load(dir: &Path, ram_bytes: u64, old: Option<&Self>) -> Result<Self, Error> {
        let logs = Snapshot::open(dir)?;
        let part = |part| {
            let section = logs.sections().iter().find(|section| section.part == part);
            section.map(|section| (section.replay_from, section.bytes.clone()))
        };
        let (history_from, history) = part(HISTORY).unwrap_or_default();
        let (addresses_from, addresses) = part(ADDRESSES).unwrap_or_default();
        let coins = match part(COINS) {
            Some((from, bytes)) => coins::Section::from_bytes(Height(from), &bytes)?,
            None => coins::Section::empty(),
        };

        // What the old save holds stays until the new one takes its place.
        let held = old.map_or(0, Self::loaded_bytes);
        let mut room = ram_bytes.saturating_sub(held);
        let first_room = room;
        let folder = dir.join("tables");
        let history_table = open::<History>(
            &folder.join(TABLES[0]),
            &history,
            Options::ids(),
            old.map(|old| old.tables.history_view()).as_ref(),
            &mut room,
        )?;
        count(held + first_room - room);
        let addresses_table = open::<AddrDict>(
            &folder.join(TABLES[1]),
            &addresses,
            Options::hashes(),
            old.map(|old| old.tables.addresses_view()).as_ref(),
            &mut room,
        )?;
        count(held + first_room - room);
        let coins_table = open(
            &folder.join(TABLES[2]),
            &coins.coins,
            Options::hashes(),
            old.map(|old| &old.coins),
            &mut room,
        )?;
        count(held + first_room - room);
        let balances_table = open(
            &folder.join(TABLES[3]),
            &coins.balances,
            Options::ids(),
            old.map(|old| &old.balances),
            &mut room,
        )?;
        count(held + first_room - room);
        let grouping = match Listed::of(logs.sections())? {
            Some(listed) => {
                let groups = match old.and_then(|old| old.grouping.as_ref()) {
                    Some((before, groups)) if before.files == listed.files => Arc::clone(groups),
                    _ => Arc::new(Groups::open(&dir.join(FOLDER), listed.files)?),
                };
                Some((listed, groups))
            }
            None => None,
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
            grouping,
        };
        reader.replay(coins.replay_from.0)?;

        Ok(reader)
    }

    /// The bytes of the block indexes and loaded filters of the tables.
    fn loaded_bytes(&self) -> u64 {
        self.tables.history_view().loaded_bytes()
            + self.tables.addresses_view().loaded_bytes()
            + self.coins.loaded_bytes()
            + self.balances.loaded_bytes()
    }

    /// Drops every filter, to make room.
    fn drop_filters(&self) -> Result<(), Error> {
        let history = self.tables.history_view();
        let addresses = self.tables.addresses_view();
        history.fit(history.index_bytes())?;
        addresses.fit(addresses.index_bytes())?;
        self.coins.fit(self.coins.index_bytes())?;
        self.balances.fit(self.balances.index_bytes())?;
        count(self.loaded_bytes());

        Ok(())
    }

    /// Gives each table its indexes and, of what the RAM then has left, a
    /// part by its size for filters.
    fn share_out(&self) -> Result<(), Error> {
        let history = self.tables.history_view();
        let addresses = self.tables.addresses_view();
        let indexes = [
            history.index_bytes(),
            addresses.index_bytes(),
            self.coins.index_bytes(),
            self.balances.index_bytes(),
        ];
        let rest = self.ram_bytes.saturating_sub(indexes.iter().sum());
        let folder = self.dir.join("tables");
        let sizes = TABLES.map(|table| rows_in(&folder.join(table), 1) + 1);
        let total: u128 = sizes.iter().map(|&size| u128::from(size)).sum();
        let share = |table: usize| {
            let part = u128::from(rest) * u128::from(sizes[table]) / total;
            indexes[table].saturating_add(u64::try_from(part).unwrap_or(u64::MAX))
        };

        // Dropped first, then loaded, so that no step takes more than the
        // limit.
        history.fit(share(0).min(history.loaded_bytes()))?;
        count(self.loaded_bytes());
        addresses.fit(share(1).min(addresses.loaded_bytes()))?;
        count(self.loaded_bytes());
        self.coins.fit(share(2).min(self.coins.loaded_bytes()))?;
        count(self.loaded_bytes());
        self.balances
            .fit(share(3).min(self.balances.loaded_bytes()))?;
        count(self.loaded_bytes());
        history.fit(share(0))?;
        count(self.loaded_bytes());
        addresses.fit(share(1))?;
        count(self.loaded_bytes());
        self.coins.fit(share(2))?;
        count(self.loaded_bytes());
        self.balances.fit(share(3))?;
        count(self.loaded_bytes());

        Ok(())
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

    /// The grouping of the addresses spent together, with what it takes in,
    /// or `None` if none was saved.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] after a reorg.
    pub fn grouping(&self) -> Result<Option<(Listed, &Groups)>, Error> {
        let grouping = self.grouping.as_ref();

        self.checked(grouping.map(|(listed, groups)| (*listed, &**groups)))
    }

    /// The counts of the bucket of `level` that holds `day`, by group, with
    /// the addresses that are alone: [`Groups::bucket`] on what this reads.
    /// `None` if no grouping was saved.
    ///
    /// # Errors
    ///
    /// Returns an error if a read fails or what is read is damaged, or after
    /// a reorg.
    pub fn group_bucket(&self, level: Level, day: Day) -> Result<Option<Bucket>, Error> {
        let Some((_, groups)) = &self.grouping else {
            return Ok(None);
        };
        let bucket = groups.bucket(&self.logs, level, day)?;

        self.checked(Some(bucket))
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

/// Tells the tests what the block indexes and filters take after each step.
fn count(bytes: u64) {
    #[cfg(test)]
    tests::STEPS.with_borrow_mut(|steps| steps.push(bytes));
    #[cfg(not(test))]
    let _ = bytes;
}

/// One table as `section` names it, to read only, sharing the files of `old`.
/// The indexes of its other files are taken from `room`.
fn open<T: Table>(
    dir: &Path,
    section: &[u8],
    options: Options,
    old: Option<&sorted::Snapshot<T>>,
    room: &mut u64,
) -> Result<sorted::Snapshot<T>, Error> {
    // A folder without a save has no tables yet.
    let options = Options {
        ram_bytes: *room,
        ..options
    };
    let table = sorted::Snapshot::open_beside(dir, section, options, old)?;
    *room = room.saturating_sub(table.index_bytes_beside(old));

    Ok(table)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use codec::records::links::{LinksEntry, LinksValue};
    use logs::Block;

    use super::*;
    use crate::Engine;

    thread_local! {
        pub(super) static STEPS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }

    /// Appends a block whose coinbase makes [`PAID`] coins, each to a new address
    /// or all to address 0.
    const PAID: u32 = 60;

    fn append(engine: &mut Engine, new: bool) {
        let number = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
        let hash = |output: u32| {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&number.wrapping_mul(2_654_435_761).to_be_bytes());
            hash[4..8].copy_from_slice(&number.to_be_bytes());
            hash[8..12].copy_from_slice(&output.to_be_bytes());
            hash
        };
        let first = engine.next_addr_id().unwrap().0;
        let addr_id = |output| AddrId(if new { first + output } else { 0 });
        let new_addresses: Vec<_> = (0..PAID).filter(|_| new).map(hash).collect();
        let created: Vec<_> = (0..PAID)
            .map(|vout| {
                let key = UtxoKey {
                    txid: hash(0),
                    vout,
                };
                let coin = UtxoValue {
                    addr_id: addr_id(vout),
                    amount: 1,
                };
                (key, coin)
            })
            .collect();
        let entry = |addr_id, amount| LinksEntry { addr_id, amount };
        let outputs = if new {
            (0..PAID).map(|output| entry(addr_id(output), 1)).collect()
        } else {
            vec![entry(AddrId(0), u64::from(PAID))]
        };

        engine
            .append(Block {
                hash: hash(0),
                header_time: number,
                bits: 0,
                links: &[LinksValue {
                    inputs: Vec::new(),
                    outputs,
                }],
                new_addresses: &new_addresses,
                created: &created,
                spent: &[],
            })
            .unwrap();
    }

    fn indexes(reader: &Reader) -> u64 {
        reader.tables.history_view().index_bytes()
            + reader.tables.addresses_view().index_bytes()
            + reader.coins.index_bytes()
            + reader.balances.index_bytes()
    }

    #[test]
    fn a_refresh_stays_within_the_ram_at_every_step() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        for _ in 0..150 {
            append(&mut engine, true);
        }
        // All new addresses come below the line, so the address table stays
        // as it is from here.
        for _ in 0..101 {
            append(&mut engine, false);
        }
        engine.save().unwrap();
        let big = Reader::open(dir.path(), 1 << 30).unwrap();
        let (least, full) = (indexes(&big), big.loaded_bytes());
        assert!(full > 2 * least, "filters are most of it");

        // Opened on the first save, and given its limits below.
        let mut readers: Vec<Reader> = (0..15)
            .map(|_| Reader::open(dir.path(), 1 << 30).unwrap())
            .collect();
        // The addresses stay as they are, and the other tables change.
        for _ in 0..3 {
            for _ in 0..10 {
                append(&mut engine, false);
            }
            engine.save().unwrap();
        }

        // The old indexes and the new ones beside them: what a refresh needs
        // once it has dropped the old filters.
        let new = Reader::at(dir.path(), 1 << 30, Some(&big)).unwrap();
        let new_indexes = new
            .tables
            .history_view()
            .index_bytes_beside(Some(&big.tables.history_view()))
            + new.coins.index_bytes_beside(Some(&big.coins))
            + new.balances.index_bytes_beside(Some(&big.balances));
        assert_eq!(
            new.tables.addresses_view().index_bytes(),
            big.tables.addresses_view().index_bytes()
        );

        let need = least + new_indexes;
        // A limit the new save fits only once the old filters are gone.
        let tight = (need..full).step_by(32).find(|&limit| {
            readers[0].ram_bytes = limit;
            readers[0].share_out().unwrap();
            readers[0].loaded_bytes() + new_indexes > limit
        });
        let tight = tight.expect("some limit is filled by filters");
        let close = [least, need - 1, need, tight, need + 1024];
        let apart = (1..=10).map(|step| least + (3 * full - least) * step / 10);
        let (mut refused, mut taken) = (0, 0);
        for (reader, limit) in readers.iter_mut().zip(close.into_iter().chain(apart)) {
            reader.ram_bytes = limit;
            reader.share_out().unwrap();
            STEPS.with_borrow_mut(Vec::clear);
            let refreshed = reader.refresh();
            let steps = STEPS.with_borrow(Clone::clone);
            assert_ne!(steps, Vec::<u64>::new());
            assert!(
                steps.iter().all(|&bytes| bytes <= limit),
                "{limit}: {steps:?}"
            );
            match refreshed {
                Ok(()) => {
                    taken += 1;
                    assert!(limit >= need);
                    assert_eq!(reader.tip().unwrap(), Some(Height(280)));
                }
                Err(Error::Tables(sorted::Error::Share { .. })) => {
                    refused += 1;
                    assert!(limit < need);
                    assert_eq!(reader.tip().unwrap(), Some(Height(250)));
                }
                Err(error) => panic!("{limit}: {error}"),
            }
            // Whole, on one save or the other.
            let blocks = u64::from(reader.tip().unwrap().unwrap().0) + 1;
            let paid = 1 + (blocks - 150) * u64::from(PAID);
            assert_eq!(reader.balance(AddrId(0)).unwrap(), paid);
            assert_eq!(reader.balance(AddrId(2000)).unwrap(), 1);
            assert!(reader.loaded_bytes() <= limit);
        }
        assert!(refused > 0 && taken > 0, "{refused} and {taken}");
    }
}
