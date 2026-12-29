//! The unspent coins and the current balance of each address, for the
//! blocks that are deep enough to be saved.
//!
//! Changes collect in a buffer in memory, reserved from a byte budget, over
//! two tables of the `sorted` crate (see [`FixedTable`]). A balance changes
//! with its coins, so the balance of an address is always the sum of its
//! unspent coins.
//!
//! A save does not stop the blocks: [`CoinStore::freeze`] sets the full
//! buffer aside and hands out the tables as a [`Save`], which another thread
//! writes while a second buffer fills. Reads go through the buffer that
//! fills, then the frozen one, then the tables.
//!
//! Only blocks that no reorg can remove are applied here, so nothing is
//! ever undone. The newer blocks belong to the layer above, and so does the
//! choice of when to save.
//!
//! The budget decides how much the buffer holds, never what is read back.

mod buffer;
mod disk;
mod merge;
mod save;
mod verify;

use std::fmt::Write;
use std::sync::Arc;

use codec::error::CodecError;
use codec::primitives::{AddrId, Height};
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::{Decode, Encode};

use crate::buffer::{Buffer, Change};
pub use crate::disk::{BalancesOnDisk, CoinsOnDisk};
pub use crate::merge::{Merge, Merged};
pub use crate::save::Save;
pub use sorted::{FixedReader, FixedTable};

/// Error of the coins and balances.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The byte budget does not fit what has to be in memory.
    #[error("{budget} bytes are too few for the coins and balances: they need at least {needed}")]
    BudgetTooSmall {
        /// The budget given.
        budget: u64,
        /// The fewest bytes that work.
        needed: u64,
    },

    /// A saved table could not be read or written.
    #[error("coin tables: {0}")]
    Table(#[from] sorted::Error),

    /// A saved row does not decode.
    #[error("coin tables: {0}")]
    Row(#[from] CodecError),

    /// The bytes kept for the two tables do not split in two.
    #[error("the coins section of the list is damaged")]
    Section,

    /// A block that is not the next one.
    #[error("block {} cannot be applied to the coins: the next one is {}", .given.0, .next.0)]
    OutOfOrder {
        /// Height of the block given.
        given: Height,
        /// Height of the block that comes next.
        next: Height,
    },

    /// A spent coin is not there.
    #[error("unknown coin {}", outpoint(.0))]
    MissingCoin(UtxoKey),

    /// A created coin is unspent already.
    #[error("coin {} is there already", outpoint(.0))]
    CoinExists(UtxoKey),

    /// A block names a coin with another address or amount than the one
    /// held.
    #[error("coin {} does not have the address and amount the block names", outpoint(.0))]
    CoinMismatch(UtxoKey),

    /// The tables are with a [`Save`] that has not come back.
    #[error("a save of the coins and balances is still running")]
    Saving,

    /// A save failed, so the saved tables do not agree with each other.
    #[error("a save of the coins and balances failed: save again before committing")]
    Unsaved,

    /// An address's coins are worth more than its balance.
    #[error("the balance of addr_id {} would go below zero", .0.0)]
    NegativeBalance(AddrId),

    /// A balance does not fit in a u64.
    #[error("the balance of addr_id {} would go above 2^64 satoshis", .0.0)]
    BalanceOverflow(AddrId),

    /// A saved balance is not the sum of the address's saved coins.
    #[error("the balance of addr_id {} is not the sum of its coins", .0.0)]
    Unbalanced(AddrId),
}

/// A coin's outpoint as block explorers write it.
fn outpoint(key: &UtxoKey) -> String {
    let mut text = String::with_capacity(75);
    for byte in key.txid.iter().rev() {
        let _ = write!(text, "{byte:02x}");
    }
    let _ = write!(text, ":{}", key.vout);
    text
}

/// Bytes of memory the store needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Needs {
    /// Below this it cannot be made.
    pub min: u64,
    /// With this it has room for all the changes of a save and as many while
    /// it is written, and for what spares the saved tables reads.
    pub wanted: u64,
}

/// The bytes the two buffers need if up to `changes` coins change between
/// two saves. The memory of the saved tables comes on top, see
/// [`CoinStore::needs`].
#[must_use]
pub fn buffer_needs(changes: usize) -> Needs {
    let min = 2 * buffer::block_bytes();

    Needs {
        min,
        wanted: buffer::bytes_for(changes).saturating_mul(2).max(min),
    }
}

