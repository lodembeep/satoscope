//! The same hash for the same data, from an LMDB index or an engine folder
//! (#59), to show that both stores hold the same chain.
//!
//! Each table is a list of rows in key order, laid out as the LMDB index
//! lays them out, and hashed as [`index::digest`] hashes a table. Where the
//! engine keeps a table in another form, its rows are made again in that
//! layout; where the LMDB index keeps one in a form that is only a way to
//! store it, both sides give the rows it stands for. [`LMDB_TABLES`] says
//! which of the index's tables is which. Both stores give an address the
//! same id, in the order addresses are first seen, and name a group by its
//! smallest id, so nothing is renumbered: a different id is a difference.
//!
//! Both stores are only read. An engine folder is read through an
//! [`engine::Reader`] within the memory it is given; the largest thing held
//! beside it is one day of a table.

use std::fmt::Write as _;

use codec::error::CodecError;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::blocks::{BlockKey, BlockValue};
use codec::records::clusters::ClusterId;
use codec::records::links::LinksKey;
use codec::records::rollups::{Day, DayRollupKey, DayRollupValue, Level};
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::records::undo::{UNDO_BLOCKS, UndoValue};
use codec::traits::{Decode, Encode};
use crossbeam_channel::bounded;
use engine::Reader;
use heed::Env;
use index::IndexError;
use index::blocks::BlocksDb;
use index::clusters::ClustersDb;
use index::digest::{TableDigest, TableHasher};
use index::edges::EdgesDb;
use index::rollups::RollupsDb;

/// The tables compared, in the order they are read.
pub const TABLES: [&str; 13] = [
    "blocks",
    "addr_dict",
    "links",
    "threads",
    "undo",
    "utxo",
    "balances",
    "day_rollups",
    "addr_flags",
    "edges",
    "groups",
    "group_members",
    "group_days",
];

/// Every table of an LMDB index, with its environment, and what becomes of
/// it here.
pub const LMDB_TABLES: [(&str, &str, &str); 15] = [
    ("main", "blocks", "compared as it is"),
    ("main", "addr_dict", "compared as it is"),
    ("main", "links", "compared as it is"),
    ("main", "threads", "compared as it is, and as balances"),
    ("main", "undo", "compared over the last 100 blocks"),
    (
        "main",
        "day_rollups",
        "compared up to the last day both have",
    ),
    (
        "main",
        "addr_flags",
        "compared when both have the same last day",
    ),
    ("main", "day_edges", "compared as edges, with big_edge_txs"),
    (
        "main",
        "big_edge_txs",
        "compared as edges, worked out into links",
    ),
    (
        "main",
        "addr_clusters",
        "compared as groups, current grouping only",
    ),
    (
        "main",
        "cluster_members",
        "compared as group_members, current grouping only",
    ),
    (
        "main",
        "cluster_day_rollups",
        "compared as group_days, with lone addresses",
    ),
    (
        "main",
        "metadata",
        "not compared: each store's own bookkeeping; its states are printed",
    ),
    ("utxo", "utxo", "compared as it is"),
    (
        "utxo",
        "state",
        "not compared: the coin map's own bookkeeping",
    ),
];

