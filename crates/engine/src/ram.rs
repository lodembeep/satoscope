//! Shares the RAM limit entered when the program starts among everything
//! that keeps memory, from how large each part is now. The sync works it out
//! again at each save, since the parts grow.
//!
//! The order: the process itself and the sync's own buffers, then what each
//! part cannot work without, saves and merges included, then the rest by
//! weight. Before the
//! weights, a part of the rest up to a cap is set aside for the old files
//! that readers' views hold, so readers never make the limit too small and
//! never pause the sync.
//!
//! # The sync's queues
//!
//! The stages of `ingest` form one line: download, reader, prepare, lookups,
//! writer. Each waits only for a block from the one before or for room in the
//! one after, and nothing waits on a stage further back, so one block in each
//! place cannot deadlock. The download must be let hand out at least the
//! block the reader needs next (`BLOCKS_AHEAD` of 0 hands out none), and
//! `QUEUE_BLOCKS` and `LOOKUP_BATCH` must be at least 1. That is
//! [`SYNC_FLOOR`], with every block of the largest size. Above it each queue
//! has a budget in bytes ([`Queues`]), which grows with the limit up to what
//! today's queue lengths can hold. `ingest` keeps to them, and so to the
//! limit whatever the blocks' sizes, if:
//!
//! - a queue takes a block while it fits its budget, and always one when it
//!   is empty,
//! - a block on its way counts at the size of the recent ones, and at its
//!   own size once the peer says it, before it is read; one that does not
//!   fit is not read, unless the reader needs it next,
//! - a chunk is cut to what [`Queues::ahead`] has room for, down to one
//!   block,
//! - [`Queues::downloaded`] counts the batch prepare holds while its queue
//!   refills, so the queue itself gets half of it.
//!
//! When `ingest` feeds the engine, this split is the one that leads: the
//! queues, the download and the address cache take their sizes from it.
//! `ingest`'s own split (issue #60) only decides which limits are refused and
//! how many transactions go in a save.
//!
//! # Assumptions
//!
//! - A decoded block takes [`DECODED`] times its serialized size, and one
//!   prepared for the writer [`PREPARED`] times. Ordinary blocks, not ones
//!   built to be as large in memory as they can.
//! - A save of a table runs beside a merge of all of it.
//! - The history, address and spends rows that wait for a save take [`ROW_BYTES`]
//!   each, and each buffer has room for one block of the largest size, twice.
//! - The process with nothing queued and nothing cached takes [`PROCESS`].
//!   The sockets' buffers and the few blocks of a file in use are not
//!   counted.
//! - The peak of a whole sync into the engine is still to be measured at
//!   the smallest limit.

use codec::records::edges::MAX_EDGE_PAIRS;
use coins::{BalancesOnDisk, CoinStore, CoinsOnDisk};
use sorted::{AddrDict, History, Options, Store};

use crate::tables::Spends;

/// Bytes of memory per serialized byte of a decoded block, at most.
/// Measured on 2026-12-23 (`ingest`, `tests/memory_use.rs`, each shape in a
/// fresh process): 1.94 to 2.12 for transactions of 215 to 811 bytes, 3.12
/// for the smallest valid ones, 3.73 in the review's run, and up to 4.64
/// for blocks made only of transactions of 61 to 64 bytes, which only a
/// lying peer would send.
pub const DECODED: u64 = 5;

/// Bytes of memory per serialized byte of a block prepared for the writer,
/// at most. Measured as [`DECODED`]: 1.06 to 2.12 for transactions of 215
/// to 811 bytes, 4.21 for the smallest valid ones, 5.59 in the review's run.
pub const PREPARED: u64 = 6;

/// Bytes a change takes in the history and address write buffers.
pub const ROW_BYTES: u64 = 64;

/// The largest serialized block the protocol allows.
pub const MAX_BLOCK: u64 = 4_000_000;

/// The most outputs and inputs a block can hold: it weighs at most
/// 4,000,000, and none weighs less than 36.
const BLOCK_CHANGES: u64 = 4_000_000 / 36;

/// Bytes `ingest` takes for each header of the chain: the header, and its
/// hash in the list it follows, in the list of blocks it lacks and, with
/// several peers, in the download's own.
const HEADER_BYTES: u64 = 80 + 3 * 32;

/// The process with nothing queued and nothing cached, program and thread
/// stacks included: 35 MB measured, with room.
pub const PROCESS: u64 = 64_000_000;

/// Bytes a link takes while a slice of a day's links is counted and
/// written.
pub const LINK_BYTES: u64 = 96;

