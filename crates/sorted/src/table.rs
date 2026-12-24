//! The two kinds of table, and how their rows are laid out in a block.
//!
//! [`History`] is `threads`. [`Fixed`] is `addr_dict`, coins and balances:
//! rows of a fixed width, where the newest row of a key wins and a delete is
//! a row of its own.

use std::fmt::Debug;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::traits::{Decode, Encode};

use crate::{filter, varint};

/// What a file's filter is built from, gathered while the file is written.
pub trait FilterKeys<K>: Default {
    /// Takes the next key, in key order. Keys that share an entry give one.
    fn push(&mut self, key: &K);
    /// How many entries the filter gets.
    fn len(&self) -> u64;
    /// The hash of each entry.
    fn hashes(&self) -> impl Iterator<Item = u64> + '_;
}

/// The entries of a table whose filters are over whole keys: their hashes.
#[derive(Debug, Default)]
pub struct Hashes(Vec<u64>);

impl<const K: usize> FilterKeys<[u8; K]> for Hashes {
    fn push(&mut self, key: &[u8; K]) {
        self.0.push(filter::hash(key));
    }

    fn len(&self) -> u64 {
        self.0.len() as u64
    }

    fn hashes(&self) -> impl Iterator<Item = u64> + '_ {
        self.0.iter().copied()
    }
}

/// The entries of `threads`, one for each address of the file. The ids come
/// in order, so each is kept as its step from the one before, which mostly
/// takes a byte where a hash takes eight.
#[derive(Debug, Default)]
pub struct Addresses {
    /// The steps, as variable-length integers.
    steps: Vec<u8>,
    last: u32,
    count: u64,
}

impl FilterKeys<ThreadsKey> for Addresses {
    fn push(&mut self, key: &ThreadsKey) {
        let addr_id = key.addr_id.0;
        if self.count > 0 && addr_id == self.last {
            return;
        }
        varint::put(u64::from(addr_id - self.last), &mut self.steps);
        self.last = addr_id;
        self.count += 1;
    }

    fn len(&self) -> u64 {
        self.count
    }

    fn hashes(&self) -> impl Iterator<Item = u64> + '_ {
        let mut steps = self.steps.as_slice();
        let mut addr_id = 0;
        std::iter::from_fn(move || {
            addr_id += varint::take_u32(&mut steps)?;
            Some(address_hash(AddrId(addr_id)))
        })
    }
}

/// The hash of an address in the filter of a `threads` file.
fn address_hash(addr_id: AddrId) -> u64 {
    filter::hash(&addr_id.0.to_be_bytes())
}

/// A kind of table stored in sorted files.
pub trait Table: 'static {
    /// What a row is ordered and found by.
    type Key: Copy + Ord + Debug + Send + Sync;
    /// What a row holds besides its key.
    type Value: Copy + Eq + Debug + Send + Sync;
    /// The rows of one block while it is being filled.
    type Block: Default;
    /// What a file's filter is built from.
    type Filtered: FilterKeys<Self::Key>;

    /// Number in the header of the table's files.
    const KIND: u32;
    /// Bytes of a key in a file's index.
    const KEY_LEN: usize;
    /// About what a row takes on disk, for [`crate::Store::needs`].
    const ROW_BYTES: u64;
    /// The most memory an entry of [`Table::Filtered`] takes, give or take.
    const FILTER_KEY_BYTES: u64;
    /// The least a row with a new filter entry takes in a block.
    const FILTER_ROW_BYTES: u64;

    /// The first four bytes of the key, which pick its slice.
    fn prefix(key: &Self::Key) -> u32;
    /// Appends the `KEY_LEN` bytes of `key`, which sort as the keys do.
    fn put_key(key: &Self::Key, out: &mut Vec<u8>);
    /// Reads a key back from its `KEY_LEN` bytes.
    fn read_key(bytes: &[u8]) -> Option<Self::Key>;
    /// The hash of the filter entry of `key`. Files depend on it.
    fn filter_hash(key: &Self::Key) -> u64;
    /// Whether `value` can be stored.
    fn storable(_value: &Self::Value) -> bool {
        true
    }
    /// Whether `value` says that the key is gone.
    fn is_delete(_value: &Self::Value) -> bool {
        false
    }
    /// Adds a row. Its key is larger than that of the row before it.
    fn push(block: &mut Self::Block, key: Self::Key, value: Self::Value);
    /// Bytes the block takes, give or take the header of its last group.
    fn len(block: &Self::Block) -> usize;
    /// Appends the block's bytes to `out` and empties the block.
    fn finish(block: &mut Self::Block, out: &mut Vec<u8>);
    /// Appends the rows of a block to `rows`. `None` if the bytes are not a
    /// block.
    fn decode(bytes: &[u8], rows: &mut Vec<(Self::Key, Self::Value)>) -> Option<()>;
}

