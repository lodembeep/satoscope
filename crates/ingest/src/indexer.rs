//! Turns blocks into index rows: `blocks`, `addr_dict`, `links` and
//! `threads`, plus the UTXO map that resolves inputs to addresses, and an
//! undo record for each of the last blocks.
//!
//! `OP_RETURN` outputs are not addresses. They are already gone from a
//! [`PreparedBlock`], so they get no id and appear in no table, and their
//! amounts in no balance.
//!
//! Each `threads` row holds the balance of its address after that
//! transaction: the balance after the address's previous row, plus what it
//! received, minus what it sent.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use bitcoin::OutPoint;
use bitcoin::hashes::Hash;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::addr_dict::{AddrDictKey, AddrDictValue};
use codec::records::blocks::{BlockKey, BlockValue};
use codec::records::edges::{BigEdgeTxKey, DayEdges, EdgeKey};
use codec::records::flags::AddrFlags;
use codec::records::links::{LinksEntry, LinksKey, LinksValue};
use codec::records::rollups::{Day, DayRollupKey, DayRollupValue, RollupMark};
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::records::undo::UndoValue;
use codec::records::utxo::{UtxoKey, UtxoValue};
use heed::{Env, RoTxn, RwTxn};
use index::IndexError;
use index::addr_dict::AddrDictDb;
use index::blocks::BlocksDb;
use index::edges::EdgesDb;
use index::flags::FlagsDb;
use index::links::LinksDb;
use index::rollups::RollupsDb;
use index::threads::ThreadsDb;
use index::undo::{UNDO_BLOCKS, UndoDb};
use index::utxo_cache::UtxoCache;

use rayon::prelude::*;

use crate::memory::Memory;
use crate::prepare::{PreparedBlock, PreparedTx};
use crate::script_cache::ScriptCache;

/// Keys read ahead in each read transaction. Kept short, since pages that
/// a reader still sees cannot be reused, which makes the file grow.
const READ_KEYS: usize = 256;

/// Error produced while indexing a block.
#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    /// A database read or write failed.
    #[error("database error: {0}")]
    Db(#[from] IndexError),

    /// Every `addr_id` is taken.
    #[error("no addr_id left to allocate")]
    AddrIdsExhausted,

    /// A replayed output has an address the index does not know.
    #[error("block {height} was indexed, but one of its addresses has no addr_id")]
    MissingAddr {
        /// Height of the block holding the output.
        height: u32,
    },

    /// An input spends a coin that is not in the UTXO map.
    #[error("block {height} spends unknown coin {outpoint}")]
    MissingCoin {
        /// Height of the block holding the input.
        height: u32,
        /// The coin it tried to spend.
        outpoint: OutPoint,
    },

    /// A transaction sends more than its address holds.
    #[error("block {height} takes the balance of addr_id {addr_id} below zero")]
    NegativeBalance {
        /// Height of the block holding the transaction.
        height: u32,
        /// The address.
        addr_id: u32,
    },

    /// An amount or a balance does not fit in a u64.
    #[error("block {height} takes an amount of addr_id {addr_id} above 2^64 satoshis")]
    AmountOverflow {
        /// Height of the block holding the transaction.
        height: u32,
        /// The address.
        addr_id: u32,
    },

    /// A count of a link on a day does not fit in a u32.
    #[error("addr_id {from} links to {to} in more than 2^32 transactions on day {day}")]
    EdgeOverflow {
        /// The day.
        day: u32,
        /// The input address.
        from: u32,
        /// The output address.
        to: u32,
    },

    /// A day rollup count does not fit in a u32.
    #[error("the day rollup of addr_id {addr_id} on day {day} has more than 2^32 transactions")]
    RollupOverflow {
        /// The day, counted from 1970-01-01.
        day: u32,
        /// The address.
        addr_id: u32,
    },
}

/// Gives every script its `addr_id`, stored in `addr_dict`.
///
/// Scripts seen during this run are cached in memory, which saves an LMDB
/// lookup when they come back.
pub struct Interner<'env> {
    addr_dict: AddrDictDb<'env>,
    next_addr_id: u64,
    cache: ScriptCache,
}

