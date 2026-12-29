//! A hash of every table of an engine folder (#59), to tell whether two
//! folders hold the same data (#30).
//!
//! Each table is a list of rows in key order. A table's hash covers its name
//! and every row, each key and value after its length, so no two different
//! tables hash alike by moving bytes between rows. Where the engine keeps a
//! table in a form that is only a way to store it, the rows it stands for
//! are made again. An address has the same id in every folder, the order in
//! which addresses are first seen, and a group is named by its smallest id,
//! so nothing is renumbered: a different id is a difference.
//!
//! A folder is only read, through an [`engine::Reader`] within the memory it
//! is given, and its rows are handed on as they are read.

use std::fmt::Write as _;

use bitcoin::hashes::{Hash, HashEngine, sha256};
use codec::error::CodecError;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::blocks::{BlockKey, BlockValue};
use codec::records::links::LinksKey;
use codec::records::rollups::{Day, DayRollupKey, Level};
use codec::records::sources::encode_row;
use codec::records::undo::{UNDO_BLOCKS, UndoValue};
use codec::traits::Encode;
use crossbeam_channel::bounded;
use engine::Reader;

/// The tables, in the order they are read.
pub const TABLES: [&str; 15] = [
    "blocks",
    "addr_dict",
    "links",
    "sources",
    "threads",
    "undo",
    "utxo",
    "spends",
    "balances",
    "day_rollups",
    "addr_flags",
    "edges",
    "groups",
    "group_members",
    "group_days",
];

/// The hash of one table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDigest {
    /// The table's name.
    pub name: String,
    /// Its rows.
    pub rows: u64,
    /// SHA-256 of its name and rows.
    pub hash: [u8; 32],
}

/// Hashes one table, row by row.
pub struct TableHasher {
    name: String,
    rows: u64,
    engine: sha256::HashEngine,
}

impl TableHasher {
    /// A table named `name`, with no row yet.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let mut engine = sha256::Hash::engine();
        add(&mut engine, name.as_bytes());
        Self {
            name: name.to_owned(),
            rows: 0,
            engine,
        }
    }

    /// Adds a row. Rows go in key order.
    pub fn row(&mut self, key: &[u8], value: &[u8]) {
        add(&mut self.engine, key);
        add(&mut self.engine, value);
        self.rows += 1;
    }

    /// The table's hash.
    #[must_use]
    pub fn finish(self) -> TableDigest {
        TableDigest {
            name: self.name,
            rows: self.rows,
            hash: sha256::Hash::from_engine(self.engine).to_byte_array(),
        }
    }
}

/// Adds `bytes` after their length.
fn add(engine: &mut sha256::HashEngine, bytes: &[u8]) {
    engine.input(&(bytes.len() as u64).to_le_bytes());
    engine.input(bytes);
}

/// One hash over the hashes of `tables`, in order.
#[must_use]
pub fn all(tables: &[TableDigest]) -> [u8; 32] {
    let mut engine = sha256::Hash::engine();
    for table in tables {
        engine.input(&table.hash);
    }
    sha256::Hash::from_engine(engine).to_byte_array()
}

/// Errors of a digest or a comparison.
#[derive(Debug, thiserror::Error)]
pub enum DigestError {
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

