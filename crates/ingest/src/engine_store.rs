//! The engine as the index the follower writes to.
//!
//! **One split of the RAM limit leads: [`engine::ram::split`]**, of the
//! limit entered. The queues between the stages, the download and the
//! address cache take their sizes from [`Engine::shares`], and follow it as
//! it changes. Nothing of [`crate::memory::Memory`] but the limit is used.
//!
//! The engine stays open for the whole run, since opening it replays
//! blocks. Blocks go through stages joined by queues: one
//! thread reads them, one hashes them, one reads ahead what the writer will
//! need, and the writer, on the caller's thread, turns each into one
//! [`Engine::append`]. What the reading ahead finds is thrown away: it only
//! brings files into memory, and the writer asks the engine.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin::BlockHash;
use bitcoin::hashes::Hash;
use bitcoin::pow::Work;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksKey, LinksValue};
use codec::records::sources::Source;
use codec::records::undo::UNDO_BLOCKS;
use codec::records::utxo::{UtxoKey, UtxoValue};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use engine::{Block, Engine, Lookahead, Preparation};
use rayon::prelude::*;

use crate::block_source::BlockSource;
use crate::budget::{self, BudgetReceiver, BudgetSender};
use crate::follow::{FollowError, Grouped};
use crate::indexer::{IndexerError, summed};
use crate::prepare::{PreparedBlock, PreparedTx};
use crate::rollback::{Fork, RollbackError, work_of};
use crate::script_cache::ScriptCache;
use crate::store::{Saved, Store, Writer};
use crate::sync::{
    LOOKUP_BATCH, LOOKUP_KEYS, LOOKUP_LEAD, QUEUE_BLOCKS, ResumeError, SaveTimes, SyncError,
    Writing, prepare_blocks, read_blocks,
};

/// Blocks after which the reading ahead is given the tables anew, if no
/// save gave them: a file that was replaced is held until then.
const LOOKAHEAD_BLOCKS: usize = 64;

/// How long the writer waits for a block before it asks about the saves: one
/// that was asked for while another ran begins only when it is asked about.
const IDLE: Duration = Duration::from_millis(200);

/// The engine's folder, open for a whole run.
pub(crate) struct EngineStore {
    engine: Engine,
    /// Scripts seen lately and their ids.
    cache: ScriptCache,
    /// Scripts in each of the cache's two generations.
    generation: usize,
    /// Whether blocks were appended since the last save that was waited
    /// for.
    unsaved: bool,
    /// Spent coins that the same block had made.
    made_hits: u64,
    /// The `CoinJoin` limit asked for, if one is.
    coinjoin_min: Option<u32>,
    /// For tests, whose blocks are too small to fill the queues of any
    /// limit: what each queue may hold beyond one block.
    #[cfg(test)]
    queue_bytes: Option<u64>,
}

impl EngineStore {
    /// The budgets of the queues between the stages.
    fn queues(&self) -> engine::ram::Queues {
        let queues = self.engine.shares().queues;
        #[cfg(test)]
        if let Some(bytes) = self.queue_bytes {
            return engine::ram::Queues {
                downloaded: bytes,
                prepared: bytes,
                looked_up: bytes,
                ..queues
            };
        }
        queues
    }

    /// Opens the folder, or makes it, to work in `ram_bytes` of memory.
    pub(crate) fn open(
        dir: &Path,
        ram_bytes: u64,
        coinjoin_min: Option<u32>,
    ) -> Result<Self, FollowError> {
        let engine = Engine::open(dir, ram_bytes)?;
        let generation = ScriptCache::generation_for(engine.shares().address_cache);

        Ok(Self {
            engine,
            cache: ScriptCache::new(generation),
            #[cfg(test)]
            queue_bytes: None,
            generation,
            unsaved: false,
            made_hits: 0,
            coinjoin_min,
        })
    }

    /// How the engine shares the limit now.
    pub(crate) fn shares(&self) -> engine::ram::Shares {
        *self.engine.shares()
    }

    /// Ends a run: what was appended is saved. A run that reached its last
    /// block also gets the days that have closed written, and its addresses
    /// grouped, both saved. It says what the grouping did.
    pub(crate) fn end(mut self, reached: bool) -> Result<Option<Grouped>, FollowError> {
        if reached {
            self.engine.finish_days()?;
        }
        self.engine.save()?;
        if !reached {
            return Ok(None);
        }
        // A grouping stops where no reorg can reach.
        let tip = self.engine.tip()?;
        let Some(through) = tip.and_then(|tip| tip.0.checked_sub(UNDO_BLOCKS + 1)) else {
            return Ok(Some(Grouped::TooShort));
        };
        // With the CoinJoin limit last chosen: that of a regroup still to be
        // saved, else that of the groups, else the one asked for. A run never
        // makes the groups again because another one is asked for.
        let coinjoin_min = self
            .engine
            .pending_coinjoin_min()
            .or_else(|| self.engine.grouped_coinjoin_min())
            .or(self.coinjoin_min)
            .unwrap_or_else(|| self.engine.coinjoin_min());
        self.group(through, coinjoin_min).map(Some)
    }