/// What the list of valid files holds for the coins and balances.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// Height of the first block the saved tables do not hold. The coin log
    /// is replayed from it.
    pub replay_from: Height,
    /// The section of the coins table.
    pub coins: Vec<u8>,
    /// The section of the balances table.
    pub balances: Vec<u8>,
}

impl Section {
    /// The section of tables that hold nothing yet.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            replay_from: Height(0),
            coins: Vec::new(),
            balances: Vec::new(),
        }
    }

    fn of(
        coins: &impl FixedTable<36, 20>,
        balances: &impl FixedTable<4, 8>,
        replay_from: Height,
    ) -> Self {
        Self {
            replay_from,
            coins: coins.section(),
            balances: balances.section(),
        }
    }

    /// Both tables' sections as one run of bytes, without `replay_from`,
    /// which the list keeps on its own.
    ///
    /// # Panics
    ///
    /// Panics if the coins section takes 4 GiB or more.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let coins = u32::try_from(self.coins.len()).expect("a section is small");
        let mut bytes = coins.to_be_bytes().to_vec();
        bytes.extend_from_slice(&self.coins);
        bytes.extend_from_slice(&self.balances);
        bytes
    }

    /// Splits what [`Section::to_bytes`] gave.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Section`] if the bytes are too short.
    pub fn from_bytes(replay_from: Height, bytes: &[u8]) -> Result<Self, Error> {
        let (len, rest) = bytes.split_first_chunk().ok_or(Error::Section)?;
        let len = u32::from_be_bytes(*len) as usize;
        let (coins, balances) = rest.split_at_checked(len).ok_or(Error::Section)?;

        Ok(Self {
            replay_from,
            coins: coins.to_vec(),
            balances: balances.to_vec(),
        })
    }
}

/// The unspent coins and the balances.
///
/// After an error from [`CoinStore::apply`], drop it: part of the block is
/// in the buffer. Starting again from the saved tables and replaying the
/// coin log is then safe.
#[derive(Debug)]
pub struct CoinStore<C: FixedTable<36, 20>, B: FixedTable<4, 8>> {
    /// The saved tables, or `None` while a [`Save`] has them.
    tables: Option<(C, B)>,
    /// What reads of saved rows go through.
    saved: (C::Snapshot, B::Snapshot),
    /// The last section that holds whole saves only.
    section: Section,
    /// The changes that fill.
    buffer: Buffer,
    /// The changes being saved, and the height they reach.
    frozen: Option<(Arc<Buffer>, Height)>,
    /// The second buffer, while none is frozen.
    spare: Option<Buffer>,
    /// Height of the block to apply next.
    next: Height,
    /// Memory the two saved tables share, if this store opened them.
    table_bytes: Option<u64>,
    /// The most that readers' views of replaced files may keep.
    views_bytes: u64,
    /// Merges that were done while a save had the tables.
    waiting: Waiting<C, B>,
    /// Why one of those could not go in, until it is told.
    merge_error: Option<Error>,
}

/// Merges to put in when the tables are back.
struct Waiting<C: FixedTable<36, 20>, B: FixedTable<4, 8>>(Vec<Merged<C, B>>);

impl<C: FixedTable<36, 20>, B: FixedTable<4, 8>> std::fmt::Debug for Waiting<C, B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} merges", self.0.len())
    }
}

impl<C: FixedTable<36, 20>, B: FixedTable<4, 8>> CoinStore<C, B> {
    /// Puts two buffers of at most `budget` bytes together over the saved
    /// coins and balances, which hold the blocks below `replay_from`. The
    /// buffers are reserved at once, and each holds at least one block of
    /// the largest size.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BudgetTooSmall`] if the smallest buffers do not fit.
    pub fn new(coins: C, balances: B, replay_from: Height, budget: u64) -> Result<Self, Error> {
        let needed = 2 * buffer::block_bytes();
        let too_small = || Error::BudgetTooSmall { budget, needed };
        if budget < needed {
            return Err(too_small());
        }
        let buffer = Buffer::new(budget / 2).ok_or_else(too_small)?;
        let spare = Buffer::new(budget / 2).ok_or_else(too_small)?;

        Ok(Self::with(
            coins,
            balances,
            replay_from,
            (buffer, spare),
            None,
        ))
    }

