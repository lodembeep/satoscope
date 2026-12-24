//! The changes not yet saved, held in hash maps that are reserved from the
//! byte budget when the store is made.
//!
//! An entry is never removed before a flush, so the maps have no deleted
//! slots, never rehash, and stay the size they were reserved at. A coin
//! added and spent between two flushes keeps its entry, but is never
//! written.

use std::collections::HashMap;

use codec::primitives::AddrId;
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::Encode;

use sorted::FixedTable;

/// The newest value of a key.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Change<T> {
    pub(crate) value: T,

    /// Whether the saved table holds the key, so that deleting it has to be
    /// written.
    pub(crate) saved: bool,
}

/// A coin, or `None` once it is spent.
type CoinChange = Change<Option<UtxoValue>>;

/// A balance, zero if the address holds nothing.
type BalanceChange = Change<u64>;

/// Fewest slots of each map.
const MIN_SLOTS: usize = 16;

/// Bytes one slot of each map takes: the entry and its control byte in
/// both, and the references a flush sorts, which exist for up to 3 slots
/// in 4 of each map.
const SLOT_BYTES: u64 = (size_of::<(UtxoKey, CoinChange)>()
    + size_of::<(AddrId, BalanceChange)>()
    + 2
    + 2 * size_of::<(&UtxoKey, &CoinChange)>() * 3 / 4) as u64;

/// Fewest bytes a buffer can be made with.
#[cfg(test)]
pub(crate) const MIN_BYTES: u64 = MIN_SLOTS as u64 * SLOT_BYTES;

/// The most coins one block can change: a block weighs at most 4,000,000,
/// and no output weighs less than 36. A store's buffers each hold at least
/// this many, so that no block makes one grow past its budget.
pub(crate) const BLOCK_CHANGES: usize = 4_000_000 / 36;

/// Fewest bytes of each buffer of a store.
pub(crate) fn block_bytes() -> u64 {
    bytes_for(BLOCK_CHANGES)
}

/// Changes that a buffer of `bytes` holds.
pub(crate) fn changes_in(bytes: u64) -> u64 {
    slots_in(bytes).map_or(0, |slots| capacity(slots) as u64)
}

/// Fewest bytes of a buffer with room for `changes` changed coins.
pub(crate) fn bytes_for(changes: usize) -> u64 {
    let slots = changes
        .saturating_mul(4)
        .div_ceil(3)
        .checked_next_power_of_two()
        .unwrap_or(usize::MAX)
        .max(MIN_SLOTS);

    (slots as u64).saturating_mul(SLOT_BYTES)
}

#[derive(Debug)]
pub(crate) struct Buffer {
    pub(crate) coins: HashMap<UtxoKey, CoinChange>,
    pub(crate) balances: HashMap<AddrId, BalanceChange>,

    /// Slots of each map, a power of two.
    slots: usize,
}

impl Buffer {
    /// Reserves the largest buffer that fits in `bytes`, or `None` if not
    /// even the smallest one does.
    pub(crate) fn new(bytes: u64) -> Option<Self> {
        let slots = slots_in(bytes)?;

        Some(Self {
            coins: HashMap::with_capacity(capacity(slots)),
            balances: HashMap::with_capacity(capacity(slots)),
            slots,
        })
    }

    /// Bytes of the buffer that the changes fill.
    pub(crate) fn bytes(&self) -> u64 {
        let entries = self.coins.len().max(self.balances.len());

        (entries as u64 * SLOT_BYTES * 4).div_ceil(3)
    }

    /// Changes the buffer holds.
    pub(crate) fn holds(&self) -> usize {
        capacity(self.slots)
    }

    /// Bytes the changes may fill. The maps hold an eighth more entries
    /// before they grow, which is room for the block that crosses this line.
    pub(crate) fn room(&self) -> u64 {
        self.slots as u64 * SLOT_BYTES
    }

    /// Writes the changes to the tables. The buffer keeps them, and writing
    /// them again is safe, since the newest row of a key wins.
    pub(crate) fn write(
        &self,
        coins: &mut impl FixedTable<36, 12>,
        balances: &mut impl FixedTable<4, 8>,
    ) -> Result<(), sorted::Error> {
        let mut rows: Vec<_> = self
            .coins
            .iter()
            .filter(|(_, change)| change.saved || change.value.is_some())
            .collect();
        rows.sort_unstable_by_key(|(key, _)| *key);
        coins.flush(
            rows.iter()
                .map(|&(key, change)| (key.encode(), change.value.map(|coin| coin.encode()))),
        )?;
        drop(rows);

        // A zero balance is deleted, so that an older one cannot come back.
        let mut rows: Vec<_> = self
            .balances
            .iter()
            .filter(|(_, change)| change.saved || change.value != 0)
            .collect();
        rows.sort_unstable_by_key(|(addr_id, _)| *addr_id);
        balances.flush(rows.iter().map(|&(addr_id, change)| {
            let value = (change.value != 0).then(|| change.value.to_be_bytes());
            (addr_id.encode(), value)
        }))?;

        Ok(())
    }

    /// Empties the buffer.
    pub(crate) fn clear(&mut self) {
        // A block larger than the room left grows a map. It goes back to its
        // reserved size here.
        self.coins.clear();
        self.coins.shrink_to(capacity(self.slots));
        self.balances.clear();
        self.balances.shrink_to(capacity(self.slots));
    }
}

/// Slots of the largest buffer that fits in `bytes`.
fn slots_in(bytes: u64) -> Option<usize> {
    let fit = usize::try_from(bytes / SLOT_BYTES).unwrap_or(usize::MAX);

    (fit >= MIN_SLOTS).then(|| 1 << fit.ilog2())
}

/// Bytes that the buffer made from `bytes` takes.
pub(crate) fn taken_from(bytes: u64) -> Option<u64> {
    slots_in(bytes).map(|slots| slots as u64 * SLOT_BYTES)
}

/// Entries a hash map of `slots` slots holds before it grows.
fn capacity(slots: usize) -> usize {
    slots / 8 * 7
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_no_more_than_it_is_given() {
        assert!(Buffer::new(MIN_BYTES - 1).is_none());

        for bytes in [MIN_BYTES, 10_000, 1_000_000, 64_000_000] {
            let buffer = Buffer::new(bytes).unwrap();

            assert!(buffer.room() <= bytes);
            assert!(buffer.room() * 2 > bytes);
            assert_eq!(buffer.bytes(), 0);
            // The maps got the slots the bytes were counted for.
            assert_eq!(buffer.coins.capacity(), capacity(buffer.slots));
            assert_eq!(buffer.balances.capacity(), capacity(buffer.slots));
        }
    }

    #[test]
    fn the_wanted_bytes_have_room_for_the_changes() {
        for changes in [0_usize, 1, 12, 13, 1_000, 98_304, 98_305] {
            let buffer = Buffer::new(bytes_for(changes)).unwrap();

            assert!(buffer.slots / 4 * 3 >= changes);
        }
    }

    #[test]
    fn stays_the_size_it_was_reserved_at() {
        let mut buffer = Buffer::new(10_000).unwrap();
        let reserved = buffer.coins.capacity();
        let coin = Change {
            value: None,
            saved: false,
        };

        let mut n = 0_u32;
        while buffer.bytes() < buffer.room() {
            buffer.coins.insert(
                UtxoKey {
                    txid: [0; 32],
                    vout: n,
                },
                coin,
            );
            n += 1;
        }

        buffer.coins.clear();
        assert_eq!(buffer.coins.capacity(), reserved);
    }
}