impl<'env> Interner<'env> {
    /// Creates an interner that continues after the ids already stored,
    /// with its cache sized by `memory`.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
    pub fn open(env: &'env Env, memory: Memory) -> Result<Self, IndexError> {
        let addr_dict = AddrDictDb::open(env)?;
        let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
        let next_addr_id = addr_dict.len(&rtxn)?;

        Ok(Self {
            addr_dict,
            next_addr_id,
            cache: ScriptCache::new(memory.generation),
        })
    }

    /// The next id to allocate.
    ///
    /// # Errors
    ///
    /// Returns [`IndexerError::AddrIdsExhausted`] if every id is taken.
    pub fn next_addr_id(&self) -> Result<AddrId, IndexerError> {
        u32::try_from(self.next_addr_id)
            .map(AddrId)
            .map_err(|_| IndexerError::AddrIdsExhausted)
    }

    /// Returns the `addr_id` of a script hash, allocating one if it is new.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails or every id is taken.
    pub fn intern(
        &mut self,
        wtxn: &mut RwTxn<'env>,
        script_hash: [u8; 32],
    ) -> Result<AddrId, IndexerError> {
        if let Some(addr_id) = self.lookup(wtxn, script_hash)? {
            return Ok(addr_id);
        }

        let addr_id = self.next_addr_id()?;
        self.addr_dict.put(
            wtxn,
            &AddrDictKey { script_hash },
            &AddrDictValue { addr_id },
        )?;
        self.next_addr_id += 1;
        self.cache.insert(script_hash, addr_id);

        Ok(addr_id)
    }

    /// Returns the `addr_id` of a script hash, or `None` if it has none.
    fn lookup(
        &mut self,
        txn: &RoTxn<'env>,
        script_hash: [u8; 32],
    ) -> Result<Option<AddrId>, IndexError> {
        if let Some(addr_id) = self.cache.get(&script_hash) {
            return Ok(Some(addr_id));
        }

        let value = self.addr_dict.get(txn, &AddrDictKey { script_hash })?;

        if let Some(value) = value {
            self.cache.insert(script_hash, value.addr_id);
        }

        Ok(value.map(|value| value.addr_id))
    }
}

/// Indexes blocks in chain order, genesis first.
///
/// `blocks`, `links` and `addr_dict` rows are written as blocks come in.
/// `threads` rows and UTXO changes are held in memory until
/// [`Indexer::flush`], which must be called before committing. So are the
/// balances of the addresses seen since then, since their rows are not on
/// disk yet.
///
/// After an error, drop the indexer and both transactions: its memory no
/// longer matches what is on disk.
pub struct Indexer<'env, 'utxo> {
    env: &'env Env,
    interner: Interner<'env>,
    blocks: BlocksDb<'env>,
    links: LinksDb<'env>,
    threads: ThreadsDb<'env>,
    rollups: RollupsDb<'env>,
    flags: FlagsDb<'env>,
    edges: EdgesDb<'env>,
    edge_bound: usize,
    edge_slice_pairs: usize,
    undo_db: UndoDb<'env>,
    utxo: UtxoCache<'utxo>,
    pending_threads: Vec<(ThreadsKey, ThreadsValue)>,

    /// The balance of each address after its last pending row.
    balances: HashMap<AddrId, u64>,

    /// The `addr_id`s from this one up were handed out since the last
    /// flush, so they have no row on disk.
    unsaved_addr_ids: u32,

    /// The undo record of the block being indexed, and its first `addr_id`.
    /// `None` while a block is replayed.
    undo: Option<(UndoValue, u32)>,
}

impl<'env, 'utxo> Indexer<'env, 'utxo> {
    /// Creates an indexer writing to the main index env and the UTXO map,
    /// with its caches sized by `memory`.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
    pub fn open(
        env: &'env Env,
        utxo: UtxoCache<'utxo>,
        memory: Memory,
    ) -> Result<Self, IndexError> {
        let interner = Interner::open(env, memory)?;
        let unsaved_addr_ids = interner.next_addr_id().map_or(u32::MAX, |id| id.0);

        Ok(Self {
            env,
            interner,
            blocks: BlocksDb::open(env)?,
            links: LinksDb::open(env)?,
            threads: ThreadsDb::open(env)?,
            rollups: RollupsDb::open(env)?,
            flags: FlagsDb::open(env)?,
            edges: EdgesDb::open(env)?,
            edge_bound: memory.edge_bound,
            edge_slice_pairs: memory.edge_slice_pairs,
            undo_db: UndoDb::open(env)?,
            utxo,
            pending_threads: Vec::new(),
            balances: HashMap::new(),
            unsaved_addr_ids,
            undo: None,
        })
    }