    fn with(
        mut coins: C,
        mut balances: B,
        replay_from: Height,
        (buffer, spare): (Buffer, Buffer),
        table_bytes: Option<u64>,
    ) -> Self {
        Self {
            saved: (coins.keep(), balances.keep()),
            section: Section::of(&coins, &balances, replay_from),
            tables: Some((coins, balances)),
            buffer,
            frozen: None,
            spare: Some(spare),
            next: replay_from,
            table_bytes,
            views_bytes: u64::MAX,
            waiting: Waiting(Vec::new()),
            merge_error: None,
        }
    }

    /// Reads an unspent coin, or `None` if it is unknown or spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the saved coins cannot be read.
    pub fn get(&self, key: &UtxoKey) -> Result<Option<UtxoValue>, Error> {
        Ok(self.coin_change(key)?.value)
    }

    /// [`CoinStore::get`], and whether what is known of the coin was in
    /// memory, so that the saved tables were not read.
    ///
    /// # Errors
    ///
    /// As [`CoinStore::get`].
    pub fn find(&self, key: &UtxoKey) -> Result<(Option<UtxoValue>, bool), Error> {
        let in_memory = self.buffer.coins.contains_key(key)
            || self
                .frozen_change(|buffer| buffer.coins.get(key).copied())
                .is_some();

        Ok((self.get(key)?, in_memory))
    }

    /// The balance of an address, zero if it holds no coin.
    ///
    /// # Errors
    ///
    /// Returns an error if the saved balances cannot be read.
    pub fn balance(&self, addr_id: AddrId) -> Result<u64, Error> {
        Ok(self.balance_change(addr_id)?.value)
    }

    /// Adds a new coin, and its amount to its address's balance. A coin that
    /// repeats an unspent one of an earlier coinbase takes its place, and
    /// the balance stays as it is ([`UtxoValue::replaced_by`]). Nothing
    /// changes on an error.
    ///
    /// # Errors
    ///
    /// Returns an error if the coin is unspent already, the balance does not
    /// fit in a u64, or a saved table cannot be read.
    pub fn add(&mut self, key: UtxoKey, coin: UtxoValue) -> Result<(), Error> {
        let Change {
            value: there,
            saved,
        } = self.coin_change(&key)?;
        let change = Change {
            value: Some(coin),
            saved,
        };
        if let Some(there) = there {
            if !there.replaced_by(&coin) {
                return Err(Error::CoinExists(key));
            }
            self.buffer.coins.insert(key, change);
            return Ok(());
        }
        let balance = self.balance_change(coin.addr_id)?;
        let value = balance
            .value
            .checked_add(coin.amount)
            .ok_or(Error::BalanceOverflow(coin.addr_id))?;

        self.buffer.coins.insert(key, change);
        self.buffer
            .balances
            .insert(coin.addr_id, Change { value, ..balance });

        Ok(())
    }

    /// Takes a coin out and returns it, and takes its amount from its
    /// address's balance. Nothing changes on an error.
    ///
    /// # Errors
    ///
    /// Returns an error if the coin is unknown or spent, its address's
    /// balance is below its amount, or a saved table cannot be read.
    pub fn spend(&mut self, key: &UtxoKey) -> Result<UtxoValue, Error> {
        let Change { value: coin, saved } = self.coin_change(key)?;
        let coin = coin.ok_or(Error::MissingCoin(*key))?;
        let balance = self.balance_change(coin.addr_id)?;
        let value = balance
            .value
            .checked_sub(coin.amount)
            .ok_or(Error::NegativeBalance(coin.addr_id))?;

        self.buffer
            .coins
            .insert(*key, Change { value: None, saved });
        self.buffer
            .balances
            .insert(coin.addr_id, Change { value, ..balance });

        Ok(coin)
    }

