//! The history, address and spends tables, with the rows that are not in
//! them yet.
//!
//! The files hold the blocks that no reorg can reach any more: at a save,
//! all but the newest 101. What is newer is in memory, and is made again
//! from the logs when the folder is opened.
//!
//! A save takes the tables away to another thread with the rows it writes,
//! which stay readable here until it brings the tables back.

use std::collections::{BTreeMap, HashMap, btree_map};
use std::path::Path;
use std::sync::Arc;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksEntry, LinksKey, LinksValue};
use codec::records::sources::Source;
use codec::records::spends::SpendsKey;
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::{Decode, Encode};
use logs::Section;
use sorted::{AddrDict, Fixed, History, Options, Snapshot, Store};

use crate::Error;

/// Their numbers among the parts of the logs' list.
pub(crate) const HISTORY: u8 = 1;
pub(crate) const ADDRESSES: u8 = 2;
pub(crate) const SPENDS: u8 = 5;

type Row = (ThreadsKey, ThreadsValue);

/// The spends table: a [`SpendsKey`] to the [`LinksKey`] of the spender.
pub(crate) type Spends = Fixed<16, 8>;

/// A spent coin and the transaction that spent it.
pub(crate) type Spend = (SpendsKey, LinksKey);

/// The tables' writers.
pub(crate) struct Stores {
    pub(crate) history: Store<History>,
    pub(crate) addresses: Store<AddrDict>,
    pub(crate) spends: Store<Spends>,
}

/// The rows a save writes.
#[derive(Default)]
struct Frozen {
    rows: BTreeMap<ThreadsKey, ThreadsValue>,
    ids: BTreeMap<[u8; 32], AddrId>,
    spends: BTreeMap<SpendsKey, LinksKey>,
}

/// The tables and rows of one save, for the thread that writes them.
pub(crate) struct Write {
    stores: Stores,
    frozen: Arc<Frozen>,
    history_from: u32,
    addresses_from: u32,
    spends_from: u32,
    /// The first `addr_id` that is not in the files once they are written.
    keep_id: u32,
}

pub(crate) struct Tables {
    /// What reads of saved rows go through.
    history: Snapshot<History>,
    addresses: Snapshot<AddrDict>,
    spends: Snapshot<Spends>,
    /// `None` while a save has them.
    stores: Option<Stores>,
    /// The history rows that no save has taken.
    rows: BTreeMap<ThreadsKey, ThreadsValue>,
    /// The addresses that no save has taken.
    ids: BTreeMap<[u8; 32], AddrId>,
    /// The spent coins that no save has taken.
    spent: BTreeMap<SpendsKey, LinksKey>,
    /// The rows of the save that runs.
    frozen: Arc<Frozen>,
    /// The first block whose history rows no save has taken.
    history_from: u32,
    /// The first block whose addresses no save has taken.
    addresses_from: u32,
    /// The first block whose spent coins no save has taken.
    spends_from: u32,
}

/// The section of `part` in the list, or `None` before the first save.
fn section(sections: &[Section], part: u8) -> Option<&Section> {
    sections.iter().find(|section| section.part == part)
}

/// The spends rows of the block at `height`: each coin it spends, with the
/// transaction that spends it. `sources` has the coins of each transaction,
/// and `spent` the same coins one after the other, with their outpoints.
///
/// # Errors
///
/// Returns [`Error::Sources`] if the two do not list the same coins.
pub(crate) fn spends_of(
    height: Height,
    sources: &[Vec<Source>],
    spent: &[(UtxoKey, UtxoValue)],
) -> Result<Vec<Spend>, Error> {
    let wrong = || Error::Sources { height: height.0 };
    let mut coins = spent.iter();
    let mut spends = Vec::with_capacity(spent.len());

    for (tx_index, sources) in (0..).zip(sources) {
        let spender = LinksKey {
            height,
            tx_index: TxIndex(tx_index),
        };
        for &source in sources {
            let &(outpoint, coin) = coins.next().ok_or_else(wrong)?;
            if Source::from(coin) != source {
                return Err(wrong());
            }
            let key = SpendsKey {
                addr_id: coin.addr_id,
                made: coin.made,
                vout: outpoint.vout,
            };
            spends.push((key, spender));
        }
    }
    if coins.next().is_some() {
        return Err(wrong());
    }

    Ok(spends)
}