/// The smallest slice a day's links are written in, 20 MB. It holds more
/// than the links of the largest transaction that is counted
/// (`MAX_EDGE_PAIRS`). Each slice is one pass over the day's blocks, so a
/// smaller one makes a busy day take seconds longer to write.
pub const DAY_SLICE_MIN: u64 = 20_000_000;
const _: () = assert!(DAY_SLICE_MIN >= MAX_EDGE_PAIRS as u64 * LINK_BYTES);

/// The most of the limit a slice of a day's links takes: a fiftieth.
const DAY_SLICE_PART: u64 = 50;

/// The least the sync's buffers can be: a largest block in each place. Six
/// decoded (the next download, a helper's copy of it, the chunk being read,
/// the reader's hand, the block queue and the prepare batch), four prepared
/// (their queue, the lookup batch, the looked up queue and the writer), and
/// the bytes two peers are receiving.
pub const SYNC_FLOOR: u64 = (6 * DECODED + 4 * PREPARED + 2) * MAX_BLOCK;

/// The most each queue can use, from the lengths in `ingest`: 250 blocks
/// handed out ahead with chunks of up to 16 for a helper and the reader,
/// and 100 blocks being received; `QUEUE_BLOCKS` 64 twice;
/// `LOOKUP_BATCH` 8; `LOOKUP_LEAD` 24.
pub const CEILING: Queues = Queues {
    ahead: ((250 + 2 * 16) * DECODED + 100) * MAX_BLOCK,
    downloaded: 2 * 64 * DECODED * MAX_BLOCK,
    prepared: (64 + 8) * PREPARED * MAX_BLOCK,
    looked_up: 24 * PREPARED * MAX_BLOCK,
};

/// How the rest is shared: the sync's queues, table filters and row cache,
/// write buffers, address cache, and what is left to the system's file cache.
/// The queues' part stops at [`CEILING`].
const WEIGHTS: [u64; 5] = [3, 4, 3, 3, 2];

/// Readers' old files take at most this part of the limit.
const READERS_PART: u64 = 16;

/// Bytes of memory the sync may queue beyond [`SYNC_FLOOR`], by queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Queues {
    /// Every block the download holds, on its way or waiting for the reader.
    pub ahead: u64,
    /// The blocks between the reader and prepare.
    pub downloaded: u64,
    /// The prepared blocks up to the lookups' batch.
    pub prepared: u64,
    /// The blocks looked up ahead of the writer.
    pub looked_up: u64,
}

impl Queues {
    /// All of them together.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.ahead + self.downloaded + self.prepared + self.looked_up
    }

    /// `bytes` among the queues, in the proportions of [`CEILING`].
    fn of(bytes: u64) -> Self {
        let [ahead, downloaded, prepared, looked_up] = weighted(
            bytes,
            [
                CEILING.ahead,
                CEILING.downloaded,
                CEILING.prepared,
                CEILING.looked_up,
            ],
        );

        Self {
            ahead,
            downloaded,
            prepared,
            looked_up,
        }
    }
}

/// How large everything is now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Sizes {
    /// Block headers on the chain the sync follows, about 930,000 on mainnet
    /// today. Not the blocks indexed: `ingest` keeps the hash of every
    /// header, also when the sync stops far below the tip.
    pub chain_blocks: u64,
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
    /// Spent coins saved.
    pub spends: u64,
    /// Rows of history, new addresses and spent coins between two saves.
    pub rows_per_save: u64,
    /// Bytes the layers of the newest blocks take.
    pub layers: u64,
    /// Bytes the logs keep (`Logs::ram_bytes`).
    pub logs: u64,
    /// The smallest share the history table's files run in as they are now,
    /// with the merges of them under way and the merge that is due
    /// (`Store::minimum_bytes`). Files that wait for merges take more than
    /// their rows would as one.
    pub history_held: u64,
    /// The same for the address table.
    pub addresses_held: u64,
    /// The same for the spends table.
    pub spends_held: u64,
}