    /// Applies the block at `height` from the coin log: adds the coins it
    /// created, those it also spent included, then spends the coins it
    /// spent.
    ///
    /// A coinbase that repeats an earlier one creates its coin again: the
    /// coin becomes its own, and its address's balance stays as it is.
    ///
    /// # Errors
    ///
    /// Returns an error if the block is not the next one, as
    /// [`CoinStore::add`] and [`CoinStore::spend`] do, or if a spent coin is
    /// not the one held.
    pub fn apply(
        &mut self,
        height: Height,
        created: &[(UtxoKey, UtxoValue)],
        spent: &[(UtxoKey, UtxoValue)],
    ) -> Result<(), Error> {
        if height != self.next {
            return Err(Error::OutOfOrder {
                given: height,
                next: self.next,
            });
        }
        for &(key, coin) in created {
            self.add(key, coin)?;
        }
        for (key, coin) in spent {
            if self.spend(key)? != *coin {
                return Err(Error::CoinMismatch(*key));
            }
        }
        self.next = Height(height.0 + 1);

        Ok(())
    }

    /// Changes the bytes the store may take, from the next save or merge
    /// on. The buffers keep the size they were made with.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BudgetTooSmall`] if the buffers alone take more.
    pub fn set_budget(&mut self, budget: u64) -> Result<(), Error> {
        let needed = 2 * self.buffer.room();
        let bytes = budget
            .checked_sub(needed)
            .ok_or(Error::BudgetTooSmall { budget, needed })?;
        if let Some(table_bytes) = &mut self.table_bytes {
            *table_bytes = bytes;
        }

        Ok(())
    }

    /// Sets the most memory, outside the budget, that readers' views of
    /// replaced files may keep, half for each table. Past it the oldest of
    /// them stop reading; the store's own reads never do.
    pub fn set_views_bytes(&mut self, bytes: u64) {
        self.views_bytes = bytes;
        self.cap_views();
    }

    /// Passes the views cap to the tables, if they are here.
    fn cap_views(&mut self) {
        if let Some((coins, balances)) = &mut self.tables {
            coins.set_views_bytes(self.views_bytes / 2);
            balances.set_views_bytes(self.views_bytes / 2);
        }
    }

    /// Sets the changes aside and hands out the tables to write them, which
    /// another thread can do while blocks go on being applied. Give the
    /// [`Save`] back to [`CoinStore::finish`].
    ///
    /// After a save that failed, it hands out the same changes again.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Saving`] if the last save has not come back, or the
    /// error of a merge that [`CoinStore::finish`] could not put in.
    ///
    /// # Panics
    ///
    /// Never: one buffer is spare whenever none is frozen.
    pub fn freeze(&mut self) -> Result<Save<C, B>, Error> {
        self.merge_failure()?;
        let tables = self.tables.take().ok_or(Error::Saving)?;
        let (buffer, height) = if let Some((buffer, height)) = &self.frozen {
            (Arc::clone(buffer), *height)
        } else {
            let spare = self.spare.take().expect("a buffer is spare");
            let full = Arc::new(std::mem::replace(&mut self.buffer, spare));
            self.frozen = Some((Arc::clone(&full), self.next));
            (full, self.next)
        };

        Ok(Save::new(tables, buffer, height, self.table_bytes))
    }

    /// Takes a [`Save`] back. If it was written, the new files come in and
    /// the frozen buffer goes out at once, so no read finds a change in
    /// neither. If not, the buffer stays, and reads go on seeing it.
    ///
    /// The merges that waited for the tables go in too. If one fails for
    /// more than a lack of room, the next [`CoinStore::freeze`] or
    /// [`CoinStore::prepare_merge`] gives the error.
    ///
    /// # Panics
    ///
    /// Never for a save from this store, which holds the frozen buffer only
    /// together with it.
    pub fn finish(&mut self, save: Save<C, B>) {
        let (mut coins, mut balances, written) = save.into_tables();
        for merged in std::mem::take(&mut self.waiting.0) {
            let installed = merge::install(
                &mut coins,
                &mut balances,
                self.table_bytes,
                &self.buffer,
                merged,
            );
            match installed {
                // A merge only spares later reads. One there is no room for
                // is dropped, which deletes its files, and made again.
                Ok(())
                | Err(Error::BudgetTooSmall { .. } | Error::Table(sorted::Error::Share { .. })) => {
                }
                Err(error) => self.merge_error = Some(error),
            }
        }
        self.saved = (coins.keep(), balances.keep());
        if written && let Some((frozen, height)) = self.frozen.take() {
            let mut spare = Arc::into_inner(frozen).expect("the save is gone");
            spare.clear();
            self.spare = Some(spare);
            self.section = Section::of(&coins, &balances, height);
        }
        self.tables = Some((coins, balances));
        self.cap_views();
    }

