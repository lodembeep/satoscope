//! The unspent coins and the current balance of each address, for the
//! blocks that are deep enough to be saved.
//!
//! Changes collect in a buffer in memory, reserved from a byte budget, over
//! two tables of the `sorted` crate (see [`FixedTable`]). A balance changes with its coins, so
//! the balance of an address is always the sum of its unspent coins.
//!
//! Only blocks that no reorg can remove are applied here, so nothing is
//! ever undone. The newer blocks belong to the layer above, and so does the
//! choice of when to save.
//!
//! The budget decides how much the buffer holds, never what is read back.

mod buffer;
mod disk;
mod verify;

use std::fmt::Write;

use codec::error::CodecError;
use codec::primitives::{AddrId, Height};
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::{Decode, Encode};

use crate::buffer::{Buffer, Change};
pub use crate::disk::{BalancesOnDisk, CoinsOnDisk};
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
    /// With this it has room for all the changes of a save, and for what
    /// spares the saved tables reads.
    pub wanted: u64,
}

/// The bytes the buffer needs if up to `changes` coins change between two
/// flushes. The memory of the saved tables comes on top, see
/// [`CoinStore::needs`].
#[must_use]
pub fn buffer_needs(changes: usize) -> Needs {
    Needs {
        min: buffer::MIN_BYTES,
        wanted: buffer::bytes_for(changes),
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
pub struct CoinStore<C, B> {
    coins: C,
    balances: B,
    buffer: Buffer,
    /// Height of the block to apply next.
    next: Height,
    /// Height of the first block the saved tables do not hold.
    replay_from: Height,
    /// Memory the two saved tables share, if this store opened them.
    table_bytes: Option<u64>,
}

impl<C: FixedTable<36, 12>, B: FixedTable<4, 8>> CoinStore<C, B> {
    /// Puts a buffer of at most `budget` bytes over the saved coins and
    /// balances, which hold the blocks below `replay_from`. The buffer is
    /// reserved at once.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BudgetTooSmall`] if the smallest buffer does not fit.
    pub fn new(coins: C, balances: B, replay_from: Height, budget: u64) -> Result<Self, Error> {
        let buffer = Buffer::new(budget).ok_or(Error::BudgetTooSmall {
            budget,
            needed: buffer::MIN_BYTES,
        })?;

        Ok(Self {
            coins,
            balances,
            buffer,
            next: replay_from,
            replay_from,
            table_bytes: None,
        })
    }

    /// Reads an unspent coin, or `None` if it is unknown or spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the saved coins cannot be read.
    pub fn get(&self, key: &UtxoKey) -> Result<Option<UtxoValue>, Error> {
        match self.buffer.coins.get(key) {
            Some(change) => Ok(change.value),
            None => self.saved_coin(key),
        }
    }

    /// The balance of an address, zero if it holds no coin.
    ///
    /// # Errors
    ///
    /// Returns an error if the saved balances cannot be read.
    pub fn balance(&self, addr_id: AddrId) -> Result<u64, Error> {
        Ok(self.balance_change(addr_id)?.value)
    }

    /// Adds a new coin, and its amount to its address's balance. Nothing
    /// changes on an error.
    ///
    /// # Errors
    ///
    /// Returns an error if the coin is unspent already, the balance does not
    /// fit in a u64, or a saved table cannot be read.
    pub fn add(&mut self, key: UtxoKey, coin: UtxoValue) -> Result<(), Error> {
        let saved = match self.buffer.coins.get(&key) {
            Some(Change { value: Some(_), .. }) => return Err(Error::CoinExists(key)),
            Some(change) => change.saved,
            None => {
                if self.saved_coin(&key)?.is_some() {
                    return Err(Error::CoinExists(key));
                }
                false
            }
        };
        let balance = self.balance_change(coin.addr_id)?;
        let value = balance
            .value
            .checked_add(coin.amount)
            .ok_or(Error::BalanceOverflow(coin.addr_id))?;

        let change = Change {
            value: Some(coin),
            saved,
        };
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
        let (coin, saved) = match self.buffer.coins.get(key) {
            Some(change) => (change.value, change.saved),
            None => (self.saved_coin(key)?, true),
        };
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
    /// A coinbase that repeats an earlier one creates nothing: its coin is
    /// there already, and its address's balance stays as it is.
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

    /// Writes the buffer to the saved tables and empties it. What
    /// [`CoinStore::section`] then gives is to be committed.
    ///
    /// # Errors
    ///
    /// Returns an error if a table cannot be written. The buffer keeps
    /// everything then, and flushing again is safe. One table may be written
    /// and the other not, so commit nothing until a flush succeeds.
    pub fn flush(&mut self) -> Result<(), Error> {
        self.share_memory(
            self.buffer.coins.len() as u64,
            self.buffer.balances.len() as u64,
        )?;
        self.buffer.flush(&mut self.coins, &mut self.balances)?;
        self.replay_from = self.next;

        Ok(())
    }

    /// Does one step of merging in a saved table. Says whether there was
    /// anything to do, in which case there is a new section to commit.
    ///
    /// # Errors
    ///
    /// Returns an error if a table cannot be read or written.
    pub fn merge_step(&mut self) -> Result<bool, Error> {
        self.share_memory(0, 0)?;

        Ok(self.coins.merge_step()? || self.balances.merge_step()?)
    }

    /// Gives the balances what they need for `balance_rows` more rows and
    /// their next merge, and the coins the rest, whose filters make room.
    fn share_memory(&mut self, coin_rows: u64, balance_rows: u64) -> Result<(), Error> {
        let Some(bytes) = self.table_bytes else {
            return Ok(());
        };
        let balances = self.balances.minimum_bytes(balance_rows);
        let needed = balances.saturating_add(self.coins.minimum_bytes(coin_rows));
        if needed > bytes {
            return Err(Error::BudgetTooSmall {
                budget: bytes + self.buffer.room(),
                needed: needed + self.buffer.room(),
            });
        }
        self.coins.set_ram_bytes(bytes - balances)?;
        self.balances.set_ram_bytes(balances)?;

        Ok(())
    }

    /// What the list has to hold for the saved tables as they are.
    #[must_use]
    pub fn section(&self) -> Section {
        Section {
            replay_from: self.replay_from,
            coins: self.coins.section(),
            balances: self.balances.section(),
        }
    }

    /// Lets the tables delete the files that `stored`, the section now in
    /// the list, no longer names.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be deleted.
    pub fn committed(&mut self, stored: &Section) -> Result<(), Error> {
        self.coins.committed(&stored.coins)?;
        self.balances.committed(&stored.balances)?;

        Ok(())
    }

    /// Checks every saved balance against the sum of the saved coins of its
    /// address, using about `budget` more bytes. It reads both tables once
    /// for each `budget / 8` ids, so more memory means fewer passes.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unbalanced`] for an address that does not add up, or
    /// an error if a table cannot be read.
    pub fn verify(&self, budget: u64) -> Result<(), Error> {
        let width = usize::try_from(budget / 8)
            .unwrap_or(usize::MAX)
            .clamp(1, 1 << 32);

        verify::balances_add_up(&self.coins, &self.balances, width)
    }

    /// Bytes of the buffer that the changes fill. Flush when this reaches
    /// [`CoinStore::buffer_room`], or sooner.
    #[must_use]
    pub fn buffer_bytes(&self) -> u64 {
        self.buffer.bytes()
    }

    /// Bytes the changes may fill, at most the budget. One block over is
    /// fine. Much more takes memory over the budget until the next flush.
    #[must_use]
    pub fn buffer_room(&self) -> u64 {
        self.buffer.room()
    }

    /// The saved coins and balances, without the buffer. Their snapshots
    /// are for the lookahead.
    #[must_use]
    pub fn tables(&self) -> (&C, &B) {
        (&self.coins, &self.balances)
    }

    /// Gives back the saved tables and drops what was not flushed.
    #[must_use]
    pub fn into_tables(self) -> (C, B) {
        (self.coins, self.balances)
    }

    /// The balance of an address as the buffer would hold it.
    fn balance_change(&self, addr_id: AddrId) -> Result<Change<u64>, Error> {
        if let Some(&change) = self.buffer.balances.get(&addr_id) {
            return Ok(change);
        }
        let saved = self.balances.get(&addr_id.encode())?;

        Ok(Change {
            value: saved.map_or(0, u64::from_be_bytes),
            saved: saved.is_some(),
        })
    }

    /// A coin as the saved table holds it.
    fn saved_coin(&self, key: &UtxoKey) -> Result<Option<UtxoValue>, Error> {
        let row = self.coins.get(&key.encode())?;

        Ok(row.map(|row| UtxoValue::decode(&row)).transpose()?)
    }
}