/// Rows of a `K` byte key and a `V` byte value. A value of `None` deletes
/// the key, and is stored as `V` bytes of 0xFF.
#[derive(Debug, Clone, Copy)]
pub struct Fixed<const K: usize, const V: usize>;

/// `addr_dict`: script hash to `addr_id`.
pub type AddrDict = Fixed<32, 4>;

impl<const K: usize, const V: usize> Table for Fixed<K, V> {
    type Key = [u8; K];
    type Value = Option<[u8; V]>;
    type Block = Vec<u8>;
    type Filtered = Hashes;

    #[expect(clippy::cast_possible_truncation, reason = "both are asserted small")]
    const KIND: u32 = {
        assert!(K >= 4 && K < 1 << 15 && V > 0 && V < 1 << 16);
        (K as u32) << 16 | V as u32
    };
    const KEY_LEN: usize = K;
    const ROW_BYTES: u64 = (K + V) as u64;
    const FILTER_KEY_BYTES: u64 = size_of::<u64>() as u64;
    const FILTER_ROW_BYTES: u64 = Self::ROW_BYTES;

    fn filter_hash(key: &Self::Key) -> u64 {
        filter::hash(key)
    }

    fn prefix(key: &Self::Key) -> u32 {
        u32::from_be_bytes([key[0], key[1], key[2], key[3]])
    }

    fn put_key(key: &Self::Key, out: &mut Vec<u8>) {
        out.extend_from_slice(key);
    }

    fn read_key(bytes: &[u8]) -> Option<Self::Key> {
        bytes.try_into().ok()
    }

    fn storable(value: &Self::Value) -> bool {
        *value != Some([0xFF; V])
    }

    fn is_delete(value: &Self::Value) -> bool {
        value.is_none()
    }

    fn push(block: &mut Self::Block, key: Self::Key, value: Self::Value) {
        block.extend_from_slice(&key);
        block.extend_from_slice(&value.unwrap_or([0xFF; V]));
    }

    fn len(block: &Self::Block) -> usize {
        block.len()
    }

    fn finish(block: &mut Self::Block, out: &mut Vec<u8>) {
        out.append(block);
    }

    fn decode(bytes: &[u8], rows: &mut Vec<(Self::Key, Self::Value)>) -> Option<()> {
        let chunks = bytes.chunks_exact(K + V);
        let whole = chunks.remainder().is_empty();
        for row in chunks {
            let value: [u8; V] = row[K..].try_into().ok()?;
            let value = (value != [0xFF; V]).then_some(value);
            rows.push((row[..K].try_into().ok()?, value));
        }
        whole.then_some(())
    }
}

/// `threads`: `(addr_id, height, tx_index)` to the balance after it. The
/// rows of an address are one group: the step from the address before, the
/// number of rows, then per row the step in height, the `tx_index` and the
/// balance, all as variable-length integers.
#[derive(Debug, Clone, Copy)]
pub struct History;

/// A block of `threads` being filled.
#[derive(Debug, Default)]
pub struct HistoryBlock {
    /// The finished groups.
    done: Vec<u8>,
    /// The rows of the group being filled.
    group: Vec<u8>,
    /// Its address and rows, and the height of its last row.
    open: Option<(u32, u64, u32)>,
    /// The address of the last finished group, or 0.
    previous: u32,
}

impl HistoryBlock {
    fn close_group(&mut self) {
        if let Some((addr_id, rows, _)) = self.open.take() {
            varint::put(u64::from(addr_id - self.previous), &mut self.done);
            varint::put(rows, &mut self.done);
            self.done.append(&mut self.group);
            self.previous = addr_id;
        }
    }
}

impl Table for History {
    type Key = ThreadsKey;
    type Value = ThreadsValue;
    type Block = HistoryBlock;
    type Filtered = Addresses;