    /// The `CoinJoin` limit of the groups, when another one is asked for.
    pub(crate) fn kept_coinjoin_min(&self) -> Option<u32> {
        let stored = self.engine.grouped_coinjoin_min()?;
        self.coinjoin_min
            .is_some_and(|asked| asked != stored)
            .then_some(stored)
    }

    /// Makes the groups of what is saved again, with the limit asked for,
    /// else the one they have. Nothing is indexed.
    pub(crate) fn regroup(mut self) -> Result<Grouped, FollowError> {
        let tip = self.engine.tip()?;
        let Some(through) = tip.and_then(|tip| tip.0.checked_sub(UNDO_BLOCKS + 1)) else {
            return Ok(Grouped::TooShort);
        };
        let coinjoin_min = self
            .coinjoin_min
            .unwrap_or_else(|| self.engine.coinjoin_min());
        self.group(through, coinjoin_min)
    }

    /// Groups what is saved through `through`, and saves the groups.
    fn group(&mut self, through: u32, coinjoin_min: u32) -> Result<Grouped, FollowError> {
        // The grouping borrows from the address cache, which is done with.
        self.cache = ScriptCache::new(0);
        let mut left_out = None;
        loop {
            match self.engine.prepare_grouping(coinjoin_min)? {
                Preparation::Prepared(_) => {
                    self.engine.start_grouping(0)?;
                }
                // Ask again once the one under way is saved.
                Preparation::Busy => {}
                Preparation::UpToDate => {
                    return Ok(match left_out {
                        None => Grouped::Unchanged(through),
                        Some(coinjoins) => Grouped::New {
                            through,
                            coinjoins,
                            coinjoin_min,
                        },
                    });
                }
            }
            if let Some(built) = self.engine.finish_grouping()? {
                left_out = Some(built.coinjoins);
            }
            self.engine.save()?;
        }
    }

    /// The spent coins found so far in memory, and read from the files.
    fn coin_reads(&self) -> (u64, u64) {
        let (memory, files) = self.engine.coin_reads();

        (memory + self.made_hits, files)
    }

    /// Makes the address cache fit its share, which changes with each save.
    fn fit_cache(&mut self) {
        let share = self.engine.shares().address_cache;
        let fits = ScriptCache::generation_for(share);
        // It grows only with room to spare, so that a share that wavers
        // does not empty it each time.
        if fits < self.generation
            || ScriptCache::generation_for(share - share / 10) > self.generation
        {
            self.generation = fits;
            self.cache = ScriptCache::new(fits);
        }
    }

    /// The hash of the indexed block at `height`.
    fn hash(&self, height: u32) -> Result<BlockHash, FollowError> {
        let record = self.engine.block(Height(height))?;
        let record = record.ok_or(engine::Error::Missing(height))?;

        Ok(BlockHash::from_byte_array(record.hash))
    }
}

impl Store for EngineStore {
    type Writer<'a> = EngineWriter<'a>;

    fn indexed_chain(&mut self, genesis: BlockHash) -> Result<Vec<BlockHash>, FollowError> {
        let Some(tip) = self.engine.tip()? else {
            return Ok(vec![genesis]);
        };

        (0..=tip.0).map(|height| self.hash(height)).collect()
    }

    fn fork(&mut self, chain: &[BlockHash]) -> Result<Option<Fork>, FollowError> {
        let Some(tip) = self.engine.tip()? else {
            return Ok(None);
        };
        let mut work = Work::from_be_bytes([0; 32]);
        let mut too_deep = None;
        for height in (0..=tip.0).rev() {
            let record = self.engine.block(Height(height))?;
            let record = record.ok_or(engine::Error::Missing(height))?;
            let on_chain = chain
                .get(usize::try_from(height).unwrap_or(usize::MAX))
                .is_some_and(|hash| hash.to_byte_array() == record.hash);
            if on_chain {
                return Ok((height != tip.0).then_some(Fork {
                    height,
                    blocks: tip.0 - height,
                    work,
                    too_deep,
                }));
            }
            // As far as the undo records reach, and no further.
            if tip.0 - height < UNDO_BLOCKS {
                work = work + work_of(record.bits);
            } else if too_deep.is_none() {
                too_deep = Some(height);
            }
        }

        // Not even the genesis block is shared.
        Err(RollbackError::TooDeep { height: 0 }.into())
    }

    fn roll_back(&mut self, to: Height) -> Result<(), FollowError> {
        self.engine.cut_to(to)?;
        // The ids of the addresses that went are handed out again.
        self.cache = ScriptCache::new(self.generation);

        Ok(())
    }

    fn writer(&mut self, headers: usize) -> Result<Self::Writer<'_>, FollowError> {
        self.engine.set_chain_headers(headers as u64)?;
        self.fit_cache();

        let writing = Writing::pausing(self.engine.pause());

        Ok(EngineWriter {
            store: self,
            writing: Arc::new(writing),
        })
    }
}

