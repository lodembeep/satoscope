//! Shares the RAM limit entered when the program starts among everything
//! that keeps memory, from how large each part is now. The sync works it out
//! again at each save, since the parts grow.
//!
//! The order: the sync's own buffers, then what each part cannot work
//! without, saves and merges included, then the rest by weight. Readers that
//! hold old files get a part of the rest up to a cap, so they never make the
//! limit too small and never pause the sync.
//!
//! # Assumptions
//!
//! - The sync's queues are those of `ingest` today, full to the last block
//!   ([`Pipeline`]), each block as large as [`Sizes::block_bytes`].
//! - A decoded block takes [`DECODED`] times its serialized size, and one
//!   prepared for the writer [`PREPARED`] times. Ordinary blocks, not ones
//!   built to be as large in memory as they can.
//! - A save of a table runs beside a merge of all of it.
//! - The history and address write buffers, not built yet, take
//!   [`ROW_BYTES`] per change and hold one block of the largest size, twice.
//! - Not counted: program code, thread stacks, the list of block hashes, the
//!   sockets' buffers and the few blocks of a file in use.

use coins::{BalancesOnDisk, CoinStore, CoinsOnDisk};
use sorted::{AddrDict, History, Options, Store};

/// Bytes of memory per serialized byte of a decoded block.
pub const DECODED: u64 = 3;

/// Bytes of memory per serialized byte of a block prepared for the writer.
pub const PREPARED: u64 = 2;

/// Bytes a change takes in the history and address write buffers.
pub const ROW_BYTES: u64 = 64;

/// The most outputs and inputs a block can hold: it weighs at most
/// 4,000,000, and none weighs less than 36.
const BLOCK_CHANGES: u64 = 4_000_000 / 36;

/// How the rest is shared: table filters and row cache, write buffers,
/// address cache, and what is left to the system's file cache.
const WEIGHTS: [u64; 4] = [4, 3, 3, 2];

/// Readers' old files take at most this part of the limit.
const READERS_PART: u64 = 16;

/// The sizes of the sync's queues, in blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pipeline {
    /// Blocks handed to peers ahead of the next one to read
    /// (`BLOCKS_AHEAD`).
    pub blocks_ahead: u64,
    /// Blocks of a chunk, at most (`CHUNK_BLOCKS`).
    pub chunk_blocks: u64,
    /// Peers used at once, at most (`WORKERS`).
    pub peers: u64,
    /// Blocks in each queue between stages, and in a prepare batch
    /// (`QUEUE_BLOCKS`).
    pub queue_blocks: u64,
    /// Blocks looked up together (`LOOKUP_BATCH`).
    pub lookup_batch: u64,
    /// Blocks looked up ahead of the writer (`LOOKUP_LEAD`).
    pub lookup_lead: u64,
}

impl Pipeline {
    /// Memory the sync's buffers take with every queue full of blocks of
    /// `block_bytes`.
    #[must_use]
    pub fn bytes(&self, block_bytes: u64) -> u64 {
        // Ahead of the reader, the chunk that runs past that, the chunk
        // being read, the queue, the block waiting to enter it, and the
        // batch being prepared.
        let decoded =
            self.blocks_ahead + 2 * self.chunk_blocks + self.queue_blocks + 1 + self.queue_blocks;
        // The prepared batch, its queue, the lookup batch, the looked up
        // queue, and one in the hands of the lookups and of the writer.
        let prepared = 2 * self.queue_blocks + self.lookup_batch + self.lookup_lead + 2;
        // Each peer also holds the bytes of the block it is receiving.
        let per_byte = decoded * DECODED + prepared * PREPARED + self.peers;

        per_byte.saturating_mul(block_bytes)
    }
}

/// How large everything is now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sizes {
    /// Serialized bytes of the largest block to expect in the queues, such
    /// as the largest seen lately.
    pub block_bytes: u64,
    /// Unspent coins.
    pub coins: u64,
    /// Addresses that hold a coin.
    pub balances: u64,
    /// Coins that change between two saves.
    pub coin_changes: u64,
    /// Rows of history saved.
    pub history_rows: u64,
    /// Addresses saved.
    pub addresses: u64,
    /// Rows of history, and new addresses, between two saves.
    pub rows_per_save: u64,
    /// Bytes the layers of the newest blocks take.
    pub layers: u64,
    /// Bytes the logs keep (`Logs::ram_bytes`).
    pub logs: u64,
    /// Bytes that only readers' old snapshots hold.
    pub pinned: u64,
}