    /// Indexes `block` at `height`, which must be above every height
    /// already indexed.
    ///
    /// `wtxn` belongs to the main index env, `utxo_txn` to the UTXO map's
    /// own env.
    ///
    /// # Errors
    ///
    /// Returns an error if a database operation fails, every `addr_id` is
    /// taken, an input spends a coin that is not in the UTXO map, or a
    /// balance would go below zero.
    ///
    /// # Panics
    ///
    /// Panics if a transaction position exceeds `u32::MAX`, which no real
    /// block does.
    pub fn index_block(
        &mut self,
        block: &PreparedBlock,
        height: Height,
        wtxn: &mut RwTxn<'env>,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<(), IndexerError> {
        self.index_block_with(block, height, wtxn, utxo_txn, |_| {})
    }

    /// [`Indexer::index_block`], calling `on_tx` with the number of
    /// transactions indexed after each one.
    pub(crate) fn index_block_with(
        &mut self,
        block: &PreparedBlock,
        height: Height,
        wtxn: &mut RwTxn<'env>,
        utxo_txn: &RoTxn<'utxo>,
        mut on_tx: impl FnMut(usize),
    ) -> Result<(), IndexerError> {
        let first_addr_id = self.interner.next_addr_id()?;
        self.blocks.append(
            wtxn,
            &BlockKey { height },
            &BlockValue {
                hash: block.hash.to_byte_array(),
                header_time: block.header_time,
                first_addr_id,
            },
        )?;

        let undo = UndoValue {
            bits: block.bits,
            ..UndoValue::default()
        };
        self.undo = Some((undo, first_addr_id.0));

        // One transaction at a time, so that a later transaction can spend
        // the outputs of an earlier one in the same block.
        for (tx_index, tx) in block.txs.iter().enumerate() {
            let tx_index = TxIndex(u32::try_from(tx_index).expect("tx index fits in u32"));

            let mut inputs = self.spend_inputs(tx, height, utxo_txn)?;
            let (outputs, lost) =
                self.add_outputs(tx, height, utxo_txn, |interner, script_hash| {
                    interner.intern(wtxn, script_hash)
                })?;
            if !lost.is_empty() {
                inputs = summed(lost, height)?;
            }

            // One row per address, even when it is on both sides.
            for addr_id in unique(inputs.iter().chain(&outputs).map(|entry| entry.addr_id)) {
                let amount = |side: &[LinksEntry]| {
                    side.iter()
                        .find(|entry| entry.addr_id == addr_id)
                        .map_or(0, |entry| entry.amount)
                };
                let before = self.balance(wtxn, addr_id)?;
                // Added first, so that spending what the same transaction
                // pays back never looks like a negative balance.
                let balance = before
                    .checked_add(amount(&outputs))
                    .ok_or(IndexerError::AmountOverflow {
                        height: height.0,
                        addr_id: addr_id.0,
                    })?
                    .checked_sub(amount(&inputs))
                    .ok_or(IndexerError::NegativeBalance {
                        height: height.0,
                        addr_id: addr_id.0,
                    })?;

                self.balances.insert(addr_id, balance);
                self.pending_threads.push((
                    ThreadsKey {
                        addr_id,
                        height,
                        tx_index,
                    },
                    ThreadsValue { balance },
                ));
            }

            self.links.append(
                wtxn,
                &LinksKey { height, tx_index },
                &LinksValue { inputs, outputs },
            )?;
            on_tx(tx_index.0 as usize + 1);
        }

        let (undo, _) = self.undo.take().expect("set above");
        self.undo_db.put(wtxn, height, &undo)?;
        if let Some(old) = height.0.checked_sub(UNDO_BLOCKS) {
            self.undo_db.remove(wtxn, Height(old))?;
        }

        Ok(())
    }