/// A share of the limit for each part. Together they are at most the limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shares {
    /// The process and the sync's own memory: [`PROCESS`], [`SYNC_FLOOR`],
    /// what the sync keeps of each header, and the queues.
    pub sync: u64,
    /// What each queue of the sync may hold beyond the floor.
    pub queues: Queues,
    /// The layers of the newest blocks.
    pub layers: u64,
    /// The day index and miners of the logs, and the open day.
    pub logs: u64,
    /// One slice of a day's links while the day is written
    /// (`Days::set_slice_bytes`).
    pub day_slice: u64,
    /// Old files that readers' views hold: the views cap, a quarter each for
    /// coins, history, addresses and spends (`set_views_bytes`).
    pub readers: u64,
    /// The budget of the coins and balances, buffers included.
    pub coins: u64,
    /// The share of the history table.
    pub history: u64,
    /// The share of the address table.
    pub addresses: u64,
    /// The share of the spends table: what it cannot work without, since it
    /// has no filters.
    pub spends: u64,
    /// The write buffers of history, addresses and spent coins.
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
pub fn split(limit: u64, sizes: &Sizes) -> Result<Shares, TooLittle> {
    let coins = coins_minimum(sizes);
    let history = table_minimum::<History>(
        &Options::history(),
        sizes.history_rows,
        sizes.history_held,
        sizes,
    );
    let addresses = table_minimum::<AddrDict>(
        &Options::hashes(),
        sizes.addresses,
        sizes.addresses_held,
        sizes,
    );
    let spends = table_minimum::<Spends>(&Options::ids(), sizes.spends, sizes.spends_held, sizes);
    let buffers = 2 * sizes.rows_per_save.clamp(1, BLOCK_CHANGES) * ROW_BYTES;

    let headers = sizes.chain_blocks.saturating_mul(HEADER_BYTES);
    let sync = (PROCESS + SYNC_FLOOR).saturating_add(headers);

    let needed = [
        sync,
        sizes.layers,
        sizes.logs,
        DAY_SLICE_MIN,
        coins,
        history,
        addresses,
        spends,
        buffers,
    ]
    .iter()
    .fold(0_u64, |sum, &part| sum.saturating_add(part));
    let rest = limit
        .checked_sub(needed)
        .ok_or(TooLittle { limit, needed })?;

    let readers = (limit / READERS_PART).min(rest);
    let day_more = (limit / DAY_SLICE_PART)
        .saturating_sub(DAY_SLICE_MIN)
        .min(rest - readers);
    let pool = rest - readers - day_more;
    let [for_blocks, ..] = weighted(pool, WEIGHTS);
    let queues = Queues::of(for_blocks.min(CEILING.total()));
    let [_, others @ ..] = WEIGHTS;
    let [tables, writing, address_cache, system] = weighted(pool - queues.total(), others);
    // Filters and cached rows spare reads of the coins and the addresses,
    // the larger table more of them. History has filters only, over its
    // addresses, so it weighs as the address table does.
    let [coin_tables, address_tables, history_tables] = weighted(
        tables,
        [
            sizes.coins.saturating_add(1),
            sizes.addresses.saturating_add(1),
            sizes.addresses.saturating_add(1),
        ],
    );
    let [coin_buffers, other_buffers] = weighted(writing, [1, 1]);

    Ok(Shares {
        sync: sync + queues.total(),
        queues,
        layers: sizes.layers,
        logs: sizes.logs,
        day_slice: DAY_SLICE_MIN + day_more,
        readers,
        coins: coins + coin_tables + coin_buffers,
        history: history + history_tables,
        addresses: addresses + address_tables,
        spends,
        buffers: buffers + other_buffers,
        address_cache,
        system,
    })
}

/// The coins and balances with a save beside a merge of all of them.
pub(crate) fn coins_minimum(sizes: &Sizes) -> u64 {
    let changes = usize::try_from(sizes.coin_changes).unwrap_or(usize::MAX);
    let rows = sizes.coin_changes.max(BLOCK_CHANGES);

    CoinStore::<CoinsOnDisk, BalancesOnDisk>::needs(sizes.coins, sizes.balances, changes)
        .min
        .saturating_add(CoinsOnDisk::needs(&Options::hashes(), rows).minimum)
        .saturating_add(BalancesOnDisk::needs(&Options::ids(), rows).minimum)
}