/// Appends the blocks of one catch-up to the engine.
pub(crate) struct EngineWriter<'a> {
    store: &'a mut EngineStore,
    writing: Arc<Writing>,
}

impl Writer for EngineWriter<'_> {
    fn missing<'c>(&self, chain: &'c [BlockHash]) -> Result<&'c [BlockHash], ResumeError> {
        // The follower has seen to it that the last block is on the chain.
        let next = match self.store.engine.tip() {
            Ok(tip) => tip.map_or(0, |tip| tip.0 + 1),
            Err(_) => 0,
        };
        let next = usize::try_from(next).expect("a height fits in usize");
        if let Some(height) = next.checked_sub(1) {
            let height = u32::try_from(height).expect("it was a u32");
            let on_chain = chain
                .get(next - 1)
                .is_some_and(|hash| self.store.hash(height).is_ok_and(|held| held == *hash));
            if !on_chain {
                return Err(ResumeError::TipNotOnChain { height });
            }
        }

        Ok(chain.get(next..).unwrap_or_default())
    }

    fn ahead_bytes(&self) -> u64 {
        self.store.engine.shares().queues.ahead
    }

    fn writing(&self) -> Arc<Writing> {
        Arc::clone(&self.writing)
    }

    fn run<S>(
        self,
        source: &mut S,
        batch_txs: usize,
        save_every: Option<Duration>,
        stop: &AtomicBool,
        on_ahead: impl FnMut(u64),
        on_save: impl FnMut(Saved),
    ) -> Result<(), SyncError<S::Error>>
    where
        S: BlockSource + Send,
        S::Error: Send,
    {
        let queues = self.store.queues();
        let first = self.store.engine.lookahead();
        // The counts of this catch-up start here.
        let reads_before = self.store.coin_reads();

        thread::scope(|scope| {
            let (block_tx, block_rx) = budget::channel(QUEUE_BLOCKS, queues.downloaded);
            let (prepared_tx, prepared_rx) = budget::channel(QUEUE_BLOCKS, queues.prepared);
            let (looked_up_tx, looked_up_rx) = budget::channel(LOOKUP_LEAD, queues.looked_up);
            let (tables_tx, tables_rx) = bounded(1);
            let limits = [block_tx.limit(), prepared_tx.limit(), looked_up_tx.limit()];

            scope.spawn(move || read_blocks(source, &block_tx));
            scope.spawn(move || prepare_blocks(&block_rx, &prepared_tx));
            scope.spawn(move || look_ahead(first, &tables_rx, &prepared_rx, &looked_up_tx));

            let mut appending = Appending {
                writing: &self.writing,
                store: self.store,
                tables: tables_tx,
                limits,
                queues,
                on_ahead,
                on_save,
                reads_before,
            };
            // Returning drops the receiver, which ends the other stages.
            appending.write(&looked_up_rx, batch_txs, save_every, stop)
        })
    }
}

/// The writing stage.
struct Appending<'a, A, F> {
    store: &'a mut EngineStore,
    writing: &'a Writing,
    /// The tables, anew, for the reading ahead.
    tables: Sender<Lookahead>,
    /// The budgets of the three queues, and what they were made of.
    limits: [budget::Limit; 3],
    queues: engine::ram::Queues,
    on_ahead: A,
    on_save: F,
    /// [`EngineStore::coin_reads`] when the catch-up began.
    reads_before: (u64, u64),
}