/// A share of the limit for each part. Together they are at most the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shares {
    /// The sync's own buffers.
    pub sync: u64,
    /// The layers of the newest blocks.
    pub layers: u64,
    /// The day index and miners of the logs.
    pub logs: u64,
    /// Old files that readers hold. An older view is to be given up.
    pub readers: u64,
    /// The budget of the coins and balances, buffers included.
    pub coins: u64,
    /// The share of the history table.
    pub history: u64,
    /// The share of the address table.
    pub addresses: u64,
    /// The write buffers of history and addresses.
    pub buffers: u64,
    /// The sync's cache of known addresses.
    pub address_cache: u64,
    /// Left to the system, which caches the files in it.
    pub system: u64,
}

/// The limit does not hold what has to be in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "{limit} bytes of RAM are too few: {needed} are needed, {} more",
    .needed.saturating_sub(*.limit)
)]
pub struct TooLittle {
    /// The limit entered.
    pub limit: u64,
    /// The smallest limit that works for these sizes.
    pub needed: u64,
}

/// Shares `limit` bytes.
///
/// # Errors
///
/// Returns [`TooLittle`] if the sync's buffers and each part's minimum do
/// not fit.
pub fn split(limit: u64, pipeline: &Pipeline, sizes: &Sizes) -> Result<Shares, TooLittle> {
    let sync = pipeline.bytes(sizes.block_bytes);
    let coins = coins_minimum(sizes);
    let history = table_minimum::<History>(&Options::ids(), sizes.history_rows, sizes);
    let addresses = table_minimum::<AddrDict>(&Options::hashes(), sizes.addresses, sizes);
    let buffers = 2 * sizes.rows_per_save.clamp(1, BLOCK_CHANGES) * ROW_BYTES;

    let needed = [
        sync,
        sizes.layers,
        sizes.logs,
        coins,
        history,
        addresses,
        buffers,
    ]
    .iter()
    .fold(0_u64, |sum, &part| sum.saturating_add(part));
    let rest = limit
        .checked_sub(needed)
        .ok_or(TooLittle { limit, needed })?;

    let readers = sizes.pinned.min(limit / READERS_PART).min(rest);
    let [tables, writing, address_cache, system] = weighted(rest - readers, WEIGHTS);
    // Filters and cached rows spare reads of the coins and the addresses,
    // the larger table more of them. History has neither.
    let [coin_tables, address_tables] = weighted(
        tables,
        [
            sizes.coins.saturating_add(1),
            sizes.addresses.saturating_add(1),
        ],
    );
    let [coin_buffers, other_buffers] = weighted(writing, [1, 1]);

    Ok(Shares {
        sync,
        layers: sizes.layers,
        logs: sizes.logs,
        readers,
        coins: coins + coin_tables + coin_buffers,
        history,
        addresses: addresses + address_tables,
        buffers: buffers + other_buffers,
        address_cache,
        system,
    })
}

/// The coins and balances with a save beside a merge of all of them.
fn coins_minimum(sizes: &Sizes) -> u64 {
    let changes = usize::try_from(sizes.coin_changes).unwrap_or(usize::MAX);
    let rows = sizes.coin_changes.max(BLOCK_CHANGES);

    CoinStore::<CoinsOnDisk, BalancesOnDisk>::needs(sizes.coins, sizes.balances, changes)
        .min
        .saturating_add(CoinsOnDisk::needs(&Options::hashes(), rows).minimum)
        .saturating_add(BalancesOnDisk::needs(&Options::ids(), rows).minimum)
}

/// A table with a save beside a merge of all of it.
fn table_minimum<T: sorted::Table>(options: &Options, rows: u64, sizes: &Sizes) -> u64 {
    let saved = sizes.rows_per_save.max(BLOCK_CHANGES);

    Store::<T>::needs(options, rows)
        .minimum
        .saturating_add(Store::<T>::needs(options, saved).minimum)
}