/// A table with a save beside a merge of all of it, or beside what its files
/// hold now, if that is more.
fn table_minimum<T: sorted::Table>(options: &Options, rows: u64, held: u64, sizes: &Sizes) -> u64 {
    let saved = sizes.rows_per_save.max(BLOCK_CHANGES);

    Store::<T>::needs(options, rows)
        .minimum
        .max(held)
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

    /// About what the chain holds at height 100,000.
    fn normal() -> Sizes {
        Sizes {
            chain_blocks: 930_000,
            coins: 100_000,
            balances: 60_000,
            coin_changes: 500_000,
            history_rows: 1_500_000,
            addresses: 200_000,
            spends: 500_000,
            rows_per_save: 600_000,
            layers: 50 << 20,
            logs: 1 << 20,
            history_held: 0,
            addresses_held: 0,
            spends_held: 0,
        }
    }

    /// A full chain with the largest blocks.
    fn large() -> Sizes {
        Sizes {
            chain_blocks: 940_000,
            coins: 180_000_000,
            balances: 60_000_000,
            coin_changes: 2_000_000,
            history_rows: 3_000_000_000,
            addresses: 1_500_000_000,
            spends: 3_700_000_000,
            rows_per_save: 600_000,
            layers: 200 << 20,
            logs: 100 << 20,
            history_held: 0,
            addresses_held: 0,
            spends_held: 0,
        }
    }

    fn total(shares: &Shares) -> u128 {
        [
            shares.sync,
            shares.layers,
            shares.logs,
            shares.day_slice,
            shares.readers,
            shares.coins,
            shares.history,
            shares.addresses,
            shares.spends,
            shares.buffers,
            shares.address_cache,
            shares.system,
        ]
        .iter()
        .map(|&share| u128::from(share))
        .sum()
    }

    fn needed(sizes: &Sizes) -> u64 {
        split(0, sizes).unwrap_err().needed
    }

    #[test]
    fn the_minimum_is_enough_and_one_byte_less_is_not() {
        for sizes in [Sizes::default(), normal(), large()] {
            let needed = needed(&sizes);

            let shares = split(needed, &sizes).unwrap();
            assert!(total(&shares) <= u128::from(needed));
            assert_eq!(
                (shares.readers, shares.address_cache, shares.system),
                (0, 0, 0)
            );
            assert_eq!(
                split(needed - 1, &sizes),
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
                let shares = split(limit, &sizes).unwrap();

                assert!(total(&shares) <= u128::from(limit), "{limit}: {shares:?}");
                // Only rounding is left over.
                assert!(u128::from(limit) - total(&shares) < 16);
                assert!(shares.readers <= limit / READERS_PART);
                assert!(shares.day_slice >= DAY_SLICE_MIN);
                assert!(shares.day_slice <= DAY_SLICE_MIN.max(limit / DAY_SLICE_PART));
                assert_eq!(
                    shares.sync,
                    PROCESS
                        + SYNC_FLOOR
                        + HEADER_BYTES * sizes.chain_blocks
                        + shares.queues.total()
                );
                assert!(shares.queues.total() <= CEILING.total());
            }
        }
    }

    /// Readers are served from the rest only, so they never raise the
    /// smallest limit that works.
    #[test]
    fn readers_get_a_part_of_the_rest_up_to_a_cap() {
        let sizes = normal();
        let needed = needed(&sizes);

        assert_eq!(split(needed, &sizes).unwrap().readers, 0);
        assert_eq!(split(64 * GB, &sizes).unwrap().readers, 4 * GB);
    }

    #[test]
    fn a_larger_limit_gives_no_part_less() {
        let sizes = normal();
        let needed = needed(&sizes);
        let less = split(needed + GB, &sizes).unwrap();
        let more = split(needed + 2 * GB, &sizes).unwrap();

        assert!(more.coins > less.coins);
        assert!(more.addresses > less.addresses);
        assert!(more.buffers > less.buffers);
        assert!(more.history > less.history);
        assert!(more.address_cache > less.address_cache);
        assert!(more.queues.ahead > less.queues.ahead);
        assert!(more.queues.looked_up > less.queues.looked_up);
    }

    #[test]
    fn the_queues_grow_from_nothing_to_todays_lengths() {
        let sizes = normal();
        let needed = needed(&sizes);
        let least = split(needed, &sizes).unwrap();
        assert_eq!(
            (least.sync, least.queues),
            (
                PROCESS + SYNC_FLOOR + HEADER_BYTES * sizes.chain_blocks,
                Queues::default()
            )
        );
        assert_eq!(SYNC_FLOOR, 224_000_000);

        let most = split(needed + 1000 * GB, &sizes).unwrap();
        assert_eq!(most.queues, CEILING);
        assert!((10 * GB..12 * GB).contains(&most.sync));
    }

    #[test]
    fn the_coins_share_opens_the_coins() {
        let dir = tempfile::tempdir().unwrap();
        let sizes = Sizes::default();
        let shares = split(needed(&sizes), &sizes).unwrap();

        CoinStore::<CoinsOnDisk, BalancesOnDisk>::open(
            dir.path(),
            &coins::Section::empty(),
            shares.coins,
            0,
        )
        .unwrap();
    }
}