/// The rows of an address among those in memory.
fn of_address(
    rows: &BTreeMap<ThreadsKey, ThreadsValue>,
    addr_id: AddrId,
) -> btree_map::Range<'_, ThreadsKey, ThreadsValue> {
    let key = |height, tx_index| ThreadsKey {
        addr_id,
        height: Height(height),
        tx_index: TxIndex(tx_index),
    };

    rows.range(key(0, 0)..=key(u32::MAX, u32::MAX))
}

impl Tables {
    /// Opens the tables of `dir` as `sections`, the list, names them, each
    /// with at most `ram_bytes` until [`Tables::share`] sets its own.
    pub(crate) fn open(dir: &Path, sections: &[Section], ram_bytes: u64) -> Result<Self, Error> {
        let history = section(sections, HISTORY);
        let addresses = section(sections, ADDRESSES);
        let spends = section(sections, SPENDS);
        let bytes = |section: Option<&Section>| section.map_or(Vec::new(), |s| s.bytes.clone());
        let at_most = |options| Options {
            ram_bytes,
            ..options
        };

        let mut stores = Stores {
            history: Store::open(
                &dir.join("history"),
                &bytes(history),
                at_most(Options::history()),
            )?,
            addresses: Store::open(
                &dir.join("addresses"),
                &bytes(addresses),
                at_most(Options::hashes()),
            )?,
            // Its keys are asked for by range, which no filter helps.
            spends: Store::open(&dir.join("spends"), &bytes(spends), at_most(Options::ids()))?,
        };
        stores.history.sweep()?;
        stores.addresses.sweep()?;
        stores.spends.sweep()?;

        Ok(Self {
            history: stores.history.keep(),
            addresses: stores.addresses.keep(),
            spends: stores.spends.keep(),
            stores: Some(stores),
            rows: BTreeMap::new(),
            ids: BTreeMap::new(),
            spent: BTreeMap::new(),
            frozen: Arc::default(),
            history_from: history.map_or(0, |section| section.replay_from),
            addresses_from: addresses.map_or(0, |section| section.replay_from),
            spends_from: spends.map_or(0, |section| section.replay_from),
        })
    }

    /// Over tables opened to read, which hold the history below block
    /// `history_from`, the addresses below `addresses_from` and the spent
    /// coins below `spends_from`.
    pub(crate) fn reader(
        history: Snapshot<History>,
        addresses: Snapshot<AddrDict>,
        spends: Snapshot<Spends>,
        [history_from, addresses_from, spends_from]: [u32; 3],
    ) -> Self {
        Self {
            history,
            addresses,
            spends,
            stores: None,
            rows: BTreeMap::new(),
            ids: BTreeMap::new(),
            spent: BTreeMap::new(),
            frozen: Arc::default(),
            history_from,
            addresses_from,
            spends_from,
        }
    }

    pub(crate) fn history_view(&self) -> Snapshot<History> {
        self.history.clone()
    }

    pub(crate) fn addresses_view(&self) -> Snapshot<AddrDict> {
        self.addresses.clone()
    }

    pub(crate) fn spends_view(&self) -> Snapshot<Spends> {
        self.spends.clone()
    }

    /// The first blocks whose history rows, addresses and spent coins are
    /// not in the files.
    pub(crate) fn replay_from(&self) -> [u32; 3] {
        [self.history_from, self.addresses_from, self.spends_from]
    }

    /// The id of the address, if it has one.
    pub(crate) fn addr_id(&self, script_hash: &[u8; 32]) -> Result<Option<AddrId>, Error> {
        let unsaved = self.ids.get(script_hash);
        if let Some(&addr_id) = unsaved.or_else(|| self.frozen.ids.get(script_hash)) {
            return Ok(Some(addr_id));
        }

        Ok(self
            .addresses
            .get(script_hash)?
            .map(|bytes| AddrId(u32::from_be_bytes(bytes))))
    }

    /// The history of an address, oldest first.
    pub(crate) fn history(&self, addr_id: AddrId) -> Result<Vec<Row>, Error> {
        self.history_iter(addr_id)?.collect()
    }

    /// The history of an address, oldest first, read as it is asked for.
    pub(crate) fn history_iter(
        &self,
        addr_id: AddrId,
    ) -> Result<impl Iterator<Item = Result<Row, Error>> + '_, Error> {
        // A save that runs may have written its rows already, but the files
        // read here are those from before it.
        let unsaved = [&self.frozen.rows, &self.rows]
            .into_iter()
            .flat_map(move |rows| of_address(rows, addr_id))
            .map(|(&key, &value)| Ok((key, value)));
        let saved = self.history.history(addr_id)?;