/// `bytes` in parts of these weights, rounded down.
fn weighted<const N: usize>(bytes: u64, weights: [u64; N]) -> [u64; N] {
    let total: u128 = weights.iter().map(|&weight| u128::from(weight)).sum();

    weights.map(|weight| {
        let part = u128::from(bytes) * u128::from(weight) / total.max(1);
        u64::try_from(part).unwrap_or(u64::MAX)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    /// The queues of `ingest` today.
    const PIPELINE: Pipeline = Pipeline {
        blocks_ahead: 250,
        chunk_blocks: 16,
        peers: 50,
        queue_blocks: 64,
        lookup_batch: 8,
        lookup_lead: 24,
    };

    /// About what the chain holds at height 100,000.
    fn normal() -> Sizes {
        Sizes {
            block_bytes: 200_000,
            coins: 100_000,
            balances: 60_000,
            coin_changes: 500_000,
            history_rows: 1_500_000,
            addresses: 200_000,
            rows_per_save: 600_000,
            layers: 50 << 20,
            logs: 1 << 20,
            pinned: 10 << 20,
        }
    }

    /// A full chain with the largest blocks.
    fn large() -> Sizes {
        Sizes {
            block_bytes: 4_000_000,
            coins: 180_000_000,
            balances: 60_000_000,
            coin_changes: 2_000_000,
            history_rows: 3_000_000_000,
            addresses: 1_500_000_000,
            rows_per_save: 600_000,
            layers: 200 << 20,
            logs: 100 << 20,
            pinned: 100 * GB,
        }
    }

    fn total(shares: &Shares) -> u128 {
        [
            shares.sync,
            shares.layers,
            shares.logs,
            shares.readers,
            shares.coins,
            shares.history,
            shares.addresses,
            shares.buffers,
            shares.address_cache,
            shares.system,
        ]
        .iter()
        .map(|&share| u128::from(share))
        .sum()
    }

    fn needed(sizes: &Sizes) -> u64 {
        split(0, &PIPELINE, sizes).unwrap_err().needed
    }

    #[test]
    fn the_minimum_is_enough_and_one_byte_less_is_not() {
        for sizes in [Sizes::default(), normal(), large()] {
            let needed = needed(&sizes);

            let shares = split(needed, &PIPELINE, &sizes).unwrap();
            assert!(total(&shares) <= u128::from(needed));
            assert_eq!(
                (shares.readers, shares.address_cache, shares.system),
                (0, 0, 0)
            );
            assert_eq!(
                split(needed - 1, &PIPELINE, &sizes),
                Err(TooLittle {
                    limit: needed - 1,
                    needed
                })
            );
        }
    }

    #[test]
    fn shares_never_add_up_to_more_than_the_limit() {
        for sizes in [Sizes::default(), normal(), large()] {
            let needed = needed(&sizes);
            for extra in [1, 7, 1 << 20, GB, 64 * GB, u64::MAX - needed] {
                let limit = needed + extra;
                let shares = split(limit, &PIPELINE, &sizes).unwrap();

                assert!(total(&shares) <= u128::from(limit), "{limit}: {shares:?}");
                // Only rounding is left over.
                assert!(u128::from(limit) - total(&shares) < 16);
                assert!(shares.readers <= limit / READERS_PART);
                assert!(shares.readers <= sizes.pinned);
            }
        }
    }

    /// Readers are served from the rest only, so whatever they hold, the
    /// smallest limit that works stays the same.
    #[test]
    fn readers_never_make_the_limit_too_small() {
        let held = Sizes {
            pinned: u64::MAX,
            ..normal()
        };

        assert_eq!(needed(&held), needed(&normal()));
        let shares = split(64 * GB, &PIPELINE, &held).unwrap();
        assert_eq!(shares.readers, 4 * GB);
    }

    #[test]
    fn a_larger_limit_gives_no_part_less() {
        let sizes = normal();
        let needed = needed(&sizes);
        let less = split(needed + GB, &PIPELINE, &sizes).unwrap();
        let more = split(needed + 2 * GB, &PIPELINE, &sizes).unwrap();

        assert!(more.coins > less.coins);
        assert!(more.addresses > less.addresses);
        assert!(more.buffers > less.buffers);
        assert!(more.address_cache > less.address_cache);
        assert_eq!((more.sync, more.history), (less.sync, less.history));
    }

    #[test]
    fn the_sync_buffers_follow_the_queues_and_the_blocks() {
        assert_eq!(PIPELINE.bytes(0), 0);
        // 411 decoded, 162 prepared and 50 being received.
        assert_eq!(PIPELINE.bytes(1), 411 * DECODED + 162 * PREPARED + 50);
        // With the largest blocks, about the 6 GB `ingest` sets aside today.
        assert!((6 * GB..7 * GB).contains(&PIPELINE.bytes(4_000_000)));
    }

    #[test]
    fn the_coins_share_opens_the_coins() {
        let dir = tempfile::tempdir().unwrap();
        let sizes = Sizes::default();
        let shares = split(needed(&sizes), &PIPELINE, &sizes).unwrap();

        CoinStore::<CoinsOnDisk, BalancesOnDisk>::open(
            dir.path(),
            &coins::Section::empty(),
            shares.coins,
            0,
        )
        .unwrap();
    }
}