    /// The error a held merge ran into, once.
    fn merge_failure(&mut self) -> Result<(), Error> {
        self.merge_error.take().map_or(Ok(()), Err)
    }

    /// Saves every change before returning, on this thread.
    ///
    /// # Errors
    ///
    /// Returns an error if a save is running elsewhere, or a table cannot be
    /// written. The changes are all kept then, and flushing again is safe.
    pub fn flush(&mut self) -> Result<(), Error> {
        // The changes of a failed save come first, then the newer ones.
        if self.frozen.is_some() {
            self.save_here()?;
        }
        self.save_here()
    }

    fn save_here(&mut self) -> Result<(), Error> {
        let mut save = self.freeze()?;
        let written = save.write();
        self.finish(save);

        written
    }

    /// Does one step of merging in a saved table. Says whether there was
    /// anything to do, in which case there is a new section to commit. After
    /// a failed save there is none until it has been redone.
    ///
    /// # Errors
    ///
    /// Returns an error if a save is running, or a table cannot be read or
    /// written.
    pub fn merge_step(&mut self) -> Result<bool, Error> {
        let (coins, balances) = self.tables.as_mut().ok_or(Error::Saving)?;
        if self.frozen.is_some() {
            return Ok(false);
        }
        share_memory(coins, balances, self.table_bytes, &self.buffer, (0, 0))?;
        let merged = coins.merge_step()? || balances.merge_step()?;

        self.saved = (coins.keep(), balances.keep());
        self.section = Section::of(coins, balances, self.section.replay_from);
        self.cap_views();

        Ok(merged)
    }

    /// Picks a merge to run on another thread, or `None` if there is none
    /// to start. Its memory is set aside until it is installed or dropped.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Saving`] while a save has the tables (ask
    /// [`Save::prepare_merge`] then), or [`Error::BudgetTooSmall`] if it
    /// does not fit beside a save of a full buffer, or the error of a merge
    /// that [`CoinStore::finish`] could not put in.
    pub fn prepare_merge(&mut self) -> Result<Option<Merge<C, B>>, Error> {
        self.prepare_merge_if(&mut |_| true)
    }

