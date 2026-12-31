//! The engine as another program reads it: a [`Reader`] beside the writer.

use crate::clusters::{Groups, GroupsError};
use crate::grouping::{FOLDER, Listed};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksKey, LinksValue};
use codec::records::sources::Source;
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::{Decode, Encode};
use logs::{BlockRecord, LogError, Snapshot};
use sorted::{AddrDict, Fixed, History, Options, Table};

use crate::days::{self, BucketError, Day, EdgeRows, Level, Rows};
use crate::ram::TooLittle;
use crate::tables::{ADDRESSES, HISTORY, SPENDS, Spends, Tables, spends_of};
use crate::unspent::COINS;
use crate::{Error, rows_in};

mod scan;

/// How often it starts over when the writer changes the files while they are
/// opened.
const TRIES: u32 = 100;

/// The least a bucket's passes get, beside the day they read.
const PASS_MIN: u64 = 1 << 20;

/// Room for the row of a transaction with too many links to count, as it is
/// read from its block and its links are worked out. Assumed, not measured.
const BIG_ROW_BYTES: u64 = 5_000_000;

/// The names of the five tables' folders.
const TABLES: [&str; 5] = ["history", "addresses", "coins", "balances", "spends"];

/// The bytes, at most, that a history row, a new address, a spent coin and a
/// change of a coin of the newest blocks take in a reader. The maps of the
/// first three have nodes that are half empty at worst.
const ROW_HELD: u64 = 64;
const ADDRESS_HELD: u64 = 112;
const SPEND_HELD: u64 = 64;
const COIN_HELD: u64 = size_of::<Newer>() as u64;

/// What a block of the newest did to a coin.
#[derive(Debug, Clone, Copy)]
struct Newer {
    key: UtxoKey,
    /// Which change it was: the last of a coin's counts.
    order: u32,
    coin: Option<UtxoValue>,
}

/// The engine's folder as last saved, to read while a writer goes on, in
/// this process or another. It locks, creates, changes and deletes nothing.
///
/// It answers as of one save until [`Reader::refresh`]. After a reorg every
/// answer is [`logs::LogError::Reorged`] until then. The files the writer
/// deletes meanwhile take disk space for as long as the reader holds them.
///
/// What it holds stays within the RAM given, also while it takes in a save:
/// the block indexes and filters of the tables, and the newest blocks, which
/// are in no table yet and are read from the logs. There are at most 101 of
/// those, and while it takes in a save it holds them twice. The grouping of
/// addresses keeps nothing in memory: each question reads the pages it
/// needs.
///
/// A part of the limit, an eighth of it or what the largest day or frame of
/// links takes and a few MiB more, is set aside to read one bucket at a time
/// ([`Reader::bucket`], [`Reader::edges`]).
pub struct Reader {
    dir: PathBuf,
    ram_bytes: u64,
    logs: Snapshot,
    tables: Tables,
    coins: sorted::Snapshot<Fixed<36, 20>>,
    balances: sorted::Snapshot<Fixed<4, 8>>,
    /// What the blocks past the coin tables did to each coin they name, by
    /// coin.
    newer: Vec<Newer>,
    /// The bytes the newest blocks and the logs' day index and miners take,
    /// at most.
    newest_bytes: u64,
    /// What the busiest day takes as it is read, zero if no day is written.
    day_bytes: u64,
    /// The grouping of addresses the list names, its files held open.
    grouping: Option<(Listed, Arc<Groups>)>,
}

impl Reader {
    /// Opens the folder to read, keeping what it holds within `ram_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Logs`] if the logs are not there, are damaged, or
    /// kept changing, and an error if the tables are damaged or their
    /// indexes do not fit. [`Error::Ram`] says that the newest blocks do
    /// not, and how much memory they need with the indexes.
    pub fn open(dir: impl AsRef<Path>, ram_bytes: u64) -> Result<Self, Error> {
        let reader = Self::at(dir.as_ref(), ram_bytes, None)?;
        reader.share_out()?;

        Ok(reader)
    }