    /// Applies a block that is already in the index to the UTXO map alone.
    ///
    /// # Errors
    ///
    /// Returns an error if a database read fails, or if the block does not
    /// match the index or the UTXO map.
    pub fn replay_block(
        &mut self,
        block: &PreparedBlock,
        height: Height,
        txn: &RoTxn<'env>,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<(), IndexerError> {
        for tx in &block.txs {
            self.spend_inputs(tx, height, utxo_txn)?;
            self.add_outputs(tx, height, utxo_txn, |interner, script_hash| {
                interner
                    .lookup(txn, script_hash)?
                    .ok_or(IndexerError::MissingAddr { height: height.0 })
            })?;
        }

        Ok(())
    }

    /// Writes the pending `threads` rows, in key order, and the pending
    /// UTXO changes.
    ///
    /// # Errors
    ///
    /// Returns an error if a database write fails.
    pub fn flush(
        &mut self,
        wtxn: &mut RwTxn<'env>,
        utxo_wtxn: &mut RwTxn<'utxo>,
    ) -> Result<(), IndexerError> {
        self.flush_threads(wtxn)?;
        self.flush_utxo(utxo_wtxn)
    }

    /// The `threads` half of [`Indexer::flush`].
    ///
    /// The rows go to random places, so the pages they need are first
    /// read on every core, in short read transactions. Nothing has written
    /// to `threads` since the last commit, so those are the pages the
    /// writes then change.
    pub(crate) fn flush_threads(&mut self, wtxn: &mut RwTxn<'env>) -> Result<(), IndexerError> {
        self.pending_threads.sort_unstable_by_key(|(key, _)| *key);

        // A failed read only means the write reads from the disk.
        let (env, threads) = (self.env, self.threads);
        self.pending_threads.par_chunks(READ_KEYS).for_each(|keys| {
            if let Ok(rtxn) = env.read_txn() {
                for (key, _) in keys {
                    let _ = threads.touch(&rtxn, key);
                }
            }
        });

        for (key, value) in self.pending_threads.drain(..) {
            self.threads.put(wtxn, &key, &value)?;
        }
        self.balances.clear();
        self.unsaved_addr_ids = self.interner.next_addr_id().map_or(u32::MAX, |id| id.0);

        Ok(())
    }

    /// The UTXO half of [`Indexer::flush`].
    pub(crate) fn flush_utxo(&mut self, utxo_wtxn: &mut RwTxn<'utxo>) -> Result<(), IndexerError> {
        self.utxo.flush(utxo_wtxn)?;

        Ok(())
    }

    /// Writes the day rollups, miner tags and edges of the days that are
    /// over and out of reach of a rollback, from their `blocks` and `links`
    /// rows, and moves the mark. It stops after the day that reaches
    /// `max_txs` transactions, and returns whether a day may be left.
    ///
    /// A day is over once a block of a later day is indexed. It is out of
    /// reach once its last block is more than [`UNDO_BLOCKS`] below the tip
    /// of the index, since no rollback can go further than that.
    ///
    /// It commits its own transactions, so no other write transaction of
    /// the index may be open. The edges of a day go in slices of input
    /// addresses, one commit each, sized by the memory target. The last
    /// slice commits with the day's rollups, tags and mark. Edge rows of a
    /// day after the mark are what a stopped sweep left, and are deleted
    /// first.
    ///
    /// # Errors
    ///
    /// Returns an error if a database operation fails or a count does not
    /// fit in a u32. Nothing after the last committed slice is written.
    pub fn sweep(&self, max_txs: usize) -> Result<bool, IndexerError> {
        let mut wtxn = self.env.write_txn().map_err(IndexError::Lmdb)?;
        let Some((tip, _)) = self.blocks.last(&wtxn)? else {
            return Ok(false);
        };
        let mark = self.rollups.mark(&wtxn)?;
        self.edges
            .delete_from(&mut wtxn, mark.map_or(Day(0), |mark| Day(mark.day.0 + 1)))?;
        // The block that starts the next day may be up to here.
        let Some(last_start) = tip.height.0.checked_sub(UNDO_BLOCKS) else {
            wtxn.commit().map_err(IndexError::Lmdb)?;
            return Ok(false);
        };
        let (start, mut previous) =
            mark.map_or((0, None), |mark| (mark.height.0 + 1, Some(mark.day)));

        let mut days = Vec::new();
        if start <= last_start {
            for row in self.blocks.from(&wtxn, Height(start))? {
                let (key, value) = row?;
                if key.height.0 > last_start {
                    break;
                }
                let day = Day::of_block(previous, value.header_time);
                previous = Some(day);
                days.push((key.height.0, day));
            }
        }
        wtxn.commit().map_err(IndexError::Lmdb)?;

        let mut txs = 0;
        let mut first = 0;
        for next in 1..days.len() {
            let (height, day) = days[next];
            if day == days[first].1 {
                continue;
            }
            txs += self.write_day(days[first].1, days[first].0..height)?;
            first = next;
            if txs >= max_txs {
                return Ok(true);
            }
        }

        Ok(false)
    }