impl<A: FnMut(u64), F: FnMut(Saved)> Appending<'_, A, F> {
    fn write<E: std::error::Error>(
        &mut self,
        blocks: &BudgetReceiver<Result<PreparedBlock, E>>,
        batch_txs: usize,
        save_every: Option<Duration>,
        stop: &AtomicBool,
    ) -> Result<(), SyncError<E>> {
        let (mut txs, mut since_tables) = (0, 0);
        // When the last save was asked for.
        let mut asked = Instant::now();
        let due = |asked: Instant| save_every.is_some_and(|every| asked.elapsed() >= every);

        while !stop.load(Ordering::Relaxed) {
            // Its bytes are given back once it is appended.
            let (block, ticket) = match blocks.recv_timeout(IDLE) {
                Ok(received) => received,
                Err(RecvTimeoutError::Timeout) => {
                    if txs > 0 && due(asked) {
                        self.store.engine.start_save()?;
                        (txs, asked) = (0, Instant::now());
                    }
                    if self.tell_saved()? {
                        self.resize();
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            };
            let block = match block {
                Ok(block) => block,
                // The caller may cut the connection to stop at once.
                Err(_) if stop.load(Ordering::Relaxed) => break,
                Err(error) => return Err(SyncError::Source(error)),
            };
            self.append(&block)?;
            drop(ticket);

            txs += block.txs.len();
            if txs >= batch_txs || due(asked) {
                // It does not wait for a save that runs.
                self.store.engine.start_save()?;
                (txs, asked) = (0, Instant::now());
            }
            since_tables += 1;
            if self.tell_saved()? || since_tables >= LOOKAHEAD_BLOCKS {
                // Not waited for either: with one still unread, the next
                // one will do.
                let _ = self.tables.try_send(self.store.engine.lookahead());
                since_tables = 0;
            }
            self.resize();
        }

        // The end of a catch-up or of the run: what was appended is durable
        // before this returns, and nothing waits for a block to be saved.
        if self.store.unsaved {
            self.writing.set_saving(true);
            self.store.engine.save()?;
            self.store.unsaved = false;
            if !self.tell_saved()? {
                self.writing.set_saving(false);
            }
        }

        Ok(())
    }

    /// Appends the next block.
    fn append<E: std::error::Error>(&mut self, block: &PreparedBlock) -> Result<(), SyncError<E>> {
        let engine = &self.store.engine;
        let height = engine.tip()?.map_or(0, |tip| tip.0 + 1);
        self.writing.start_block(height, block.txs.len());

        let mut rows = Rows::new(engine.next_addr_id()?);
        for (number, tx) in block.txs.iter().enumerate() {
            rows.add(tx, Height(height), self.store)?;
            self.writing.tx_done(number + 1);
        }
        self.store.engine.append(Block {
            hash: block.hash.to_byte_array(),
            header_time: block.header_time,
            bits: block.bits,
            links: &rows.links,
            sources: &rows.sources,
            new_addresses: &rows.new_addresses,
            created: &rows.created,
            spent: &rows.spent,
        })?;
        self.store.unsaved = true;

        Ok(())
    }

    /// Tells of a save that is done, and says whether one was.
    fn tell_saved<E: std::error::Error>(&mut self) -> Result<bool, SyncError<E>> {
        let Some(saved) = self.store.engine.take_saved()? else {
            return Ok(false);
        };
        // The engine saves the rows and the coins, and then commits.
        self.writing.saved(&SaveTimes {
            threads: saved.tables,
            coins: saved.coins,
            index_commit: saved.commit,
            ..SaveTimes::default()
        });
        let (memory, files) = self.store.coin_reads();
        if let Some(height) = saved.tip {
            (self.on_save)(Saved {
                height,
                hits: memory - self.reads_before.0,
                misses: files - self.reads_before.1,
            });
        }

        Ok(true)
    }

    /// Makes the queues, the download and the address cache what the engine
    /// now shares to them.
    fn resize(&mut self) {
        let queues = self.store.queues();
        if queues != self.queues {
            self.queues = queues;
            let budgets = [queues.downloaded, queues.prepared, queues.looked_up];
            for (limit, budget) in self.limits.iter().zip(budgets) {
                limit.set(budget);
            }
            (self.on_ahead)(queues.ahead);
        }
        self.store.fit_cache();
    }
}

/// What one block adds to the engine, built a transaction at a time.
struct Rows {
    links: Vec<LinksValue>,
    /// The coins each transaction spends, in block order.
    sources: Vec<Vec<Source>>,
    new_addresses: Vec<[u8; 32]>,
    created: Vec<(UtxoKey, UtxoValue)>,
    spent: Vec<(UtxoKey, UtxoValue)>,
    /// The id the next new address gets.
    next_id: AddrId,
    /// The new addresses of this block.
    new_ids: HashMap<[u8; 32], AddrId>,
    /// The coins this block made and has not spent.
    made: HashMap<UtxoKey, UtxoValue>,
    /// The coins this block spent.
    gone: HashSet<UtxoKey>,
}

impl Rows {
    fn new(next_id: AddrId) -> Self {
        Self {
            links: Vec::new(),
            sources: Vec::new(),
            new_addresses: Vec::new(),
            created: Vec::new(),
            spent: Vec::new(),
            next_id,
            new_ids: HashMap::new(),
            made: HashMap::new(),
            gone: HashSet::new(),
        }
    }

    /// The unspent coin of this name, made before or in this block.
    fn coin(&self, key: &UtxoKey, engine: &Engine) -> Result<Option<UtxoValue>, engine::Error> {
        if let Some(&coin) = self.made.get(key) {
            return Ok(Some(coin));
        }
        if self.gone.contains(key) {
            return Ok(None);
        }

        engine.coin(key)
    }

    /// The id of a script's address, a new one if it has none.
    fn addr_id(
        &mut self,
        script_hash: [u8; 32],
        store: &mut EngineStore,
    ) -> Result<AddrId, engine::Error> {
        if let Some(addr_id) = store.cache.get(&script_hash) {
            return Ok(addr_id);
        }
        let known = match self.new_ids.get(&script_hash) {
            Some(&addr_id) => Some(addr_id),
            None => store.engine.addr_id(&script_hash)?,
        };
        let addr_id = if let Some(addr_id) = known {
            addr_id
        } else {
            let addr_id = self.next_id;
            // `u32::MAX` is never an id.
            let next = addr_id.0.checked_add(1);
            self.next_id = AddrId(next.ok_or(engine::Error::AddrIdsFull)?);
            self.new_addresses.push(script_hash);
            self.new_ids.insert(script_hash, addr_id);
            addr_id
        };
        store.cache.insert(script_hash, addr_id);

        Ok(addr_id)
    }

    /// Adds a transaction of the block at `height`: what it spends and
    /// makes, as [`crate::indexer::Indexer`] works it out.
    fn add<E: std::error::Error>(
        &mut self,
        tx: &PreparedTx,
        height: Height,
        store: &mut EngineStore,
    ) -> Result<(), SyncError<E>> {
        let mut coins = Vec::with_capacity(tx.inputs.len());
        for &outpoint in &tx.inputs {
            let key = UtxoKey {
                txid: outpoint.txid.to_byte_array(),
                vout: outpoint.vout,
            };
            let coin = self.coin(&key, &store.engine)?;
            let coin = coin.ok_or(IndexerError::MissingCoin {
                height: height.0,
                outpoint,
            })?;
            if self.made.remove(&key).is_some() {
                store.made_hits += 1;
            }
            self.gone.insert(key);
            self.spent.push((key, coin));
            coins.push(coin);
        }
        self.sources
            .push(coins.iter().copied().map(Source::from).collect());
        let mut inputs = summed(coins, height)?;
        // The transaction whose coins are made here.
        let made = LinksKey {
            height,
            tx_index: TxIndex(u32::try_from(self.links.len()).expect("a block's txs fit in u32")),
        };

        let mut coins = Vec::with_capacity(tx.outputs.len());
        // A coinbase can repeat the txid of an earlier one whose coins are
        // unspent. As in Bitcoin Core, its coins take their place: they are
        // its own from then on, and the earlier ones, which can never be
        // spent, count as spent by it.
        let mut lost = Vec::new();
        for output in &tx.outputs {
            let addr_id = self.addr_id(output.script_hash, store)?;
            let key = UtxoKey {
                txid: tx.txid,
                vout: output.vout,
            };
            let coin = UtxoValue {
                addr_id,
                amount: output.amount,
                made,
            };
            coins.push(coin);
            if tx.inputs.is_empty()
                && let Some(earlier) = self.coin(&key, &store.engine)?
            {
                lost.push(earlier);
            }
            self.made.insert(key, coin);
            self.created.push((key, coin));
        }
        if !lost.is_empty() {
            inputs = summed(lost, height)?;
        }

        self.links.push(LinksValue {
            inputs,
            outputs: summed(coins, height)?,
        });

        Ok(())
    }
}

/// Reads what the writer will read of each block, on every core, then
/// passes the blocks on in the same order.
fn look_ahead<E: Send>(
    mut tables: Lookahead,
    newer: &Receiver<Lookahead>,
    blocks: &BudgetReceiver<Result<PreparedBlock, E>>,
    looked_up: &BudgetSender<Result<PreparedBlock, E>>,
) {
    while let Ok(first) = blocks.recv() {
        if let Some(newer) = newer.try_iter().last() {
            tables = newer;
        }
        // The batch keeps its bytes counted until it is passed on.
        let (batch, tickets): (Vec<_>, Vec<_>) = std::iter::once(first)
            .chain(blocks.try_iter().take(LOOKUP_BATCH - 1))
            .unzip();

        let txs = batch.iter().flatten().flat_map(|block| &block.txs);
        let scripts: Vec<[u8; 32]> = txs
            .clone()
            .flat_map(|tx| &tx.outputs)
            .map(|output| output.script_hash)
            .collect();
        let coins: Vec<UtxoKey> = txs
            .flat_map(|tx| &tx.inputs)
            .map(|outpoint| UtxoKey {
                txid: outpoint.txid.to_byte_array(),
                vout: outpoint.vout,
            })
            .collect();

        let mut ids: Vec<AddrId> = scripts
            .par_iter()
            .with_min_len(LOOKUP_KEYS)
            .filter_map(|script_hash| tables.addr_id(script_hash))
            .collect();
        ids.par_extend(
            coins
                .par_iter()
                .with_min_len(LOOKUP_KEYS)
                .filter_map(|key| Some(tables.coin(key)?.addr_id)),
        );
        ids.par_sort_unstable();
        ids.dedup();
        ids.par_iter()
            .with_min_len(LOOKUP_KEYS)
            .for_each(|&addr_id| tables.touch(addr_id));

        for (block, ticket) in batch.into_iter().zip(&tickets) {
            if looked_up.send(block, ticket.bytes()).is_err() {
                return;
            }
        }
        drop(tickets);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::sync::mpsc;

    use bitcoin::block::{Header, Version};
    use bitcoin::transaction::Version as TxVersion;
    use bitcoin::{
        Amount, CompactTarget, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxMerkleNode,
        TxOut, Witness, absolute::LockTime,
    };

    use super::*;
    use crate::memory::SYNC_FLOOR;
    use crate::store_digest::{Cut, TableDigest, engine_state, hash_engine};

    /// Blocks that each pay a new address, the first block first.
    fn chain(len: u32) -> Vec<bitcoin::Block> {
        let mut blocks: Vec<bitcoin::Block> = Vec::new();
        for height in 0..len {
            let number = height.to_be_bytes();
            let coinbase = Transaction {
                version: TxVersion::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: OutPoint::null(),
                    script_sig: ScriptBuf::from_bytes(number.to_vec()),
                    sequence: Sequence::MAX,
                    witness: Witness::default(),
                }],
                output: vec![TxOut {
                    value: Amount::from_sat(1),
                    script_pubkey: ScriptBuf::from_bytes(number.to_vec()),
                }],
            };
            blocks.push(bitcoin::Block {
                header: Header {
                    version: Version::TWO,
                    prev_blockhash: blocks
                        .last()
                        .map_or_else(BlockHash::all_zeros, bitcoin::Block::block_hash),
                    merkle_root: TxMerkleNode::all_zeros(),
                    time: 1_231_006_505 + height,
                    bits: CompactTarget::from_consensus(0x207f_ffff),
                    nonce: 0,
                },
                txdata: vec![coinbase],
            });
        }
        blocks
    }

    /// Gives its blocks, then does what `then` says.
    struct Source<F> {
        blocks: VecDeque<bitcoin::Block>,
        then: F,
    }

    impl<F: FnMut() -> io::Result<()>> BlockSource for Source<F> {
        type Error = io::Error;

        fn next_block(&mut self) -> io::Result<Option<bitcoin::Block>> {
            match self.blocks.pop_front() {
                Some(block) => Ok(Some(block)),
                None => (self.then)().map(|()| None),
            }
        }
    }

    /// Indexes the blocks of `chain` below `end` that the store lacks, and
    /// gives the heights told as saved to `on_save`.
    fn run(
        store: &mut EngineStore,
        chain: &[bitcoin::Block],
        end: usize,
        batch_txs: usize,
        then: impl FnMut() -> io::Result<()> + Send,
        on_save: impl FnMut(Saved),
    ) -> Result<(), SyncError<io::Error>> {
        let stop = AtomicBool::new(false);
        run_until(store, chain, end, batch_txs, &stop, then, on_save)
    }

    /// As [`run`], until `stop` is set.
    fn run_until(
        store: &mut EngineStore,
        chain: &[bitcoin::Block],
        end: usize,
        batch_txs: usize,
        stop: &AtomicBool,
        then: impl FnMut() -> io::Result<()> + Send,
        on_save: impl FnMut(Saved),
    ) -> Result<(), SyncError<io::Error>> {
        let hashes: Vec<BlockHash> = chain.iter().map(bitcoin::Block::block_hash).collect();
        let writer = store.writer(hashes.len()).unwrap();
        let next = hashes.len() - writer.missing(&hashes).unwrap().len();
        let mut source = Source {
            blocks: chain[next..end].to_vec().into(),
            then,
        };

        writer.run(&mut source, batch_txs, None, stop, |_| {}, on_save)
    }

    #[test]
    fn the_writer_tells_which_block_it_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(dir.path(), 1_000_000_000, None).unwrap();
        let chain = chain(10);
        let writer = store.writer(chain.len()).unwrap();
        let writing = writer.writing();
        let mut source = Source {
            blocks: chain.into(),
            then: || Ok(()),
        };
        let stop = AtomicBool::new(false);
        writer
            .run(&mut source, 1_000, None, &stop, |_| {}, |_| {})
            .unwrap();

        let now = writing.now();
        assert_eq!((now.height, now.txs, now.done), (9, 1, 1));
        assert!(!now.saving, "the save is over");
    }

    #[test]
    fn a_stop_is_no_error_and_keeps_what_was_appended() {
        let dir = tempfile::tempdir().unwrap();
        let chain = chain(40);
        let ram = 1_000_000_000;
        let mut store = EngineStore::open(dir.path(), ram, None).unwrap();
        let stop = AtomicBool::new(false);

        // A connection cut by Ctrl+C: the source fails after the stop.
        let cut = || {
            stop.store(true, Ordering::Relaxed);
            Err(io::ErrorKind::ConnectionReset.into())
        };
        run_until(&mut store, &chain, 25, 10, &stop, cut, |_| {}).unwrap();

        let appended = store.engine.tip().unwrap();
        drop(store);
        let mut store = EngineStore::open(dir.path(), ram, None).unwrap();
        assert_eq!(store.engine.tip().unwrap(), appended, "it was saved");
        run(&mut store, &chain, chain.len(), 10, || Ok(()), |_| {}).unwrap();
        assert_eq!(store.engine.next_addr_id().unwrap(), AddrId(40));
    }

    #[test]
    fn a_block_that_spends_an_unknown_coin_stops_every_stage() {
        let dir = tempfile::tempdir().unwrap();
        let good = chain(200);
        let mut bad = good.clone();
        let mut spend = bad[150].txdata[0].clone();
        spend.input[0].previous_output = OutPoint::new(spend.compute_txid(), 7);
        bad[150].txdata.push(spend);
        let ram = 1_000_000_000;
        let mut store = EngineStore::open(dir.path(), ram, None).unwrap();

        let result = run(&mut store, &bad, bad.len(), 10, || Ok(()), |_| {});
        assert!(
            matches!(
                result,
                Err(SyncError::Indexer(IndexerError::MissingCoin { .. }))
            ),
            "{result:?}"
        );
        drop(store);

        // What was saved before it is a part of the chain, and it goes on.
        let mut store = EngineStore::open(dir.path(), ram, None).unwrap();
        assert!(store.engine.tip().unwrap() < Some(Height(150)));
        run(&mut store, &good, good.len(), 10, || Ok(()), |_| {}).unwrap();
        assert_eq!(store.engine.next_addr_id().unwrap(), AddrId(200));
    }

    #[test]
    fn a_save_asked_for_is_made_while_no_block_comes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(dir.path(), 1_000_000_000, None).unwrap();
        let chain = chain(50);
        let (saved, last_saved) = mpsc::channel();
        let told = AtomicBool::new(false);
        let flag = &told;

        run(
            &mut store,
            &chain,
            chain.len(),
            1,
            // The source ends only once the last block is told as saved.
            move || {
                let save = last_saved.recv_timeout(Duration::from_secs(20));
                flag.store(save.is_ok(), Ordering::Relaxed);
                Ok(())
            },
            |save| {
                if save.height == Height(49) {
                    let _ = saved.send(());
                }
            },
        )
        .unwrap();

        assert!(
            told.load(Ordering::Relaxed),
            "the last save waited for another block"
        );
    }

    #[test]
    fn a_save_is_made_by_time_while_no_block_comes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(dir.path(), 1_000_000_000, None).unwrap();
        let chain = chain(50);
        let writer = store.writer(chain.len()).unwrap();
        let (saved, last_saved) = mpsc::channel();
        let told = AtomicBool::new(false);
        let flag = &told;
        let mut source = Source {
            blocks: chain.into(),
            // The source ends only once the last block is told as saved.
            then: move || {
                let save = last_saved.recv_timeout(Duration::from_secs(20));
                flag.store(save.is_ok(), Ordering::Relaxed);
                Ok(())
            },
        };

        // Long enough that the blocks are all appended before it is due.
        let every = Some(Duration::from_secs(1));
        let on_save = |save: Saved| {
            if save.height == Height(49) {
                let _ = saved.send(());
            }
        };
        let stop = AtomicBool::new(false);
        writer
            .run(&mut source, usize::MAX, every, &stop, |_| {}, on_save)
            .unwrap();

        assert!(
            told.load(Ordering::Relaxed),
            "the save waited for another block"
        );
    }

    /// Gives a block every 20 ms, and notes at the end whether a save was
    /// told by then.
    struct Steady {
        blocks: VecDeque<bitcoin::Block>,
        saved: mpsc::Receiver<()>,
        saved_on_the_way: bool,
    }

    impl BlockSource for Steady {
        type Error = io::Error;

        fn next_block(&mut self) -> io::Result<Option<bitcoin::Block>> {
            thread::sleep(Duration::from_millis(20));
            // The source ends once a save is seen. A slow disk only makes
            // that take more blocks.
            self.saved_on_the_way = self.saved_on_the_way || self.saved.try_recv().is_ok();
            Ok(if self.saved_on_the_way {
                None
            } else {
                self.blocks.pop_front()
            })
        }
    }

    #[test]
    fn a_save_is_made_by_time_while_blocks_keep_coming() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(dir.path(), 1_000_000_000, None).unwrap();
        // Far more blocks than any save takes: only a save that waits for
        // the end runs through them all.
        let chain = chain(3_000);
        let writer = store.writer(chain.len()).unwrap();
        let (saved, last_saved) = mpsc::channel();
        let mut source = Steady {
            blocks: chain.into(),
            saved: last_saved,
            saved_on_the_way: false,
        };

        // The writer never waits long enough for a block to look at the time
        // otherwise.
        let every = Some(Duration::from_millis(100));
        let on_save = |_: Saved| {
            let _ = saved.send(());
        };
        let stop = AtomicBool::new(false);
        writer
            .run(&mut source, usize::MAX, every, &stop, |_| {}, on_save)
            .unwrap();

        assert!(source.saved_on_the_way, "the save waited for a full batch");
    }

    #[test]
    fn what_was_not_saved_is_indexed_again() {
        let dir = tempfile::tempdir().unwrap();
        let chain = chain(10);
        let ram = 1_000_000_000;
        let mut store = EngineStore::open(dir.path(), ram, None).unwrap();
        run(&mut store, &chain, 4, 1_000, || Ok(()), |_| {}).unwrap();

        // The connection is lost, so this run saves nothing, and the engine
        // is dropped like that.
        let lost = || Err(io::ErrorKind::ConnectionReset.into());
        let result = run(&mut store, &chain, 8, 1_000, lost, |_| {});
        assert!(matches!(result, Err(SyncError::Source(_))), "{result:?}");
        assert_eq!(store.engine.tip().unwrap(), Some(Height(7)));
        drop(store);

        let mut store = EngineStore::open(dir.path(), ram, None).unwrap();
        assert_eq!(store.engine.tip().unwrap(), Some(Height(3)));
        run(&mut store, &chain, chain.len(), 1_000, || Ok(()), |_| {}).unwrap();
        assert_eq!(store.engine.tip().unwrap(), Some(Height(9)));
        // Each block's address has one id, in chain order.
        assert_eq!(store.engine.next_addr_id().unwrap(), AddrId(10));
        for id in 0..10 {
            assert_eq!(store.engine.balance(AddrId(id)).unwrap(), 1);
        }
    }

    #[test]
    fn what_the_sync_holds_and_the_engines_parts_stay_within_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        for gb in [1, 2, 8, 64] {
            let limit = gb * 1_000_000_000;
            let mut store = EngineStore::open(dir.path(), limit, None).unwrap();
            // As many headers as mainnet has.
            drop(store.writer(1_000_000).unwrap());

            let shares = *store.engine.shares();
            // The queues are inside the sync's part, the address cache is
            // its own, and no other split of the limit is made.
            let parts = [
                shares.sync,
                shares.layers,
                shares.logs,
                shares.day_slice,
                shares.readers,
                shares.coins,
                shares.history,
                shares.addresses,
                shares.buffers,
                shares.address_cache,
                shares.system,
            ];
            assert!(parts.iter().sum::<u64>() <= limit, "{gb} GB: {shares:?}");
            assert!(SYNC_FLOOR + shares.queues.total() <= shares.sync, "{gb} GB");
            let cache = ScriptCache::bytes(store.generation);
            assert!(cache <= shares.address_cache, "{gb} GB: {cache}");
        }
    }

    /// The hash of every table of the folder at `dir`.
    fn hashes(dir: &Path) -> Vec<TableDigest> {
        let mut reader = engine::Reader::open(dir, 1 << 30).unwrap();
        let cut = Cut::of(&engine_state(&reader).unwrap());
        hash_engine(&mut reader, &cut).unwrap()
    }

    #[test]
    fn queues_of_one_block_give_the_same_tables() {
        let chain = chain(300);
        let index = |queue_bytes, batch_txs| {
            let dir = tempfile::tempdir().unwrap();
            let mut store = EngineStore::open(dir.path(), 1_000_000_000, None).unwrap();
            store.queue_bytes = queue_bytes;
            run(
                &mut store,
                &chain,
                chain.len(),
                batch_txs,
                || Ok(()),
                |_| {},
            )
            .unwrap();
            store.end(false).unwrap();
            hashes(dir.path())
        };

        let plain = index(None, 50);
        // Every queue lets in one block at a time, and saves are small.
        assert_eq!(index(Some(1), 3), plain);
        assert_eq!(index(Some(0), 50), plain);
    }

    /// How a run is made to end.
    #[derive(Debug, Clone, Copy)]
    enum Ending {
        SourceFails,
        WriterFails,
        StopAfterFirstSave,
    }

    /// One run into a new folder, ended as `ending` says.
    fn end_run(ending: Ending, queue_bytes: u64, batch_txs: usize) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = EngineStore::open(dir.path(), 1_000_000_000, None).unwrap();
        store.queue_bytes = Some(queue_bytes);
        let mut blocks = chain(300);
        let stop = AtomicBool::new(false);
        match ending {
            Ending::SourceFails => {
                let lost = || Err(io::ErrorKind::ConnectionReset.into());
                let result = run(&mut store, &blocks, 200, batch_txs, lost, |_| {});
                assert!(matches!(result, Err(SyncError::Source(_))), "{result:?}");
            }
            Ending::WriterFails => {
                let mut spend = blocks[150].txdata[0].clone();
                spend.input[0].previous_output = OutPoint::new(spend.compute_txid(), 7);
                blocks[150].txdata.push(spend);
                let result = run(&mut store, &blocks, 300, batch_txs, || Ok(()), |_| {});
                assert!(matches!(result, Err(SyncError::Indexer(_))), "{result:?}");
            }
            Ending::StopAfterFirstSave => {
                let halt = |_| stop.store(true, Ordering::Relaxed);
                run_until(&mut store, &blocks, 300, batch_txs, &stop, || Ok(()), halt).unwrap();
            }
        }
    }

    #[test]
    fn a_run_ends_with_any_queue_budget() {
        for ending in [
            Ending::SourceFails,
            Ending::WriterFails,
            Ending::StopAfterFirstSave,
        ] {
            for queue_bytes in [0, 1, 20_000] {
                for batch_txs in [1, 50] {
                    // On a thread of its own, so that a run that stands still
                    // fails the test instead of hanging it.
                    let (done, ended) = mpsc::channel();
                    thread::spawn(move || {
                        end_run(ending, queue_bytes, batch_txs);
                        done.send(()).unwrap();
                    });
                    ended
                        .recv_timeout(Duration::from_secs(120))
                        .unwrap_or_else(|_| {
                            panic!("{ending:?}, queues {queue_bytes}, saves {batch_txs}: stood still or failed")
                        });
                }
            }
        }
    }
}