    const KIND: u32 = 1;
    const KEY_LEN: usize = 12;
    const ROW_BYTES: u64 = 9;
    // Steps under 16,384 take two bytes at most, and a slice of 2^25 ids has
    // room for only 2,048 longer ones.
    const FILTER_KEY_BYTES: u64 = 2;
    // The address step, the number of rows, and one row.
    const FILTER_ROW_BYTES: u64 = 5;

    /// The filter is over the addresses: a lookup asks for all rows of one.
    fn filter_hash(key: &Self::Key) -> u64 {
        address_hash(key.addr_id)
    }

    fn prefix(key: &Self::Key) -> u32 {
        key.addr_id.0
    }

    fn put_key(key: &Self::Key, out: &mut Vec<u8>) {
        out.extend_from_slice(&key.encode());
    }

    fn read_key(bytes: &[u8]) -> Option<Self::Key> {
        ThreadsKey::decode(bytes).ok()
    }

    fn push(block: &mut Self::Block, key: Self::Key, value: Self::Value) {
        if block
            .open
            .is_none_or(|(addr_id, ..)| addr_id != key.addr_id.0)
        {
            block.close_group();
        }
        let (rows, height) = block
            .open
            .map_or((0, 0), |(_, rows, height)| (rows, height));
        varint::put(u64::from(key.height.0 - height), &mut block.group);
        varint::put(u64::from(key.tx_index.0), &mut block.group);
        varint::put(value.balance, &mut block.group);
        block.open = Some((key.addr_id.0, rows + 1, key.height.0));
    }

    fn len(block: &Self::Block) -> usize {
        block.done.len() + block.group.len()
    }

    fn finish(block: &mut Self::Block, out: &mut Vec<u8>) {
        block.close_group();
        out.append(&mut block.done);
        block.previous = 0;
    }

    fn decode(mut bytes: &[u8], rows: &mut Vec<(Self::Key, Self::Value)>) -> Option<()> {
        let mut addr_id = 0_u32;
        while !bytes.is_empty() {
            addr_id = addr_id.checked_add(varint::take_u32(&mut bytes)?)?;
            let mut height = 0_u32;
            for _ in 0..varint::take(&mut bytes)? {
                height = height.checked_add(varint::take_u32(&mut bytes)?)?;
                let key = ThreadsKey {
                    addr_id: AddrId(addr_id),
                    height: Height(height),
                    tx_index: TxIndex(varint::take_u32(&mut bytes)?),
                };
                let balance = varint::take(&mut bytes)?;
                rows.push((key, ThreadsValue { balance }));
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(addr_id: u32, height: u32, tx_index: u32) -> ThreadsKey {
        ThreadsKey {
            addr_id: AddrId(addr_id),
            height: Height(height),
            tx_index: TxIndex(tx_index),
        }
    }

    #[test]
    fn the_addresses_of_a_filter_come_once_each_and_take_little() {
        let ids = [0, 1, 2, 100, 20_000, u32::MAX - 1, u32::MAX];
        let mut addresses = Addresses::default();
        for id in ids {
            for height in 0..3 {
                addresses.push(&key(id, height, 0));
            }
        }

        assert_eq!(addresses.len(), ids.len() as u64);
        let expected = ids.map(|id| History::filter_hash(&key(id, 9, 9)));
        assert!(addresses.hashes().eq(expected));
        // A byte each for the near ones, five at most for a jump.
        assert_eq!(addresses.steps.len(), 1 + 1 + 1 + 1 + 3 + 5 + 1);
    }

    #[test]
    fn a_history_block_gives_back_its_rows_and_starts_clean_again() {
        let rows = [
            (key(0, 0, 0), 5),
            (key(0, 0, 1), 0),
            (key(0, 9, 0), u64::MAX),
            (key(7, 3, 2), 1),
            (key(u32::MAX, u32::MAX, u32::MAX), 2),
        ]
        .map(|(key, balance)| (key, ThreadsValue { balance }));

        let mut block = HistoryBlock::default();
        for _ in 0..2 {
            for (key, value) in rows {
                History::push(&mut block, key, value);
            }
            let mut bytes = Vec::new();
            History::finish(&mut block, &mut bytes);
            let mut back = Vec::new();
            History::decode(&bytes, &mut back).unwrap();
            assert_eq!(back, rows);
        }
    }
}
