//! The history and address tables, with the rows that are not in them yet.
//!
//! The files hold the blocks that no reorg can reach any more: at a save,
//! all but the newest 101. What is newer is in memory, and is made again
//! from the logs when the folder is opened.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksEntry, LinksValue};
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::records::undo::UNDO_BLOCKS;
use logs::{Logs, Section};
use sorted::{AddrDict, History, Options, Store};

use crate::Error;

/// Their numbers among the parts of the logs' list.
const HISTORY: u8 = 1;
const ADDRESSES: u8 = 2;

type Row = (ThreadsKey, ThreadsValue);

pub(crate) struct Tables {
    history: Store<History>,
    addresses: Store<AddrDict>,
    /// The history rows that are not in the files.
    rows: BTreeMap<ThreadsKey, ThreadsValue>,
    /// The addresses that are not in the files.
    ids: BTreeMap<[u8; 32], AddrId>,
    /// The first block whose history rows are not in the files.
    history_from: u32,
    /// The first block whose addresses are not in the files.
    addresses_from: u32,
}

/// The section of `part` in the list, or `None` before the first save.
fn section(sections: &[Section], part: u8) -> Option<&Section> {
    sections.iter().find(|section| section.part == part)
}

/// The RAM split sets the tables' shares. Until then they are not limited.
fn unlimited(options: Options) -> Options {
    Options {
        ram_bytes: u64::MAX,
        ..options
    }
}

impl Tables {
    /// Opens the tables of `dir` as the list of `logs` names them, and makes
    /// the rows of the newer blocks again.
    pub(crate) fn open(dir: &Path, logs: &Logs) -> Result<Self, Error> {
        let history = section(logs.sections(), HISTORY);
        let addresses = section(logs.sections(), ADDRESSES);
        let bytes = |section: Option<&Section>| section.map_or(Vec::new(), |s| s.bytes.clone());

        let mut tables = Self {
            history: Store::open(
                &dir.join("tables/history"),
                &bytes(history),
                unlimited(Options::ids()),
            )?,
            addresses: Store::open(
                &dir.join("tables/addresses"),
                &bytes(addresses),
                unlimited(Options::hashes()),
            )?,
            rows: BTreeMap::new(),
            ids: BTreeMap::new(),
            history_from: history.map_or(0, |section| section.replay_from),
            addresses_from: addresses.map_or(0, |section| section.replay_from),
        };
        tables.history.sweep()?;
        tables.addresses.sweep()?;
        tables.replay(logs)?;

        Ok(tables)
    }

    fn replay(&mut self, logs: &Logs) -> Result<(), Error> {
        for height in self.history_from.min(self.addresses_from)..logs.blocks() {
            let height = Height(height);
            if height.0 >= self.addresses_from {
                let record = logs.block(height)?.ok_or(Error::Missing(height.0))?;
                let new = logs
                    .new_addresses(height)?
                    .ok_or(Error::Missing(height.0))?;
                self.add_addresses(record.first_addr_id, &new);
            }
            if height.0 >= self.history_from {
                let links = logs.links_block(height)?.ok_or(Error::Missing(height.0))?;
                let rows = self.rows_of(height, &links)?;
                self.add_rows(rows);
            }
        }

        Ok(())
    }

    /// The id of the address, if it has one.
    pub(crate) fn addr_id(&self, script_hash: &[u8; 32]) -> Result<Option<AddrId>, Error> {
        if let Some(&addr_id) = self.ids.get(script_hash) {
            return Ok(Some(addr_id));
        }

        Ok(self
            .addresses
            .get(script_hash)?
            .map(|bytes| AddrId(u32::from_be_bytes(bytes))))
    }

    /// The history of an address, oldest first.
    pub(crate) fn history(&self, addr_id: AddrId) -> Result<Vec<Row>, Error> {
        let mut rows = self
            .history
            .history(addr_id)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.extend(self.unsaved(addr_id).map(|(&key, &value)| (key, value)));

        Ok(rows)
    }

    /// The last row of an address, which holds its balance.
    pub(crate) fn last(&self, addr_id: AddrId) -> Result<Option<Row>, Error> {
        if let Some((&key, &value)) = self.unsaved(addr_id).next_back() {
            return Ok(Some((key, value)));
        }

        Ok(self.history.last(addr_id)?)
    }

    fn unsaved(
        &self,
        addr_id: AddrId,
    ) -> std::collections::btree_map::Range<'_, ThreadsKey, ThreadsValue> {
        let key = |height, tx_index| ThreadsKey {
            addr_id,
            height: Height(height),
            tx_index: TxIndex(tx_index),
        };

        self.rows.range(key(0, 0)..=key(u32::MAX, u32::MAX))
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

    /// Takes the new addresses of a block, whose ids start at `first`.
    pub(crate) fn add_addresses(&mut self, first: AddrId, script_hashes: &[[u8; 32]]) {
        self.ids.extend(
            (first.0..)
                .zip(script_hashes)
                .map(|(addr_id, &script_hash)| (script_hash, AddrId(addr_id))),
        );
    }

    /// Writes what is out of reach of a reorg to the files, merges what is
    /// due, and returns the sections to commit. After an error the tables
    /// are not fit for use.
    pub(crate) fn write(&mut self, logs: &Logs) -> Result<Vec<Section>, Error> {
        let end = logs
            .blocks()
            .saturating_sub(UNDO_BLOCKS + 1)
            .max(self.history_from)
            .max(self.addresses_from);
        let first_kept = match logs.block(Height(end))? {
            Some(record) => record.first_addr_id,
            None => AddrId(logs.addresses()),
        };

        let rows: Vec<Row> = self
            .rows
            .extract_if(.., |key, _| key.height.0 < end)
            .collect();
        self.history.flush(rows)?;
        let ids: Vec<_> = self
            .ids
            .extract_if(.., |_, addr_id| *addr_id < first_kept)
            .map(|(script_hash, addr_id)| (script_hash, Some(addr_id.0.to_be_bytes())))
            .collect();
        self.addresses.flush(ids)?;
        self.history_from = end;
        self.addresses_from = end;

        while self.history.merge_step()? {}
        while self.addresses.merge_step()? {}

        Ok(vec![
            Section {
                part: HISTORY,
                replay_from: end,
                keep_id: None,
                bytes: self.history.section(),
            },
            Section {
                part: ADDRESSES,
                replay_from: end,
                keep_id: Some(first_kept.0),
                bytes: self.addresses.section(),
            },
        ])
    }

    /// Deletes the files that `sections`, now committed, no longer name.
    pub(crate) fn committed(&mut self, sections: &[Section]) -> Result<(), Error> {
        if let Some(history) = section(sections, HISTORY) {
            self.history.committed(&history.bytes)?;
        }
        if let Some(addresses) = section(sections, ADDRESSES) {
            self.addresses.committed(&addresses.bytes)?;
        }

        Ok(())
    }
}