        Ok(saved.map(|row| row.map_err(Error::from)).chain(unsaved))
    }

    /// The last row of an address that is not in the files read here.
    pub(crate) fn unsaved_last(&self, addr_id: AddrId) -> Option<Row> {
        of_address(&self.rows, addr_id)
            .next_back()
            .or_else(|| of_address(&self.frozen.rows, addr_id).next_back())
            .map(|(&key, &value)| (key, value))
    }

    /// The last row of an address, which holds its balance.
    fn last(&self, addr_id: AddrId) -> Result<Option<Row>, Error> {
        if let Some(row) = self.unsaved_last(addr_id) {
            return Ok(Some(row));
        }

        Ok(self.history.last(addr_id)?)
    }

    /// The history rows of a block, from its links. Nothing changes.
    pub(crate) fn rows_of(&self, height: Height, links: &[LinksValue]) -> Result<Vec<Row>, Error> {
        let mut rows = Vec::new();
        // The last row of each address of this block, so far.
        let mut last: HashMap<AddrId, Option<Row>> = HashMap::new();

        for (tx_index, row) in (0..).zip(links) {
            let tx_index = TxIndex(tx_index);
            let amount = |side: &[LinksEntry], addr_id| {
                side.iter()
                    .find(|entry| entry.addr_id == addr_id)
                    .map(|entry| entry.amount)
            };
            // Each address once, also when it is on both sides.
            let inputs = row.inputs.iter();
            let outputs = row.outputs.iter();
            let addresses = inputs.map(|entry| entry.addr_id).chain(
                outputs
                    .map(|entry| entry.addr_id)
                    .filter(|&addr_id| amount(&row.inputs, addr_id).is_none()),
            );
            for addr_id in addresses {
                let key = ThreadsKey {
                    addr_id,
                    height,
                    tx_index,
                };
                let before = match last.get(&addr_id) {
                    Some(&before) => before,
                    None => self.last(addr_id)?,
                };
                // A row that is already there would be counted twice.
                if before.is_some_and(|(last, _)| last >= key) {
                    return Err(Error::OldRow {
                        height: height.0,
                        addr_id: addr_id.0,
                    });
                }
                let balance = before
                    .map_or(0, |(_, value)| value.balance)
                    .checked_add(amount(&row.outputs, addr_id).unwrap_or(0))
                    .and_then(|sum| sum.checked_sub(amount(&row.inputs, addr_id).unwrap_or(0)))
                    .ok_or(Error::Balance {
                        height: height.0,
                        addr_id: addr_id.0,
                    })?;
                let new = (key, ThreadsValue { balance });
                last.insert(addr_id, Some(new));
                rows.push(new);
            }
        }

        Ok(rows)
    }

    pub(crate) fn add_rows(&mut self, rows: Vec<Row>) {
        self.rows.extend(rows);
    }

    pub(crate) fn add_spends(&mut self, spends: Vec<Spend>) {
        self.spent.extend(spends);
    }

    /// The spent coins of one address that the transaction at `made` made:
    /// the output position and the spender of each, by position.
    pub(crate) fn spends(
        &self,
        addr_id: AddrId,
        made: LinksKey,
    ) -> Result<Vec<(u32, LinksKey)>, Error> {
        let key = |vout| SpendsKey {
            addr_id,
            made,
            vout,
        };
        let (first, last) = (key(0), key(u32::MAX));

        let mut found = BTreeMap::new();
        for row in self.spends.range(first.encode(), last.encode())? {
            let (key, value) = row?;
            // A spent coin is never taken back from the files.
            if let Some(value) = value {
                let spender = LinksKey::decode(&value).map_err(Error::Spend)?;
                found.insert(SpendsKey::decode(&key).map_err(Error::Spend)?.vout, spender);
            }
        }
        for rows in [&self.frozen.spends, &self.spent] {
            let unsaved = rows.range(first..=last);
            found.extend(unsaved.map(|(key, &spender)| (key.vout, spender)));
        }

        Ok(found.into_iter().collect())
    }

    /// Takes the new addresses of a block, whose ids start at `first`.
    pub(crate) fn add_addresses(&mut self, first: AddrId, script_hashes: &[[u8; 32]]) {
        self.ids.extend(
            (first.0..)
                .zip(script_hashes)
                .map(|(addr_id, &script_hash)| (script_hash, AddrId(addr_id))),
        );
    }

    /// The history rows, addresses and spent coins a save up to `end` would
    /// write, whose addresses end before `keep_id`.
    pub(crate) fn below(&self, end: u32, keep_id: AddrId) -> [u64; 3] {
        let rows = self.rows.keys().filter(|key| key.height.0 < end).count();
        let ids = self.ids.values().filter(|&&id| id < keep_id).count();
        let spent = self.spent.values();
        let spends = spent.filter(|spender| spender.height.0 < end).count();

        [rows as u64, ids as u64, spends as u64]
    }

    /// Drops the rows of the blocks from `height` on, whose addresses start
    /// at `first`. No save may have the tables, and the files never hold
    /// these.
    pub(crate) fn cut(&mut self, height: u32, first: AddrId) {
        self.rows.retain(|key, _| key.height.0 < height);
        self.ids.retain(|_, addr_id| *addr_id < first);
        self.spent.retain(|_, spender| spender.height.0 < height);
    }

    /// History rows, addresses and spent coins that are in memory only.
    pub(crate) fn unsaved(&self) -> u64 {
        (self.rows.len() + self.ids.len() + self.spent.len()) as u64
    }

    /// Sets the shares of memory of the history, address and spends tables,
    /// and the most that readers' views of each may keep.
    pub(crate) fn share(
        &mut self,
        [history, addresses, spends]: [u64; 3],
        views: u64,
    ) -> Result<(), Error> {
        if let Some(stores) = &mut self.stores {
            stores.history.set_views_bytes(views);
            stores.addresses.set_views_bytes(views);
            stores.spends.set_views_bytes(views);
            stores.history.set_ram_bytes(history)?;
            stores.addresses.set_ram_bytes(addresses)?;
            stores.spends.set_ram_bytes(spends)?;
        }

        Ok(())
    }

    /// The smallest shares the files of the history, address and spends
    /// tables run in as they are now, unless a save has the tables.
    pub(crate) fn held(&self) -> [u64; 3] {
        self.stores.as_ref().map_or([0; 3], |stores| {
            [
                stores.history.minimum_bytes(0),
                stores.addresses.minimum_bytes(0),
                stores.spends.minimum_bytes(0),
            ]
        })
    }

    /// Whether the tables, with what their merges hold, can live in these
    /// shares.
    pub(crate) fn fits(&self, [history, addresses, spends]: [u64; 3]) -> bool {
        self.stores.as_ref().is_none_or(|stores| {
            stores.history.minimum_bytes(0) <= history
                && stores.addresses.minimum_bytes(0) <= addresses
                && stores.spends.minimum_bytes(0) <= spends
        })
    }

    /// Takes the tables and what is below block `end`, whose addresses end
    /// before `keep_id`, for a save. [`Tables::finish`] brings them back.
    pub(crate) fn freeze(&mut self, end: u32, keep_id: AddrId) -> Result<Write, Error> {
        // A save that did not come back took them.
        let stores = self.stores.take().ok_or(Error::Failed)?;
        let history_from = end.max(self.history_from);
        let addresses_from = end.max(self.addresses_from);
        let spends_from = end.max(self.spends_from);
        self.frozen = Arc::new(Frozen {
            rows: self
                .rows
                .extract_if(.., |key, _| key.height.0 < end)
                .collect(),
            ids: self
                .ids
                .extract_if(.., |_, addr_id| *addr_id < keep_id)
                .collect(),
            spends: self
                .spent
                .extract_if(.., |_, spender| spender.height.0 < end)
                .collect(),
        });
        self.history_from = history_from;
        self.addresses_from = addresses_from;
        self.spends_from = spends_from;

        Ok(Write {
            stores,
            frozen: Arc::clone(&self.frozen),
            history_from,
            addresses_from,
            spends_from,
            keep_id: keep_id.0,
        })
    }

    /// Takes the written tables back: their new files come in and the rows
    /// they hold go out at once.
    pub(crate) fn finish(&mut self, mut write: Write) {
        self.history = write.stores.history.keep();
        self.addresses = write.stores.addresses.keep();
        self.spends = write.stores.spends.keep();
        self.stores = Some(write.stores);
        self.frozen = Arc::default();
    }

    /// The tables, unless a save has them.
    pub(crate) fn stores(&mut self) -> Option<&mut Stores> {
        self.stores.as_mut()
    }

    /// Reads what merges installed from now on.
    pub(crate) fn refresh(&mut self) {
        if let Some(stores) = &mut self.stores {
            self.history = stores.history.keep();
            self.addresses = stores.addresses.keep();
            self.spends = stores.spends.keep();
        }
    }

    /// The files of the three tables.
    pub(crate) fn files(&self) -> usize {
        self.history.files() + self.addresses.files() + self.spends.files()
    }

    /// The most runs a slice of any of the tables has.
    #[cfg(test)]
    pub(crate) fn most_runs(&self) -> usize {
        let runs = self.history.most_runs().max(self.addresses.most_runs());

        runs.max(self.spends.most_runs())
    }
}