/// Errors of a digest or a comparison.
#[derive(Debug, thiserror::Error)]
pub enum DigestError {
    /// The LMDB index failed.
    #[error(transparent)]
    Index(#[from] IndexError),

    /// The LMDB index failed.
    #[error(transparent)]
    Lmdb(#[from] heed::Error),

    /// The engine folder failed.
    #[error(transparent)]
    Engine(#[from] engine::Error),

    /// A bucket of days of the engine folder failed.
    #[error(transparent)]
    Bucket(#[from] engine::days::BucketError),

    /// The grouping of the engine folder failed.
    #[error(transparent)]
    Groups(#[from] engine::clusters::GroupsError),

    /// A row did not decode.
    #[error(transparent)]
    Codec(#[from] CodecError),

    /// A block the store names is missing from it.
    #[error("block {0} is missing")]
    Missing(u32),

    /// The two stores cannot be compared.
    #[error("{0}")]
    Refused(String),
}

/// The grouping of addresses a store holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grouping {
    /// The last block grouped.
    pub through: Height,
    /// The version of the `CoinJoin` rule.
    pub rule: u32,
    /// The `CoinJoin` limit.
    pub coinjoin_min: u32,
    /// The last day its counts cover.
    pub covered: Option<Day>,
}

/// How far a store goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State {
    /// Its last block.
    pub tip: Option<Height>,
    /// The last day counted.
    pub covered: Option<Day>,
    /// Its grouping of addresses.
    pub grouping: Option<Grouping>,
}

/// What is read of each store: up to the same block, day and grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cut {
    /// The last block.
    pub tip: Option<Height>,
    /// The last day of the day tables.
    pub covered: Option<Day>,
    /// Whether the miner flags are read: only at the same last day.
    pub flags: bool,
    /// The grouping both have, with the last day of its counts.
    pub grouping: Option<Grouping>,
}

impl Cut {
    /// All of one store.
    #[must_use]
    pub fn of(state: &State) -> Self {
        Self {
            tip: state.tip,
            covered: state.covered,
            flags: true,
            grouping: state.grouping,
        }
    }

    /// What two stores have both, or why they cannot be compared: other
    /// last blocks. Groups made at another height or with other rules are a
    /// difference, which [`compare`] reports.
    ///
    /// # Errors
    ///
    /// Returns [`DigestError::Refused`] if the last blocks differ.
    pub fn of_both(lmdb: &State, engine: &State) -> Result<Self, DigestError> {
        if lmdb.tip != engine.tip {
            return Err(DigestError::Refused(format!(
                "the stores end at other blocks: LMDB at {}, the engine at {}",
                height_text(lmdb.tip),
                height_text(engine.tip)
            )));
        }
        let covered = lmdb.covered.min(engine.covered);
        let grouping = match (lmdb.grouping, engine.grouping) {
            (Some(a), Some(b))
                if (a.through, a.rule, a.coinjoin_min) == (b.through, b.rule, b.coinjoin_min) =>
            {
                Some(Grouping {
                    covered: a.covered.min(b.covered),
                    ..a
                })
            }
            _ => None,
        };

        Ok(Self {
            tip: lmdb.tip,
            covered,
            flags: lmdb.covered == engine.covered,
            grouping,
        })
    }
}

fn height_text(height: Option<Height>) -> String {
    height.map_or_else(|| "no block".to_owned(), |height| height.0.to_string())
}

/// Bytes as hexadecimal.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// Where a row goes: `false` stops the reading.
type Emit<'a> = dyn FnMut(&[u8], &[u8]) -> bool + 'a;

/// The days from that of block 0 to `last`.
fn days(first_time: Option<u32>, last: Option<Day>) -> impl Iterator<Item = Day> {
    let first = first_time.map(|time| Day::of_block(None, time));
    let range = match (first, last) {
        (Some(first), Some(last)) => first.0..last.0.saturating_add(1),
        _ => 0..0,
    };
    range.map(Day)
}

fn day_key(day: Day, id: u32) -> [u8; 8] {
    DayRollupKey {
        day,
        addr_id: AddrId(id),
    }
    .encode()
}

fn edge_key(day: Day, from: AddrId, to: AddrId) -> [u8; 12] {
    let mut key = [0; 12];
    key[..4].copy_from_slice(&day.0.to_be_bytes());
    key[4..8].copy_from_slice(&from.0.to_be_bytes());
    key[8..].copy_from_slice(&to.0.to_be_bytes());
    key
}

/// The heights whose undo records are compared: the last 100.
fn undo_heights(tip: Option<Height>) -> std::ops::RangeInclusive<u32> {
    match tip {
        Some(tip) => tip.0.saturating_sub(UNDO_BLOCKS - 1)..=tip.0,
        #[expect(clippy::reversed_empty_ranges, reason = "no block, no row")]
        None => 1..=0,
    }
}

/// The LMDB index's two environments, opened read only.
pub struct Lmdb<'a> {
    /// The main environment.
    pub main: &'a Env,
    /// The coin map's environment.
    pub utxo: &'a Env,
}

impl Lmdb<'_> {
    /// How far it goes.
    ///
    /// # Errors
    ///
    /// Returns an error if a table is missing or cannot be read.
    pub fn state(&self) -> Result<State, DigestError> {
        let blocks = BlocksDb::open_read_only(self.main)?;
        let rollups = RollupsDb::open_read_only(self.main)?;
        let clusters = ClustersDb::open_read_only(self.main)?;
        let rtxn = self.main.read_txn()?;

        Ok(State {
            tip: blocks.last(&rtxn)?.map(|(key, _)| key.height),
            covered: rollups.mark(&rtxn)?.map(|mark| mark.day),
            grouping: clusters.state(&rtxn)?.map(|state| Grouping {
                through: state.through,
                rule: state.filter,
                coinjoin_min: state.coinjoin_min,
                covered: state.covered,
            }),
        })
    }

    /// The rows of `table` within `cut`, to `emit`.
    ///
    /// # Errors
    ///
    /// Returns an error if a table is missing or cannot be read.
    pub fn rows(&self, table: &str, cut: &Cut, emit: &mut Emit<'_>) -> Result<(), DigestError> {
        match table {
            "blocks" | "addr_dict" | "links" | "threads" => raw(self.main, table, emit),
            "utxo" => raw(self.utxo, table, emit),
            "undo" => {
                let heights = undo_heights(cut.tip);
                raw_where(self.main, table, emit, |key| {
                    Height::decode(key).is_ok_and(|height| heights.contains(&height.0))
                })
            }
            "day_rollups" => {
                let last = cut.covered;
                raw_where(self.main, table, emit, |key| {
                    DayRollupKey::decode(key)
                        .is_ok_and(|key| last.is_some_and(|last| key.day <= last))
                })
            }
            "addr_flags" if cut.flags => raw(self.main, table, emit),
            "balances" => self.balances(emit),
            "edges" => self.edges(cut, emit),
            "groups" | "group_members" | "group_days" => self.groups(table, cut, emit),
            _ => Ok(()),
        }
    }

    fn first_time(&self) -> Result<Option<u32>, DigestError> {
        let blocks = BlocksDb::open_read_only(self.main)?;
        let rtxn = self.main.read_txn()?;
        let first = blocks.get(&rtxn, &BlockKey { height: Height(0) })?;

        Ok(first.map(|block| block.header_time))
    }

    /// The balance after the last row of each address, where it is not
    /// zero.
    fn balances(&self, emit: &mut Emit<'_>) -> Result<(), DigestError> {
        let mut last: Option<(AddrId, u64)> = None;
        let mut open = true;
        let mut give = |row: (AddrId, u64), emit: &mut Emit<'_>| {
            if row.1 != 0 && open {
                open = emit(&row.0.encode(), &row.1.to_be_bytes());
            }
        };
        let mut failed = None;
        raw(self.main, "threads", &mut |key, value| match (
            ThreadsKey::decode(key),
            ThreadsValue::decode(value),
        ) {
            (Ok(key), Ok(value)) => {
                if let Some(row) = last.filter(|row| row.0 != key.addr_id) {
                    give(row, emit);
                }
                last = Some((key.addr_id, value.balance));
                true
            }
            (Err(error), _) | (_, Err(error)) => {
                failed = Some(error);
                false
            }
        })?;
        if let Some(error) = failed {
            return Err(error.into());
        }
        if let Some(row) = last {
            give(row, emit);
        }

        Ok(())
    }