    /// Writes the edges of `day`, whose blocks are `heights`, a slice per
    /// commit, then with the last one its rollups, its tags and the mark.
    /// Returns the number of transactions.
    fn write_day(&self, day: Day, heights: std::ops::Range<u32>) -> Result<usize, IndexerError> {
        let mut start = AddrId(0);

        loop {
            let mut wtxn = self.env.write_txn().map_err(IndexError::Lmdb)?;
            let mut edges = DayEdges::new(self.edge_bound, start, self.edge_slice_pairs);
            let mut counts: BTreeMap<AddrId, DayRollupValue> = BTreeMap::new();
            let mut miners = BTreeSet::new();
            let mut txs = 0;
            let overflow = |addr_id: AddrId| IndexerError::RollupOverflow {
                day: day.0,
                addr_id: addr_id.0,
            };

            for height in heights.clone() {
                for (key, value) in self.links.block(&wtxn, Height(height))? {
                    txs += 1;
                    edges = edges.add(&key, &value).map_err(|(from, to)| {
                        IndexerError::EdgeOverflow {
                            day: day.0,
                            from: from.0,
                            to: to.0,
                        }
                    })?;
                    // A coinbase has no input of its own. The input of one
                    // that repeats an earlier coinbase is the coin it made
                    // unspendable, not a spend.
                    if key.tx_index.0 != 0 {
                        for entry in &value.inputs {
                            let count = &mut counts.entry(entry.addr_id).or_default().as_input;
                            *count = count.checked_add(1).ok_or(overflow(entry.addr_id))?;
                        }
                    }
                    for entry in &value.outputs {
                        let count = &mut counts.entry(entry.addr_id).or_default().as_output;
                        *count = count.checked_add(1).ok_or(overflow(entry.addr_id))?;
                        // Every address a coinbase pays is a miner.
                        if key.tx_index.0 == 0 {
                            miners.insert(entry.addr_id);
                        }
                    }
                }
            }

            for (&(from, to), &count) in &edges.counts {
                self.edges
                    .append(&mut wtxn, &EdgeKey { day, from, to }, count)?;
            }
            for &tx in &edges.big {
                self.edges
                    .append_big(&mut wtxn, &BigEdgeTxKey { day, tx })?;
            }

            if let Some(end) = edges.end() {
                wtxn.commit().map_err(IndexError::Lmdb)?;
                start = end;
                continue;
            }

            for (addr_id, value) in counts {
                self.rollups
                    .append(&mut wtxn, &DayRollupKey { day, addr_id }, &value)?;
            }
            for addr_id in miners {
                self.flags.put(&mut wtxn, addr_id, AddrFlags::MINER)?;
            }
            self.rollups.set_mark_and_version(
                &mut wtxn,
                &RollupMark {
                    day,
                    height: Height(heights.end - 1),
                },
            )?;
            wtxn.commit().map_err(IndexError::Lmdb)?;

            return Ok(txs);
        }
    }