    /// [`CoinStore::prepare_merge`], of the merges whose size on the disk
    /// `accept` takes.
    ///
    /// # Errors
    ///
    /// As [`CoinStore::prepare_merge`].
    pub fn prepare_merge_if(
        &mut self,
        accept: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Option<Merge<C, B>>, Error> {
        self.merge_failure()?;
        let (coins, balances) = self.tables.as_mut().ok_or(Error::Saving)?;
        if self.frozen.is_some() {
            return Ok(None);
        }

        merge::prepare(coins, balances, self.table_bytes, &self.buffer, accept)
    }

    /// Puts a merge that has run in place. There is then a new section to
    /// commit. While a save has the tables, the merge is kept and goes in at
    /// [`CoinStore::finish`]; [`Save::install`] puts it in the save itself.
    ///
    /// # Errors
    ///
    /// Returns an error if it cannot be taken on.
    pub fn install(&mut self, merged: Merged<C, B>) -> Result<(), Error> {
        let Some((coins, balances)) = self.tables.as_mut() else {
            self.waiting.0.push(merged);
            return Ok(());
        };
        merge::install(coins, balances, self.table_bytes, &self.buffer, merged)?;

        self.saved = (coins.keep(), balances.keep());
        // After a failed save the tables wait for it to be done again.
        if self.frozen.is_none() {
            self.section = Section::of(coins, balances, self.section.replay_from);
        }
        self.cap_views();

        Ok(())
    }

    /// What the list has to hold for the saved tables. While a save runs,
    /// that is what they held before it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsaved`] after a save that failed, until one
    /// succeeds.
    pub fn section(&self) -> Result<Section, Error> {
        if self.tables.is_some() && self.frozen.is_some() {
            return Err(Error::Unsaved);
        }

        Ok(self.section.clone())
    }

    /// Lets the tables delete the files that `stored`, the section now in
    /// the list, no longer names.
    ///
    /// # Errors
    ///
    /// Returns an error if a save is running or a file cannot be deleted.
    pub fn committed(&mut self, stored: &Section) -> Result<(), Error> {
        let (coins, balances) = self.tables.as_mut().ok_or(Error::Saving)?;
        coins.committed(&stored.coins)?;
        balances.committed(&stored.balances)?;

        Ok(())
    }

    /// Checks every saved balance against the sum of the saved coins of its
    /// address, using about `budget` more bytes. It reads both tables once
    /// for each `budget / 8` ids, so more memory means fewer passes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unbalanced`] for an address that does not add up, or
    /// an error if a save is running or a table cannot be read.
    pub fn verify(&self, budget: u64) -> Result<(), Error> {
        let (coins, balances) = self.tables.as_ref().ok_or(Error::Saving)?;
        let width = usize::try_from(budget / 8)
            .unwrap_or(usize::MAX)
            .clamp(1, 1 << 32);

        verify::balances_add_up(coins, balances, width)
    }

    /// Bytes that the changes fill in the buffer that takes them. Freeze
    /// before this passes [`CoinStore::buffer_room`].
    #[must_use]
    pub fn buffer_bytes(&self) -> u64 {
        self.buffer.bytes()
    }

    /// Bytes the changes may fill in one buffer. One block over is fine.
    /// Much more takes memory over the budget until the next save.
    #[must_use]
    pub fn buffer_room(&self) -> u64 {
        self.buffer.room()
    }

    /// Bytes of the changes that are frozen and not yet saved.
    #[must_use]
    pub fn saving_bytes(&self) -> u64 {
        self.frozen.as_ref().map_or(0, |(buffer, _)| buffer.bytes())
    }

    /// The saved coins and balances as of the last save that came back,
    /// without the buffers, for reading on other threads.
    #[must_use]
    pub fn snapshots(&self) -> (C::Snapshot, B::Snapshot) {
        self.saved.clone()
    }

    /// Gives back the saved tables and drops what was not saved. `None`
    /// while a [`Save`] has them.
    #[must_use]
    pub fn into_tables(self) -> Option<(C, B)> {
        self.tables
    }

    /// A coin as it is now, and whether the tables will hold it once the
    /// frozen changes are saved.
    fn coin_change(&self, key: &UtxoKey) -> Result<Change<Option<UtxoValue>>, Error> {
        if let Some(&change) = self.buffer.coins.get(key) {
            return Ok(change);
        }
        let value =
            if let Some(change) = self.frozen_change(|buffer| buffer.coins.get(key).copied()) {
                change.value
            } else {
                let row = self.saved.0.get(&key.encode())?;
                row.map(|row| UtxoValue::decode(&row)).transpose()?
            };

        Ok(Change {
            value,
            saved: value.is_some(),
        })
    }

    /// The balance of an address, as [`CoinStore::coin_change`] gives a coin.
    fn balance_change(&self, addr_id: AddrId) -> Result<Change<u64>, Error> {
        if let Some(&change) = self.buffer.balances.get(&addr_id) {
            return Ok(change);
        }
        let value = if let Some(change) =
            self.frozen_change(|buffer| buffer.balances.get(&addr_id).copied())
        {
            change.value
        } else {
            let row = self.saved.1.get(&addr_id.encode())?;
            row.map_or(0, u64::from_be_bytes)
        };

        Ok(Change {
            value,
            saved: value != 0,
        })
    }

    fn frozen_change<T>(&self, find: impl FnOnce(&Buffer) -> Option<T>) -> Option<T> {
        self.frozen.as_ref().and_then(|(buffer, _)| find(buffer))
    }
}

/// Gives the balances what they need for the rows and their next merge, and
/// the coins the rest, whose filters make room. `rows` counts coins and
/// balances.
fn share_memory<C: FixedTable<36, 20>, B: FixedTable<4, 8>>(
    coins: &mut C,
    balances: &mut B,
    table_bytes: Option<u64>,
    buffer: &Buffer,
    rows: (usize, usize),
) -> Result<(), Error> {
    let Some(bytes) = table_bytes else {
        return Ok(());
    };
    let balance_bytes = balances.minimum_bytes(rows.1 as u64);
    let needed = balance_bytes.saturating_add(coins.minimum_bytes(rows.0 as u64));
    if needed > bytes {
        let buffers = 2 * buffer.room();
        return Err(Error::BudgetTooSmall {
            budget: bytes + buffers,
            needed: needed + buffers,
        });
    }
    coins.set_ram_bytes(bytes - balance_bytes)?;
    balances.set_ram_bytes(balance_bytes)?;

    Ok(())
}