impl Write {
    /// The tables, for the merges that run beside the save.
    pub(crate) fn stores(&mut self) -> &mut Stores {
        &mut self.stores
    }

    /// Writes the history rows to the files.
    pub(crate) fn flush_history(&mut self) -> Result<(), Error> {
        let rows = self.frozen.rows.iter().map(|(&key, &value)| (key, value));
        Ok(self.stores.history.flush(rows)?)
    }

    /// Writes the addresses to the files.
    pub(crate) fn flush_addresses(&mut self) -> Result<(), Error> {
        Ok(self.stores.addresses.flush(
            self.frozen
                .ids
                .iter()
                .map(|(&script_hash, addr_id)| (script_hash, Some(addr_id.0.to_be_bytes()))),
        )?)
    }

    /// Writes the spent coins to the files.
    pub(crate) fn flush_spends(&mut self) -> Result<(), Error> {
        let rows = self.frozen.spends.iter();
        let rows = rows.map(|(key, spender)| (key.encode(), Some(spender.encode())));

        Ok(self.stores.spends.flush(rows)?)
    }

    /// The sections to commit, with the files as they are now.
    pub(crate) fn sections(&self) -> [Section; 3] {
        [
            Section {
                part: HISTORY,
                replay_from: self.history_from,
                keep_id: None,
                bytes: self.stores.history.section(),
            },
            Section {
                part: ADDRESSES,
                replay_from: self.addresses_from,
                keep_id: Some(self.keep_id),
                bytes: self.stores.addresses.section(),
            },
            Section {
                part: SPENDS,
                replay_from: self.spends_from,
                keep_id: None,
                bytes: self.stores.spends.section(),
            },
        ]
    }