    /// Takes in what the writer has saved since, opening only the files it
    /// does not have open. On an error it stays on the save it was on.
    ///
    /// The new block indexes and newest blocks are read while the old save
    /// is still open, so the old filters are dropped first where the two do
    /// not fit together.
    ///
    /// # Errors
    ///
    /// As [`Reader::open`]. [`sorted::Error::Share`] and [`Error::Ram`] here
    /// mean that the new save does not fit beside the old one: drop this
    /// reader and open another to take it in. If only a filter of the new save cannot
    /// be read, the save is taken in all the same, and the error returned.
    pub fn refresh(&mut self) -> Result<(), Error> {
        let mut loaded = Self::at(&self.dir, self.ram_bytes, Some(self));
        if matches!(
            loaded,
            Err(Error::Tables(sorted::Error::Share { .. }) | Error::Ram(_))
        ) {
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

    /// The folder as saved since this reader, as one of its own, or `None` if
    /// nothing was saved. This one goes on answering while the other is
    /// read, which is what [`Reader::refresh`] cannot offer. It opens only
    /// the files this one does not have open.
    ///
    /// The two fit in the RAM together. The new one has no filter for its
    /// new files until [`Reader::read_filters`], which is for once this one
    /// is gone.
    ///
    /// # Errors
    ///
    /// As [`Reader::refresh`]. [`sorted::Error::Share`] and [`Error::Ram`]
    /// mean that the two do not fit together. This reader goes on either way.
    pub fn newer(&self) -> Result<Option<Self>, Error> {
        if self.logs.is_latest()? {
            return Ok(None);
        }
        let mut loaded = Self::at(&self.dir, self.ram_bytes, Some(self));
        if matches!(
            loaded,
            Err(Error::Tables(sorted::Error::Share { .. }) | Error::Ram(_))
        ) {
            self.drop_filters()?;
            loaded = Self::at(&self.dir, self.ram_bytes, Some(self));
        }
        if loaded.is_err() {
            // Its filters come back, if they were dropped.
            self.share_out()?;
        }

        loaded.map(Some)
    }

    /// Gives the tables the filters that what the RAM has left holds, after
    /// [`Reader::newer`].
    ///
    /// # Errors
    ///
    /// Returns an error if a filter cannot be read. Answers are right
    /// without it, only slower.
    pub fn read_filters(&self) -> Result<(), Error> {
        self.share_out()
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
        let (spends_from, spends) = part(SPENDS).unwrap_or_default();
        let coins = match part(COINS) {
            Some((from, bytes)) => coins::Section::from_bytes(Height(from), &bytes)?,
            None => coins::Section::empty(),
        };

        // What the old save holds stays until the new one takes its place.
        let held = old.map_or(0, Self::held_bytes);
        let mut room = ram_bytes.saturating_sub(held);
        let first_room = room;
        let folder = dir.join("tables");
        let history_table = open::<History>(
            &folder.join(TABLES[0]),
            &history,
            Options::history(),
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
        let spends_table = open::<Spends>(
            &folder.join(TABLES[4]),
            &spends,
            Options::ids(),
            old.map(|old| old.tables.spends_view()).as_ref(),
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

        let tables = Tables::reader(
            history_table,
            addresses_table,
            spends_table,
            [history_from, addresses_from, spends_from],
        );
        let mut reader = Self {
            dir: dir.to_path_buf(),
            ram_bytes,
            logs,
            tables,
            coins: coins_table,
            balances: balances_table,
            newer: Vec::new(),
            newest_bytes: 0,
            day_bytes: 0,
            grouping,
        };
        // What is read at once is held three times over: its bytes, the rows
        // of a frame, and the record.
        reader.day_bytes = match reader.logs.largest_day()? {
            0 => 0,
            day => day.saturating_mul(3).saturating_add(BIG_ROW_BYTES),
        };
        let taken = held + first_room - room;
        reader.replay(
            coins.replay_from.0,
            taken.saturating_add(reader.least_aside()),
        )?;
        count(taken + reader.newest_bytes);

        Ok(reader)
    }

    /// The bytes of what it holds: indexes, filters and newest blocks.
    fn held_bytes(&self) -> u64 {
        self.loaded_bytes() + self.newest_bytes
    }

    /// The bytes of the block indexes and loaded filters of the tables.
    fn loaded_bytes(&self) -> u64 {
        self.tables.history_view().loaded_bytes()
            + self.tables.addresses_view().loaded_bytes()
            + self.tables.spends_view().loaded_bytes()
            + self.coins.loaded_bytes()
            + self.balances.loaded_bytes()
    }

    /// Drops every filter, to make room.
    fn drop_filters(&self) -> Result<(), Error> {
        let history = self.tables.history_view();
        let addresses = self.tables.addresses_view();
        history.fit(history.index_bytes())?;
        addresses.fit(addresses.index_bytes())?;
        let spends = self.tables.spends_view();
        spends.fit(spends.index_bytes())?;
        self.coins.fit(self.coins.index_bytes())?;
        self.balances.fit(self.balances.index_bytes())?;
        count(self.held_bytes());

        Ok(())
    }

    /// Gives each table its indexes and, of what the RAM then has left, a
    /// part by its size for filters.
    fn share_out(&self) -> Result<(), Error> {
        let history = self.tables.history_view();
        let addresses = self.tables.addresses_view();
        let spends = self.tables.spends_view();
        let indexes = [
            history.index_bytes(),
            addresses.index_bytes(),
            self.coins.index_bytes(),
            self.balances.index_bytes(),
            // It has no filters, so it takes its indexes and nothing more.
            spends.index_bytes(),
        ];
        let taken = indexes.iter().sum::<u64>() + self.newest_bytes;
        let taken = taken + self.aside(taken);
        let rest = self.ram_bytes.saturating_sub(taken);
        let folder = self.dir.join("tables");
        let filtered: [&str; 4] = std::array::from_fn(|table| TABLES[table]);
        let sizes = filtered.map(|table| rows_in(&folder.join(table), 1) + 1);
        let total: u128 = sizes.iter().map(|&size| u128::from(size)).sum();
        let share = |table: usize| {
            let part = u128::from(rest) * u128::from(sizes[table]) / total;
            indexes[table].saturating_add(u64::try_from(part).unwrap_or(u64::MAX))
        };

        // Dropped first, then loaded, so that no step takes more than the
        // limit.
        history.fit(share(0).min(history.loaded_bytes()))?;
        count(self.held_bytes());
        addresses.fit(share(1).min(addresses.loaded_bytes()))?;
        count(self.held_bytes());
        self.coins.fit(share(2).min(self.coins.loaded_bytes()))?;
        count(self.held_bytes());
        self.balances
            .fit(share(3).min(self.balances.loaded_bytes()))?;
        count(self.held_bytes());
        history.fit(share(0))?;
        count(self.held_bytes());
        addresses.fit(share(1))?;
        count(self.held_bytes());
        self.coins.fit(share(2))?;
        count(self.held_bytes());
        self.balances.fit(share(3))?;
        count(self.held_bytes());

        Ok(())
    }

    /// Reads the blocks that are not in the tables, if they fit in the RAM
    /// that `taken` leaves. It reads them twice: once to see that, so that
    /// nothing is kept of blocks that do not.
    fn replay(&mut self, coins_from: u32, taken: u64) -> Result<(), Error> {
        let [history_from, addresses_from, spends_from] = self.tables.replay_from();
        let from = history_from
            .min(addresses_from)
            .min(spends_from)
            .min(coins_from);
        let missing = |height: Height| Error::Missing(height.0);

        let (mut total, mut largest, mut changes) = (0, 0_u64, 0);
        for height in (from..self.logs.blocks()).map(Height) {
            let mut block = 0;
            if height.0 >= addresses_from {
                let new = self.logs.new_addresses(height)?;
                let new = new.ok_or_else(|| missing(height))?;
                block += new.len() as u64 * ADDRESS_HELD;
            }
            if height.0 >= history_from {
                let links = self.logs.links_block(height)?;
                let links = links.ok_or_else(|| missing(height))?;
                // A row for each address of a transaction, at most.
                let rows = links.iter().map(|tx| tx.inputs.len() + tx.outputs.len());
                block += rows.sum::<usize>() as u64 * ROW_HELD;
            }
            if height.0 >= coins_from {
                let coins = self.logs.coins(height)?;
                let coins = coins.ok_or_else(|| missing(height))?;
                let named = coins.created.len() + coins.spent.len();
                changes += named;
                block += named as u64 * COIN_HELD;
            }
            if height.0 >= spends_from {
                let coins = self.logs.coins(height)?;
                let coins = coins.ok_or_else(|| missing(height))?;
                block += coins.spent.len() as u64 * SPEND_HELD;
            }
            total += block;
            largest = largest.max(block);
        }
        // Room for the largest block once more, as it is read.
        // What the logs keep counts a writer's two copies.
        let newest = total + largest + self.logs.ram_bytes() / 2;
        let needed = taken.saturating_add(newest);
        if needed > self.ram_bytes {
            return Err(TooLittle {
                limit: self.ram_bytes,
                needed,
            }
            .into());
        }
        self.newest_bytes = newest;

        self.newer.reserve_exact(changes);
        for height in (from..self.logs.blocks()).map(Height) {
            if height.0 >= addresses_from {
                let record = self.logs.block(height)?;
                let record = record.ok_or_else(|| missing(height))?;
                let new = self.logs.new_addresses(height)?;
                let new = new.ok_or_else(|| missing(height))?;
                self.tables.add_addresses(record.first_addr_id, &new);
            }
            if height.0 >= history_from {
                let links = self.logs.links_block(height)?;
                let links = links.ok_or_else(|| missing(height))?;
                let rows = self.tables.rows_of(height, &links)?;
                self.tables.add_rows(rows);
            }
            if height.0 >= spends_from {
                let sources = self.logs.sources_block(height)?;
                let sources = sources.ok_or_else(|| missing(height))?;
                let coins = self.logs.coins(height)?;
                let coins = coins.ok_or_else(|| missing(height))?;
                let spends = spends_of(height, &sources, &coins.spent)?;
                self.tables.add_spends(spends);
            }
            if height.0 >= coins_from {
                let coins = self.logs.coins(height)?;
                let coins = coins.ok_or_else(|| missing(height))?;
                let created = coins.created.into_iter();
                let created = created.map(|(key, coin)| (key, Some(coin)));
                let spent = coins.spent.into_iter().map(|(key, _)| (key, None));
                for (key, coin) in created.chain(spent) {
                    let order = u32::try_from(self.newer.len()).map_err(|_| Error::Failed)?;
                    self.newer.push(Newer { key, order, coin });
                }
            }
        }
        // By coin, and of a coin only the last change. It sorts in place.
        self.newer
            .sort_unstable_by_key(|newer| (newer.key.encode(), newer.order));
        self.newer.dedup_by(|later, kept| {
            let same = later.key == kept.key;
            if same {
                *kept = *later;
            }
            same
        });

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
    /// the addresses that are alone: [`Groups::rows`] on what this reads,
    /// read as [`Reader::bucket`] is. `None` if no grouping was saved.
    ///
    /// # Errors
    ///
    /// Returns an error if a read fails or what is read is damaged, or after
    /// a reorg, as the iterator can too.
    pub fn group_bucket(
        &mut self,
        level: Level,
        day: Day,
    ) -> Result<Option<Rows<'_, GroupsError>>, Error> {
        let Some((_, groups)) = &self.grouping else {
            return Ok(None);
        };
        let rows = groups.rows(&self.logs, level, day, self.pass_bytes())?;

        self.checked(Some(rows))
    }

    /// The least to set aside of the RAM limit for reading a bucket.
    fn least_aside(&self) -> u64 {
        match self.day_bytes {
            // Nothing to read.
            0 => 0,
            day => day.saturating_add(PASS_MIN),
        }
    }

    /// What is set aside for reading a bucket, with `taken` in use: an
    /// eighth of the limit, or the least if that is more, as far as there
    /// is room.
    fn aside(&self, taken: u64) -> u64 {
        let least = self.least_aside();
        if least == 0 {
            return 0;
        }

        (self.ram_bytes / 8)
            .max(least)
            .min(self.ram_bytes.saturating_sub(taken))
    }

    /// What the passes over a bucket may take beside the day they read.
    fn pass_bytes(&self) -> u64 {
        let indexes = self.tables.history_view().index_bytes()
            + self.tables.addresses_view().index_bytes()
            + self.tables.spends_view().index_bytes()
            + self.coins.index_bytes()
            + self.balances.index_bytes();

        self.aside(indexes + self.newest_bytes)
            .saturating_sub(self.day_bytes)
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

    /// The rows of [`Reader::history`], read as they are asked for, so that
    /// a long history takes no more memory than a short one.
    ///
    /// It looks for a reorg here and not at each row. The rows stay those of
    /// the save the reader is on, and any answer asked for after them, such
    /// as [`Reader::links_each`], says whether that still holds.
    ///
    /// # Errors
    ///
    /// Returns an error if the history cannot be read, here or as the rows
    /// are read, or after a reorg.
    pub fn history_iter(
        &self,
        addr_id: AddrId,
    ) -> Result<impl Iterator<Item = Result<(ThreadsKey, ThreadsValue), Error>> + '_, Error> {
        let rows = self.tables.history_iter(addr_id)?;

        self.checked(rows)
    }

    /// An unspent coin, or `None` if it is unknown or spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the coins cannot be read, or after a reorg.
    pub fn coin(&self, key: &UtxoKey) -> Result<Option<UtxoValue>, Error> {
        let encoded = key.encode();
        let newer = self
            .newer
            .binary_search_by_key(&encoded, |newer| newer.key.encode());
        let coin = if let Ok(at) = newer {
            self.newer[at].coin
        } else {
            let row = self.coins.get(&encoded)?;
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

    /// The addresses and amounts of every transaction of the block at
    /// `height`, in block order, or `None` above the last one.
    ///
    /// # Errors
    ///
    /// As [`Reader::links`].
    pub fn links_block(&self, height: Height) -> Result<Option<Vec<LinksValue>>, Error> {
        Ok(self.logs.links_block(height)?)
    }

    /// The coins each transaction of the block at `height` spends, or `None`
    /// above the last block: [`Snapshot::sources_block`], which reads the
    /// block once, where [`Reader::sources_each`] reads anew for each
    /// transaction.
    ///
    /// # Errors
    ///
    /// As [`Reader::links_block`].
    pub fn sources_block(&self, height: Height) -> Result<Option<Vec<Vec<Source>>>, Error> {
        Ok(self.logs.sources_block(height)?)
    }

    /// What `keep` makes of the addresses and amounts of each of `txs`, in
    /// their order, or `None` for one that is not there:
    /// [`Snapshot::links_each`], which looks for a reorg once.
    ///
    /// # Errors
    ///
    /// As [`Reader::links`].
    pub fn links_each<T>(
        &self,
        txs: impl IntoIterator<Item = (Height, TxIndex)>,
        keep: impl FnMut(LinksValue) -> T,
    ) -> Result<Vec<Option<T>>, Error> {
        Ok(self.logs.links_each(txs, keep)?)
    }

    /// What `keep` makes of the coins each of `txs` spends, each with where
    /// it was made, in their order, or `None` for a transaction that is not
    /// there: [`Snapshot::sources_each`], which looks for a reorg once. A
    /// coinbase spends none.
    ///
    /// # Errors
    ///
    /// As [`Reader::links`].
    pub fn sources_each<T>(
        &self,
        txs: impl IntoIterator<Item = (Height, TxIndex)>,
        keep: impl FnMut(Vec<Source>) -> T,
    ) -> Result<Vec<Option<T>>, Error> {
        Ok(self.logs.sources_each(txs, keep)?)
    }

    /// The coins of `addr_id` that transaction `tx` of the block at `height`
    /// made and that are spent: the output position and the spender of each,
    /// by position. A coin that is not listed is not spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the table cannot be read, or after a reorg.
    pub fn spends(
        &self,
        addr_id: AddrId,
        height: Height,
        tx: TxIndex,
    ) -> Result<Vec<(u32, LinksKey)>, Error> {
        let made = LinksKey {
            height,
            tx_index: tx,
        };
        let spends = self.tables.spends(addr_id, made)?;

        self.checked(spends)
    }

    /// The counts of the bucket of `level` that holds `day`, of the days
    /// written, in `addr_id` order. They are read as the iterator is, in as
    /// many passes as the part of the RAM limit set aside for it takes
    /// ([`Rows`] has what that costs). That part is one bucket's, so the
    /// reader answers nothing else until this is let go.
    ///
    /// # Errors
    ///
    /// As [`days::rows`].
    pub fn bucket(&mut self, level: Level, day: Day) -> Result<Rows<'_>, BucketError> {
        let bytes = self.pass_bytes();

        days::rows(&self.logs, level, day, bytes)
    }

    /// The links between addresses of the bucket of `level` that holds `day`,
    /// of the days written, in (from, to) order: [`days::edge_rows`], read
    /// within the same part of the RAM limit as [`Reader::bucket`].
    ///
    /// # Errors
    ///
    /// As [`days::edge_rows`].
    pub fn edges(&mut self, level: Level, day: Day) -> Result<EdgeRows<'_>, BucketError> {
        let bytes = self.pass_bytes();

        days::edge_rows(&self.logs, level, day, bytes)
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
                    made: LinksKey {
                        height: Height(number),
                        tx_index: TxIndex(0),
                    },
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
                sources: &[Vec::new()],
                new_addresses: &new_addresses,
                created: &created,
                spent: &[],
            })
            .unwrap();
    }

    fn indexes(reader: &Reader) -> u64 {
        reader.tables.history_view().index_bytes()
            + reader.tables.addresses_view().index_bytes()
            + reader.tables.spends_view().index_bytes()
            + reader.coins.index_bytes()
            + reader.balances.index_bytes()
    }

    #[test]
    fn a_newer_reader_is_read_while_the_old_one_answers() {
        fn shared<T: Send + Sync>() {}
        shared::<Reader>();

        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        for _ in 0..150 {
            append(&mut engine, true);
        }
        engine.save().unwrap();
        let old = Reader::open(dir.path(), 1 << 30).unwrap();
        assert!(old.newer().unwrap().is_none(), "nothing was saved");

        for _ in 0..10 {
            append(&mut engine, true);
        }
        engine.save().unwrap();
        let new = old.newer().unwrap().unwrap();
        assert_eq!(old.tip().unwrap(), Some(Height(149)));
        assert_eq!(new.tip().unwrap(), Some(Height(159)));
        assert!(old.block(Height(149)).unwrap().is_some());
        drop(old);
        new.read_filters().unwrap();
        assert!(new.held_bytes() <= 1 << 30);
        assert!(new.newer().unwrap().is_none());

        // With no room beside the old one, the old one goes on.
        let least = indexes(&new) + new.newest_bytes;
        let tight = Reader::open(dir.path(), least + least / 4).unwrap();
        for _ in 0..10 {
            append(&mut engine, true);
        }
        engine.save().unwrap();
        let refused = tight.newer();
        assert!(
            matches!(
                refused,
                Err(Error::Tables(sorted::Error::Share { .. }) | Error::Ram(_))
            ),
            "{:?}",
            refused.map(|reader| reader.is_some())
        );
        assert_eq!(tight.tip().unwrap(), Some(Height(159)));
        assert!(tight.block(Height(159)).unwrap().is_some());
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
        let least = indexes(&big) + big.newest_bytes;
        let full = big.loaded_bytes();
        assert!(full > 2 * indexes(&big), "filters are most of it");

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

        let need = least + new_indexes + new.newest_bytes;
        // A limit the new save fits only once the old filters are gone.
        let tight = (need..need + full).step_by(32).find(|&limit| {
            readers[0].ram_bytes = limit;
            readers[0].share_out().unwrap();
            readers[0].held_bytes() + new_indexes + new.newest_bytes > limit
        });
        let tight = tight.expect("some limit is filled by filters");
        let close = [least, need - 1, need, tight, need + 1024];
        let apart = (1..=10).map(|step| least + (3 * full + new.newest_bytes) * step / 10);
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
                Err(Error::Tables(sorted::Error::Share { .. }) | Error::Ram(_)) => {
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
            assert!(reader.held_bytes() <= limit);
        }
        assert!(refused > 0 && taken > 0, "{refused} and {taken}");
    }

    #[test]
    fn a_pass_is_given_what_is_set_aside_less_what_one_day_takes() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
        // One day of a few blocks, closed for good by the next.
        for height in 0..110_u32 {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&height.to_be_bytes());
            let outputs = vec![LinksEntry {
                addr_id: AddrId(0),
                amount: 1,
            }];
            engine
                .append(Block {
                    hash,
                    header_time: if height < 5 { 86_400 } else { 2 * 86_400 },
                    bits: 0,
                    links: &[LinksValue {
                        inputs: Vec::new(),
                        outputs,
                    }],
                    sources: &[Vec::new()],
                    new_addresses: if height == 0 { &[[1; 32]] } else { &[] },
                    created: &[],
                    spent: &[],
                })
                .unwrap();
        }
        engine.finish_days().unwrap();
        engine.save().unwrap();

        let largest = Snapshot::open(dir.path()).unwrap().largest_day().unwrap();
        assert!(largest > 0);
        let day_bytes = 3 * largest + BIG_ROW_BYTES;
        let (mut refused, mut smallest) = (0, 1 << 30);
        while smallest - refused > 1 {
            let middle = u64::midpoint(refused, smallest);
            if Reader::open(dir.path(), middle).is_ok() {
                smallest = middle;
            } else {
                refused = middle;
            }
        }

        // At the smallest limit, the least there is; at a large one, an
        // eighth of it.
        let large = 1 << 30;
        for (limit, bytes) in [(smallest, PASS_MIN), (large, large / 8 - day_bytes)] {
            let mut reader = Reader::open(dir.path(), limit).unwrap();
            assert_eq!(reader.day_bytes, day_bytes);
            // Two rows are held for each key there is room for.
            let keys = |row: usize| usize::try_from(bytes).unwrap() / (2 * row);
            let row = size_of::<(AddrId, codec::records::rollups::DayRollupValue)>();
            let counts = reader.bucket(Level::Day, Day(1)).unwrap().most();
            assert_eq!(counts, keys(row), "at {limit}");
            let links = reader.edges(Level::Day, Day(1)).unwrap().most();
            assert_eq!(
                links,
                keys(size_of::<((AddrId, AddrId), u32)>()),
                "at {limit}"
            );
        }
    }
}