    /// The UTXO cache, for its hit and miss counts.
    #[must_use]
    pub fn utxo(&self) -> &UtxoCache<'utxo> {
        &self.utxo
    }

    /// The balance of `addr_id` before the transaction being indexed.
    ///
    /// The last balance of each address since the last flush is in memory.
    /// Older ones are the value of its last `threads` row, read in the
    /// writer's own transaction.
    fn balance(&self, txn: &RoTxn<'env>, addr_id: AddrId) -> Result<u64, IndexError> {
        if let Some(&balance) = self.balances.get(&addr_id) {
            return Ok(balance);
        }
        if addr_id.0 >= self.unsaved_addr_ids {
            return Ok(0);
        }

        Ok(self.threads.balance(txn, addr_id)?.unwrap_or(0))
    }

    /// Spends the coins consumed by `tx` and returns their addresses, each
    /// once, in `vin` order, with the sum of their coins.
    fn spend_inputs(
        &mut self,
        tx: &PreparedTx,
        height: Height,
        utxo_txn: &RoTxn<'utxo>,
    ) -> Result<Vec<LinksEntry>, IndexerError> {
        let mut coins = Vec::with_capacity(tx.inputs.len());

        for &outpoint in &tx.inputs {
            let key = UtxoKey {
                txid: outpoint.txid.to_byte_array(),
                vout: outpoint.vout,
            };

            let coin = self
                .utxo
                .take(utxo_txn, &key)?
                .ok_or(IndexerError::MissingCoin {
                    height: height.0,
                    outpoint,
                })?;
            if let Some((undo, _)) = &mut self.undo {
                undo.spent.push((key, coin));
            }
            coins.push(coin);
        }

        summed(coins, height)
    }

    /// Adds the coins created by `tx` and returns their addresses, each
    /// once, in `vout` order, with the sum of their coins. `addr_id_of`
    /// finds the address of a script hash.
    ///
    /// A coinbase can repeat the txid of an earlier coinbase whose coins
    /// are unspent, which happened twice in Bitcoin. Its coins already
    /// exist, with the same address and value, so the UTXO map and the
    /// undo record stay as they are. The earlier coins can never be spent
    /// any more: they are returned second, to count as spent by it.
    fn add_outputs(
        &mut self,
        tx: &PreparedTx,
        height: Height,
        utxo_txn: &RoTxn<'utxo>,
        mut addr_id_of: impl FnMut(&mut Interner<'env>, [u8; 32]) -> Result<AddrId, IndexerError>,
    ) -> Result<(Vec<LinksEntry>, Vec<UtxoValue>), IndexerError> {
        let mut coins = Vec::with_capacity(tx.outputs.len());
        let mut lost = Vec::new();

        for output in &tx.outputs {
            let addr_id = addr_id_of(&mut self.interner, output.script_hash)?;
            let key = UtxoKey {
                txid: tx.txid,
                vout: output.vout,
            };
            let coin = UtxoValue {
                addr_id,
                amount: output.amount,
            };
            coins.push(coin);

            if tx.inputs.is_empty()
                && let Some(earlier) = self.utxo.get(utxo_txn, &key)?
            {
                lost.push(earlier);
                continue;
            }
            self.utxo.insert(key, coin);

            if let Some((undo, first_addr_id)) = &mut self.undo {
                undo.created.push(key);
                // Ids are handed out one after the other, so the next new
                // one is the only one that can be new.
                if u64::from(addr_id.0)
                    == u64::from(*first_addr_id) + undo.new_addresses.len() as u64
                {
                    undo.new_addresses.push(output.script_hash);
                }
            }
        }

        Ok((summed(coins, height)?, lost))
    }
}

/// Lists each address of `coins` once, in order of first appearance, with
/// the sum of its coins.
fn summed(coins: Vec<UtxoValue>, height: Height) -> Result<Vec<LinksEntry>, IndexerError> {
    let mut entries: Vec<LinksEntry> = Vec::with_capacity(coins.len());
    let mut positions = HashMap::new();

    for coin in coins {
        match positions.entry(coin.addr_id) {
            Entry::Occupied(position) => {
                let entry: &mut LinksEntry = &mut entries[*position.get()];
                entry.amount =
                    entry
                        .amount
                        .checked_add(coin.amount)
                        .ok_or(IndexerError::AmountOverflow {
                            height: height.0,
                            addr_id: coin.addr_id.0,
                        })?;
            }
            Entry::Vacant(position) => {
                position.insert(entries.len());
                entries.push(LinksEntry {
                    addr_id: coin.addr_id,
                    amount: coin.amount,
                });
            }
        }
    }

    Ok(entries)
}

/// Keeps the first appearance of each address.
fn unique(addr_ids: impl IntoIterator<Item = AddrId>) -> Vec<AddrId> {
    let mut seen = HashSet::new();

    addr_ids
        .into_iter()
        .filter(|&addr_id| seen.insert(addr_id))
        .collect()
}