    /// Deletes the files that `sections`, now committed, no longer name.
    pub(crate) fn committed(&mut self, sections: &[Section]) -> Result<(), Error> {
        if let Some(history) = section(sections, HISTORY) {
            self.stores.history.committed(&history.bytes)?;
        }
        if let Some(addresses) = section(sections, ADDRESSES) {
            self.stores.addresses.committed(&addresses.bytes)?;
        }
        if let Some(spends) = section(sections, SPENDS) {
            self.stores.spends.committed(&spends.bytes)?;
        }

        Ok(())
    }
}

impl Tables {
    /// The history rows of the newest blocks, which no table holds, in key
    /// order. A reader has no save running, so these are all of them.
    pub(crate) fn unsaved_rows(&self) -> impl Iterator<Item = (&ThreadsKey, &ThreadsValue)> {
        self.rows.iter()
    }

    /// The saved history rows, to read in place.
    pub(crate) fn history_view_ref(&self) -> &Snapshot<History> {
        &self.history
    }

    /// The spent coins of the newest blocks, which no table holds, in key
    /// order. A reader has no save running, so these are all of them.
    pub(crate) fn unsaved_spends(&self) -> impl Iterator<Item = (&SpendsKey, &LinksKey)> {
        self.spent.iter()
    }

    /// The saved spent coins, to read in place.
    pub(crate) fn spends_view_ref(&self) -> &Snapshot<Spends> {
        &self.spends
    }

    /// The saved addresses, to read in place.
    pub(crate) fn addresses_view_ref(&self) -> &Snapshot<AddrDict> {
        &self.addresses
    }

    /// The addresses first seen in the newest blocks, by script hash.
    pub(crate) fn unsaved_ids(&self) -> impl Iterator<Item = (&[u8; 32], &AddrId)> {
        self.ids.iter()
    }
}