    fn edges(&self, cut: &Cut, emit: &mut Emit<'_>) -> Result<(), DigestError> {
        let first = self.first_time()?;
        let edges = EdgesDb::open_read_only(self.main)?;
        let rtxn = self.main.read_txn()?;
        for day in days(first, cut.covered) {
            let bucket = edges.bucket(&rtxn, Level::Day, day)?;
            for ((from, to), count) in bucket.rows {
                if !emit(&edge_key(day, from, to), &count.to_be_bytes()) {
                    return Ok(());
                }
            }
        }

        Ok(())
    }

    fn groups(&self, table: &str, cut: &Cut, emit: &mut Emit<'_>) -> Result<(), DigestError> {
        let Some(grouping) = cut.grouping else {
            return Ok(());
        };
        let first = self.first_time()?;
        let clusters = ClustersDb::open_read_only(self.main)?;
        let blocks = BlocksDb::open_read_only(self.main)?;
        let rtxn = self.main.read_txn()?;
        let Some(state) = clusters.state(&rtxn)? else {
            return Ok(());
        };
        match table {
            "groups" => {
                let next = blocks.get(
                    &rtxn,
                    &BlockKey {
                        height: Height(grouping.through.0 + 1),
                    },
                )?;
                let addresses = next.map_or(0, |block| block.first_addr_id.0);
                for id in 0..addresses {
                    let group = clusters.cluster_of(&rtxn, AddrId(id))?;
                    let group = group.map_or(id, |of| of.cluster.0);
                    if !emit(&id.to_be_bytes(), &group.to_be_bytes()) {
                        break;
                    }
                }
            }
            "group_members" => {
                let generation = state.generation;
                drop(rtxn);
                raw_where(
                    self.main,
                    "cluster_members",
                    &mut |key, value| emit(&key[1..], value),
                    |key| key.first() == Some(&generation),
                )?;
            }
            _ => {
                for day in days(first, grouping.covered) {
                    let Some(bucket) = clusters.bucket(&rtxn, Level::Day, day)? else {
                        break;
                    };
                    for (ClusterId(id), value) in bucket.rows {
                        if !emit(&day_key(day, id), &value.encode()) {
                            return Ok(());
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

fn raw(env: &Env, table: &str, emit: &mut Emit<'_>) -> Result<(), DigestError> {
    raw_where(env, table, emit, |_| true)
}

fn raw_where(
    env: &Env,
    table: &str,
    emit: &mut Emit<'_>,
    keep: impl Fn(&[u8]) -> bool,
) -> Result<(), DigestError> {
    let [db] = index::existing(env, [table])?;
    let rtxn = env.read_txn()?;
    for row in db.iter(&rtxn)? {
        let (key, value) = row?;
        if keep(key) && !emit(key, value) {
            break;
        }
    }

    Ok(())
}

/// How far an engine folder goes.
///
/// # Errors
///
/// Returns an error after a reorg, or if the grouping's list is damaged.
pub fn engine_state(reader: &Reader) -> Result<State, DigestError> {
    let tip = reader.tip()?;
    let covered = reader.logs().rollup_mark().map(|mark| mark.day);
    let grouping = reader.grouping()?.map(|(listed, _)| Grouping {
        through: listed.through,
        rule: listed.rule,
        coinjoin_min: listed.coinjoin_min,
        covered: listed.files.covered,
    });

    Ok(State {
        tip,
        covered,
        grouping,
    })
}

/// The rows of `table` of an engine folder within `cut`, to `emit`.
///
/// # Errors
///
/// Returns an error if the folder cannot be read or a block is missing.
pub fn engine_rows(
    reader: &mut Reader,
    table: &str,
    cut: &Cut,
    emit: &mut Emit<'_>,
) -> Result<(), DigestError> {
    let heights = cut.tip.map_or(0, |tip| tip.0 + 1);
    let missing = DigestError::Missing;
    match table {
        "blocks" => {
            for height in (0..heights).map(Height) {
                let block = reader.block(height)?.ok_or(missing(height.0))?;
                let value = BlockValue {
                    hash: block.hash,
                    header_time: block.header_time,
                    first_addr_id: block.first_addr_id,
                };
                if !emit(&BlockKey { height }.encode(), &value.encode()) {
                    break;
                }
            }
        }
        "links" => {
            for height in (0..heights).map(Height) {
                let links = reader
                    .logs()
                    .links_block(height)
                    .map_err(engine::Error::from)?;
                for (index, value) in links.ok_or(missing(height.0))?.iter().enumerate() {
                    let key = LinksKey {
                        height,
                        tx_index: TxIndex(u32::try_from(index).unwrap_or(u32::MAX)),
                    };
                    if !emit(&key.encode(), &value.encode()) {
                        return Ok(());
                    }
                }
            }
        }
        "addr_dict" => {
            for row in reader.address_rows()? {
                let (hash, addr_id) = row?;
                if !emit(&hash, &addr_id.encode()) {
                    break;
                }
            }
        }
        "threads" => {
            for row in reader.history_rows()? {
                let (key, value) = row?;
                if !emit(&key.encode(), &value.encode()) {
                    break;
                }
            }
        }
        "utxo" => {
            for row in reader.coin_rows()? {
                let (key, value) = row?;
                if !emit(&key, &value) {
                    break;
                }
            }
        }
        "balances" => {
            for row in reader.balance_rows()? {
                let (addr_id, balance) = row?;
                if !emit(&addr_id.encode(), &balance.to_be_bytes()) {
                    break;
                }
            }
        }
        "undo" => engine_undo(reader, cut, emit)?,
        "day_rollups" => engine_days(reader, cut, emit)?,
        "addr_flags" if cut.flags => {
            let logs = reader.logs();
            for id in 0..logs.addresses() {
                if logs.is_miner(AddrId(id)) && !emit(&id.to_be_bytes(), &[1]) {
                    break;
                }
            }
        }
        "edges" => engine_edges(reader, cut, emit)?,
        "groups" | "group_members" | "group_days" => engine_groups(reader, table, cut, emit)?,
        _ => {}
    }

    Ok(())
}

fn engine_undo(reader: &Reader, cut: &Cut, emit: &mut Emit<'_>) -> Result<(), DigestError> {
    let missing = DigestError::Missing;
    for height in undo_heights(cut.tip).map(Height) {
        let logs = reader.logs();
        let block = logs
            .block(height)
            .map_err(engine::Error::from)?
            .ok_or(missing(height.0))?;
        let coins = logs
            .coins(height)
            .map_err(engine::Error::from)?
            .ok_or(missing(height.0))?;
        let new = logs
            .new_addresses(height)
            .map_err(engine::Error::from)?
            .ok_or(missing(height.0))?;
        let value = UndoValue {
            bits: block.bits,
            created: coins.created.iter().map(|(key, _)| *key).collect(),
            spent: coins.spent,
            new_addresses: new,
        };
        if !emit(&height.encode(), &value.encode()) {
            break;
        }
    }

    Ok(())
}

fn first_time(reader: &Reader) -> Result<Option<u32>, DigestError> {
    Ok(reader.block(Height(0))?.map(|block| block.header_time))
}

fn engine_days(reader: &mut Reader, cut: &Cut, emit: &mut Emit<'_>) -> Result<(), DigestError> {
    for day in days(first_time(reader)?, cut.covered) {
        let rows: Vec<(AddrId, DayRollupValue)> =
            reader.bucket(Level::Day, day)?.collect::<Result<_, _>>()?;
        for (addr_id, value) in rows {
            if !emit(&day_key(day, addr_id.0), &value.encode()) {
                return Ok(());
            }
        }
    }

    Ok(())
}

fn engine_edges(reader: &mut Reader, cut: &Cut, emit: &mut Emit<'_>) -> Result<(), DigestError> {
    for day in days(first_time(reader)?, cut.covered) {
        let rows: Vec<((AddrId, AddrId), u32)> =
            reader.edges(Level::Day, day)?.collect::<Result<_, _>>()?;
        for ((from, to), count) in rows {
            if !emit(&edge_key(day, from, to), &count.to_be_bytes()) {
                return Ok(());
            }
        }
    }

    Ok(())
}

fn engine_groups(
    reader: &mut Reader,
    table: &str,
    cut: &Cut,
    emit: &mut Emit<'_>,
) -> Result<(), DigestError> {
    let Some(grouping) = cut.grouping else {
        return Ok(());
    };
    if table == "group_days" {
        for day in days(first_time(reader)?, grouping.covered) {
            let Some(rows) = reader.group_bucket(Level::Day, day)? else {
                break;
            };
            let rows: Vec<(AddrId, DayRollupValue)> = rows.collect::<Result<_, _>>()?;
            for (id, value) in rows {
                if !emit(&day_key(day, id.0), &value.encode()) {
                    return Ok(());
                }
            }
        }
        return Ok(());
    }

    let Some((listed, groups)) = reader.grouping()? else {
        return Ok(());
    };
    for id in (0..listed.files.addresses).map(AddrId) {
        let group = groups.group_of(id)?;
        if table == "groups" {
            if !emit(&id.encode(), &group.encode()) {
                break;
            }
        } else if group == id {
            for member in groups.members(id)? {
                let mut key = [0; 8];
                key[..4].copy_from_slice(&id.encode());
                key[4..].copy_from_slice(&member?.encode());
                if !emit(&key, &[]) {
                    return Ok(());
                }
            }
        }
    }

    Ok(())
}

/// The hash of every table of [`TABLES`] of an LMDB index, within `cut`.
///
/// # Errors
///
/// Returns an error if a table is missing or cannot be read.
pub fn hash_lmdb(lmdb: &Lmdb<'_>, cut: &Cut) -> Result<Vec<TableDigest>, DigestError> {
    TABLES
        .iter()
        .map(|table| {
            let mut hasher = TableHasher::new(table);
            lmdb.rows(table, cut, &mut |key, value| {
                hasher.row(key, value);
                true
            })?;
            Ok(hasher.finish())
        })
        .collect()
}

/// The hash of every table of [`TABLES`] of an engine folder, within `cut`.
///
/// # Errors
///
/// Returns an error if the folder cannot be read.
pub fn hash_engine(reader: &mut Reader, cut: &Cut) -> Result<Vec<TableDigest>, DigestError> {
    TABLES
        .iter()
        .map(|table| {
            let mut hasher = TableHasher::new(table);
            engine_rows(reader, table, cut, &mut |key, value| {
                hasher.row(key, value);
                true
            })?;
            Ok(hasher.finish())
        })
        .collect()
}

/// How the two stores differ in a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    /// The table.
    pub table: String,
    /// The LMDB index's hash of it.
    pub lmdb: TableDigest,
    /// The engine folder's.
    pub engine: TableDigest,
    /// The first key that differs, in hex, and how.
    pub first: String,
}

/// What [`compare`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    /// What was read of both.
    pub cut: Cut,
    /// Each table's hash, the same in both stores where it is not among the
    /// differences: the LMDB index's.
    pub tables: Vec<TableDigest>,
    /// The tables that differ.
    pub differences: Vec<Difference>,
}

/// Compares every table of [`TABLES`] of the two stores, as far as both go,
/// row by row. Groups made at other heights or with other rules count as a
/// difference of `groups`.
///
/// # Errors
///
/// Returns [`DigestError::Refused`] if the stores end at other blocks, and
/// an error if either cannot be read.
pub fn compare(lmdb: &Lmdb<'_>, reader: &mut Reader) -> Result<Comparison, DigestError> {
    let (lmdb_state, engine_state) = (lmdb.state()?, engine_state(reader)?);
    let cut = Cut::of_both(&lmdb_state, &engine_state)?;
    let mut tables = Vec::new();
    let mut differences = Vec::new();

    for table in TABLES {
        let (to_lmdb, from_lmdb) = bounded::<(Vec<u8>, Vec<u8>)>(1024);
        let (to_engine, from_engine) = bounded::<(Vec<u8>, Vec<u8>)>(1024);
        let (mut left, mut right) = (TableHasher::new(table), TableHasher::new(table));
        let mut first = None;

        let (lmdb_read, engine_read) = std::thread::scope(|scope| {
            let cut = &cut;
            let lmdb_side = scope.spawn(move || {
                lmdb.rows(table, cut, &mut |key, value| {
                    to_lmdb.send((key.to_vec(), value.to_vec())).is_ok()
                })
            });
            let reader = &mut *reader;
            let engine_side = scope.spawn(move || {
                engine_rows(reader, table, cut, &mut |key, value| {
                    to_engine.send((key.to_vec(), value.to_vec())).is_ok()
                })
            });

            let (mut a, mut b) = (from_lmdb.recv().ok(), from_engine.recv().ok());
            while a.is_some() || b.is_some() {
                let order = match (&a, &b) {
                    (Some(a), Some(b)) => a.0.cmp(&b.0),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    _ => std::cmp::Ordering::Greater,
                };
                if first.is_none() {
                    first = match (order, &a, &b) {
                        (std::cmp::Ordering::Less, Some(a), _) => {
                            Some(format!("{}: missing from the engine", hex(&a.0)))
                        }
                        (std::cmp::Ordering::Greater, _, Some(b)) => {
                            Some(format!("{}: missing from LMDB", hex(&b.0)))
                        }
                        (_, Some(a), Some(b)) if a.1 != b.1 => Some(format!(
                            "{}: LMDB has {}, the engine {}",
                            hex(&a.0),
                            hex(&a.1),
                            hex(&b.1)
                        )),
                        _ => None,
                    };
                }
                if order.is_le() {
                    let (key, value) = a.take().unwrap_or_default();
                    left.row(&key, &value);
                    a = from_lmdb.recv().ok();
                }
                if order.is_ge() {
                    let (key, value) = b.take().unwrap_or_default();
                    right.row(&key, &value);
                    b = from_engine.recv().ok();
                }
            }

            (
                lmdb_side.join().unwrap_or_else(|_| {
                    Err(DigestError::Refused("a reading thread failed".into()))
                }),
                engine_side.join().unwrap_or_else(|_| {
                    Err(DigestError::Refused("a reading thread failed".into()))
                }),
            )
        });
        lmdb_read?;
        engine_read?;

        let (lmdb_digest, engine_digest) = (left.finish(), right.finish());
        if lmdb_digest != engine_digest {
            differences.push(Difference {
                table: table.to_owned(),
                lmdb: lmdb_digest.clone(),
                engine: engine_digest,
                first: first.unwrap_or_else(|| "the same rows, another hash".into()),
            });
        }
        tables.push(lmdb_digest);
    }

    if lmdb_state.grouping.is_some() != engine_state.grouping.is_some()
        || (lmdb_state.grouping.is_some() && cut.grouping.is_none())
    {
        let none = |table: &str| TableHasher::new(table).finish();
        differences.push(Difference {
            table: "groups".to_owned(),
            lmdb: none("groups"),
            engine: none("groups"),
            first: format!(
                "the groups were made differently: LMDB {:?}, the engine {:?}",
                lmdb_state.grouping, engine_state.grouping
            ),
        });
    }

    Ok(Comparison {
        cut,
        tables,
        differences,
    })
}