    /// What two folders have both, or why they cannot be compared: other
    /// last blocks. Groups made at another height or with other rules are a
    /// difference, which [`compare`] reports.
    ///
    /// # Errors
    ///
    /// Returns [`DigestError::Refused`] if the last blocks differ.
    pub fn of_both(first: &State, second: &State) -> Result<Self, DigestError> {
        if first.tip != second.tip {
            return Err(DigestError::Refused(format!(
                "the folders end at other blocks: the first at {}, the second at {}",
                height_text(first.tip),
                height_text(second.tip)
            )));
        }
        let covered = first.covered.min(second.covered);
        let grouping = match (first.grouping, second.grouping) {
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
            tip: first.tip,
            covered,
            flags: first.covered == second.covered,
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
        "links" | "sources" => engine_by_tx(reader, table, heights, emit)?,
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
        "spends" => {
            for row in reader.spend_rows()? {
                let (key, spender) = row?;
                // A spent coin of a block above the cut is not read.
                if spender.height.0 < heights && !emit(&key.encode(), &spender.encode()) {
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

/// The rows of a table that has one row per transaction: `links` or
/// `sources`.
fn engine_by_tx(
    reader: &Reader,
    table: &str,
    heights: u32,
    emit: &mut Emit<'_>,
) -> Result<(), DigestError> {
    for height in (0..heights).map(Height) {
        let logs = reader.logs();
        let rows: Option<Vec<Vec<u8>>> = if table == "links" {
            let links = logs.links_block(height).map_err(engine::Error::from)?;
            links.map(|rows| rows.iter().map(Encode::encode).collect())
        } else {
            let sources = logs.sources_block(height).map_err(engine::Error::from)?;
            sources.map(|rows| rows.iter().map(|row| encode_row(row)).collect())
        };
        for (index, value) in rows
            .ok_or(DigestError::Missing(height.0))?
            .iter()
            .enumerate()
        {
            let key = LinksKey {
                height,
                tx_index: TxIndex(u32::try_from(index).unwrap_or(u32::MAX)),
            };
            if !emit(&key.encode(), value) {
                return Ok(());
            }
        }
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
        for row in reader.bucket(Level::Day, day)? {
            let (addr_id, value) = row?;
            if !emit(&day_key(day, addr_id.0), &value.encode()) {
                return Ok(());
            }
        }
    }

    Ok(())
}

fn engine_edges(reader: &mut Reader, cut: &Cut, emit: &mut Emit<'_>) -> Result<(), DigestError> {
    for day in days(first_time(reader)?, cut.covered) {
        for row in reader.edges(Level::Day, day)? {
            let ((from, to), count) = row?;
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
            for row in rows {
                let (id, value) = row?;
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

/// How two folders differ in a table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Difference {
    /// The table.
    pub table: String,
    /// The first folder's hash of it.
    pub first: TableDigest,
    /// The second folder's.
    pub second: TableDigest,
    /// The first key that differs, in hex, and how.
    pub at: String,
}

/// What [`compare`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Comparison {
    /// What was read of both.
    pub cut: Cut,
    /// Each table's hash, the same in both folders where it is not among the
    /// differences: the first folder's.
    pub tables: Vec<TableDigest>,
    /// The tables that differ.
    pub differences: Vec<Difference>,
}

/// A row: its key and value.
type Row = (Vec<u8>, Vec<u8>);

/// Reads two lists of rows in key order into the two hashers, and says which
/// key differs first, and how.
fn merge(
    mut first: impl FnMut() -> Option<Row>,
    mut second: impl FnMut() -> Option<Row>,
    left: &mut TableHasher,
    right: &mut TableHasher,
) -> Option<String> {
    let mut found = None;
    let (mut a, mut b) = (first(), second());
    while a.is_some() || b.is_some() {
        let order = match (&a, &b) {
            (Some(a), Some(b)) => a.0.cmp(&b.0),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        if found.is_none() {
            found = match (order, &a, &b) {
                (std::cmp::Ordering::Less, Some(a), _) => {
                    Some(format!("{}: missing from the second", hex(&a.0)))
                }
                (std::cmp::Ordering::Greater, _, Some(b)) => {
                    Some(format!("{}: missing from the first", hex(&b.0)))
                }
                (_, Some(a), Some(b)) if a.1 != b.1 => Some(format!(
                    "{}: the first has {}, the second {}",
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
            a = first();
        }
        if order.is_ge() {
            let (key, value) = b.take().unwrap_or_default();
            right.row(&key, &value);
            b = second();
        }
    }

    found
}

/// Compares every table of [`TABLES`] of the two folders, as far as both go,
/// row by row. Groups made at other heights or with other rules count as a
/// difference of `groups`.
///
/// # Errors
///
/// Returns [`DigestError::Refused`] if the folders end at other blocks, and
/// an error if either cannot be read.
pub fn compare(first: &mut Reader, second: &mut Reader) -> Result<Comparison, DigestError> {
    let (first_state, second_state) = (engine_state(first)?, engine_state(second)?);
    let cut = Cut::of_both(&first_state, &second_state)?;
    let mut tables = Vec::new();
    let mut differences = Vec::new();

    for table in TABLES {
        let (to_first, from_first) = bounded::<Row>(1024);
        let (to_second, from_second) = bounded::<Row>(1024);
        let (mut left, mut right) = (TableHasher::new(table), TableHasher::new(table));

        let (at, first_read, second_read) = std::thread::scope(|scope| {
            let cut = &cut;
            let (first, second) = (&mut *first, &mut *second);
            let first_side = scope.spawn(move || {
                engine_rows(first, table, cut, &mut |key, value| {
                    to_first.send((key.to_vec(), value.to_vec())).is_ok()
                })
            });
            let second_side = scope.spawn(move || {
                engine_rows(second, table, cut, &mut |key, value| {
                    to_second.send((key.to_vec(), value.to_vec())).is_ok()
                })
            });

            let at = merge(
                || from_first.recv().ok(),
                || from_second.recv().ok(),
                &mut left,
                &mut right,
            );
            let failed = || Err(DigestError::Refused("a reading thread failed".into()));

            (
                at,
                first_side.join().unwrap_or_else(|_| failed()),
                second_side.join().unwrap_or_else(|_| failed()),
            )
        });
        first_read?;
        second_read?;

        let (first_digest, second_digest) = (left.finish(), right.finish());
        if first_digest != second_digest {
            differences.push(Difference {
                table: table.to_owned(),
                first: first_digest.clone(),
                second: second_digest,
                at: at.unwrap_or_else(|| "the same rows, another hash".into()),
            });
        }
        tables.push(first_digest);
    }

    if first_state.grouping.is_some() != second_state.grouping.is_some()
        || (first_state.grouping.is_some() && cut.grouping.is_none())
    {
        let none = |table: &str| TableHasher::new(table).finish();
        differences.push(Difference {
            table: "groups".to_owned(),
            first: none("groups"),
            second: none("groups"),
            at: format!(
                "the groups were made differently: the first {:?}, the second {:?}",
                first_state.grouping, second_state.grouping
            ),
        });
    }

    Ok(Comparison {
        cut,
        tables,
        differences,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash_of(rows: &[(&[u8], &[u8])]) -> [u8; 32] {
        let mut table = TableHasher::new("t");
        for (key, value) in rows {
            table.row(key, value);
        }
        let digest = table.finish();
        assert_eq!(digest.rows, rows.len() as u64);
        digest.hash
    }

    #[test]
    fn the_same_rows_hash_alike_and_moved_bytes_do_not() {
        let rows: [(&[u8], &[u8]); 2] = [(b"a", b"bc"), (b"d", b"e")];
        assert_eq!(hash_of(&rows), hash_of(&rows));
        assert_ne!(hash_of(&rows), hash_of(&[(b"a", b"b"), (b"d", b"e")]));
        // The same bytes in all, cut differently.
        assert_ne!(hash_of(&rows), hash_of(&[(b"ab", b"c"), (b"d", b"e")]));
        assert_ne!(hash_of(&rows), hash_of(&[(b"a", b"bc")]));
    }

    #[test]
    fn the_first_key_that_differs_is_named() {
        let row = |key: u8, value: u8| (vec![key], vec![value]);
        let at = |first: &[Row], second: &[Row]| {
            let (mut a, mut b) = (first.iter().cloned(), second.iter().cloned());
            let (mut left, mut right) = (TableHasher::new("t"), TableHasher::new("t"));
            let at = merge(|| a.next(), || b.next(), &mut left, &mut right);
            let (left, right) = (left.finish(), right.finish());
            assert_eq!(
                (left.rows, right.rows),
                (first.len() as u64, second.len() as u64)
            );
            assert_eq!(left.hash == right.hash, at.is_none());
            at
        };
        let rows = [row(1, 1), row(3, 3), row(5, 5)];

        assert_eq!(at(&rows, &rows), None);
        assert_eq!(
            at(&rows, &[row(1, 1), row(3, 4), row(5, 6)]).unwrap(),
            "03: the first has 03, the second 04"
        );
        assert_eq!(
            at(&rows, &[row(1, 1), row(5, 5)]).unwrap(),
            "03: missing from the second"
        );
        assert_eq!(
            at(&rows, &[row(1, 1), row(2, 2), row(3, 3), row(5, 5)]).unwrap(),
            "02: missing from the first"
        );
        assert_eq!(
            at(&rows, &rows[..2]).unwrap(),
            "05: missing from the second"
        );
        assert_eq!(at(&[], &rows).unwrap(), "01: missing from the first");
    }
}
