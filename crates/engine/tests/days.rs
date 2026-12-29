//! The days, miner tags and links of random chains, through reorgs, saves
//! and crashes, against what the chains should give.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::thread;

use bitcoin::Block;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::edges::pairs;
use codec::records::links::{LinksEntry, LinksKey, LinksValue};
use codec::records::rollups::RollupMark;
use engine::days::{Day, Days, Level, bucket, edge_rows, edges, rows as bucket_in_passes};
use engine::{Engine, Reader};
use logs::{DayLinks, Logs, Snapshot};
use testkit::chain::{Expected, Step, generate};

/// Appends block `height` of the chain and lets the days follow.
fn append(logs: &mut Logs, days: &mut Days, expected: &Expected, height: usize) {
    let block = &expected.blocks[height];
    let first = block.first_addr_id as usize;
    let next = expected
        .blocks
        .get(height + 1)
        .map_or(expected.addresses.len(), |next| next.first_addr_id as usize);
    logs.append(logs::Block {
        hash: block.hash,
        header_time: block.header_time,
        bits: 0x207f_ffff,
        links: &block.links,
        sources: &expected.block_coins[height].sources,
        new_addresses: &expected.addresses[first..next],
        created: &[],
        spent: &[],
    })
    .unwrap();
    days.follow(logs, block.header_time, &block.links).unwrap();
}

fn save(logs: &mut Logs) {
    let commit = logs.start_commit().unwrap();
    let done = commit.run(&[]).unwrap();
    logs.finish_commit(done).unwrap();
}

/// The logs as after a crash: what was not saved is gone.
fn reopen(dir: &Path, logs: Logs, days: Days) -> (Logs, Days) {
    // A day being written holds the folder until its thread is done.
    drop(days);
    drop(logs);
    let mut logs = Logs::open(dir).unwrap();
    let days = Days::open(&mut logs).unwrap();

    (logs, days)
}

/// Links by (day, from, to), and big transactions as (day, height, tx).
type Written = (BTreeMap<(u32, u32, u32), u32>, BTreeSet<(u32, u32, u32)>);

/// The links written.
fn written_links(logs: &Snapshot) -> Written {
    let mut counts = BTreeMap::new();
    let mut big = BTreeSet::new();
    for record in logs.days(Day(0)..Day(u32::MAX)) {
        let day = record.unwrap().day;
        for part in logs.day_links(day) {
            match part.unwrap() {
                DayLinks::Edges(edges) => {
                    for (from, to, count) in edges {
                        // Each link is in one slice only.
                        assert_eq!(counts.insert((day.0, from.0, to.0), count), None);
                    }
                }
                DayLinks::Big(list) => {
                    for (height, tx) in list {
                        assert!(big.insert((day.0, height.0, tx.0)));
                    }
                }
            }
        }
    }

    (counts, big)
}

/// The most slices the links of a written day are in.
fn most_slices(logs: &Snapshot) -> usize {
    logs.days(Day(0)..Day(u32::MAX))
        .map(|record| logs.day_links(record.unwrap().day).count())
        .max()
        .unwrap_or(0)
}

/// Panics unless the days written are those the chain has closed, with its
/// counts, miners and links.
fn check(logs: &Snapshot, expected: &Expected) {
    let closed = expected.closed();
    assert_eq!(logs.rollup_mark().map(|mark| mark.height.0), closed);

    let mut rows = BTreeMap::new();
    for record in logs.days(Day(0)..Day(u32::MAX)) {
        let record = record.unwrap();
        for (addr_id, row) in record.rows {
            let counts = (row.as_input, row.as_output);
            assert_eq!(rows.insert((record.day.0, addr_id.0), counts), None);
        }
    }
    assert_eq!(
        rows,
        closed.map_or_else(BTreeMap::new, |h| expected.rollups(h))
    );

    let addresses = u32::try_from(expected.addresses.len()).unwrap();
    let miners: BTreeSet<u32> = (0..addresses)
        .filter(|&addr_id| logs.is_miner(AddrId(addr_id)))
        .collect();
    assert_eq!(
        miners,
        closed.map_or_else(BTreeSet::new, |h| expected.miners(h))
    );

    let wanted = closed.map_or_else(Default::default, |h| expected.edges(h));
    assert_eq!(written_links(logs), (wanted.counts, wanted.big));
}

/// Panics unless every bucket answers as the chain.
/// Bytes given to the passes over a bucket, from room for one id.
const ROOMS: [u64; 5] = [0, 24, 72, 168, 1_000];

/// The same for the links, of which a bucket has far more: in room for one,
/// a year of them is read thousands of times.
const LINK_ROOMS: [u64; 2] = [1_000, 10_000];

fn check_buckets(logs: &Snapshot, expected: &Expected) {
    let mark = expected.closed().unwrap() as usize;
    let rows = expected.rollups(u32::try_from(mark).unwrap());
    let links = expected.edges(u32::try_from(mark).unwrap());
    // The day of the block that ended the last one written.
    let horizon = expected.blocks[mark + 1].day;
    let first = expected.blocks[0].day;
    let last = expected.blocks.last().unwrap().day;

    for level in [Level::Day, Level::Week, Level::Month, Level::Year] {
        for day in (first - 2..=last + 2).map(Day) {
            let (start, next) = (level.start(day), level.next(day));
            // The passes are tried once for each bucket: in little room
            // they read its days again and again.
            let once = day == start || day.0 == first - 2;
            let (rooms, link_rooms): (&[u64], &[u64]) = if once {
                (&ROOMS, &LINK_ROOMS)
            } else {
                (&[], &[])
            };

            let mut sums = BTreeMap::<u32, (u32, u32)>::new();
            for (&(_, addr_id), &(as_input, as_output)) in rows.range((start.0, 0)..(next.0, 0)) {
                let sum = sums.entry(addr_id).or_default();
                sum.0 += as_input;
                sum.1 += as_output;
            }

            let got = bucket(logs, level, day).unwrap();
            assert_eq!((got.start, got.next), (start, next));
            let got_rows: Vec<_> = got
                .rows
                .iter()
                .map(|&(id, row)| (id.0, (row.as_input, row.as_output)))
                .collect();
            assert_eq!(
                got_rows,
                sums.into_iter().collect::<Vec<_>>(),
                "{level:?} {day:?}"
            );
            assert_eq!(got.complete, next.0 - 1 < horizon, "{level:?} {day:?}");
            for &room in rooms {
                let found = bucket_in_passes(logs, level, day, room).unwrap();
                let found: Vec<_> = found.map(Result::unwrap).collect();
                assert_eq!(found, got.rows, "{level:?} {day:?}, room {room}");
            }

            let mut sums = BTreeMap::<(u32, u32), u32>::new();
            for (&(_, from, to), &count) in links.counts.range((start.0, 0, 0)..(next.0, 0, 0)) {
                *sums.entry((from, to)).or_default() += count;
            }
            for &(_, height, tx_index) in links.big.range((start.0, 0, 0)..(next.0, 0, 0)) {
                let key = LinksKey {
                    height: Height(height),
                    tx_index: TxIndex(tx_index),
                };
                let row = &expected.blocks[height as usize].links[tx_index as usize];
                for (from, to) in pairs(&key, row) {
                    *sums.entry((from.0, to.0)).or_default() += 1;
                }
            }

            let got = edges(logs, level, day).unwrap();
            assert_eq!((got.start, got.next), (start, next));
            let got_rows: Vec<_> = got
                .rows
                .iter()
                .map(|&((from, to), count)| ((from.0, to.0), count))
                .collect();
            let wanted: Vec<_> = sums.into_iter().collect();
            assert_eq!(got_rows, wanted, "{level:?} {day:?}");
            assert_eq!(got.complete, next.0 - 1 < horizon, "{level:?} {day:?}");
            for &room in link_rooms {
                let found = edge_rows(logs, level, day, room).unwrap();
                let found: Vec<_> = found.map(Result::unwrap).collect();
                assert_eq!(found, got.rows, "{level:?} {day:?}, room {room}");
            }
        }
    }
}

/// The chain of `seed`, appended, saved, reorganized and checked. Says how
/// many blocks had a time before their day, how many days had no block, and
/// the most slices a day was written in.
fn days_of_a_random_chain(seed: u64) -> (usize, usize, usize) {
    let dir = tempfile::tempdir().unwrap();
    let mut logs = Logs::create(dir.path()).unwrap();
    let mut days = Days::open(&mut logs).unwrap();
    // Slices of a few links for one seed.
    if seed == 1 {
        days.set_slice_bytes(96 * 4);
    }
    let mut chain: Vec<Block> = Vec::new();
    let steps = generate(seed).0;
    let mut steps = steps.into_iter().peekable();
    // Saves of every block for one seed, of many for another.
    let every = [1, 7, 90][usize::try_from(seed).unwrap()];
    let mut reopens = 0;

    while let Some(step) = steps.next() {
        match step {
            Step::Block(block) => {
                // The blocks up to the next reorg, worked out at once.
                let from = chain.len();
                chain.push(block);
                while let Some(Step::Block(_)) = steps.peek() {
                    let Some(Step::Block(block)) = steps.next() else {
                        unreachable!();
                    };
                    chain.push(block);
                }
                let expected = Expected::of(&chain);
                let mut height = from;
                let mut saved = from;
                while height < chain.len() {
                    append(&mut logs, &mut days, &expected, height);
                    height += 1;
                    if height.is_multiple_of(every) {
                        save(&mut logs);
                        saved = height;
                    }
                    if height.is_multiple_of(61) && reopens < height {
                        reopens = height;
                        (logs, days) = reopen(dir.path(), logs, days);
                        if seed == 1 {
                            days.set_slice_bytes(96 * 4);
                        }
                        // A save before these blocks may have held
                        // fewer of them.
                        height = logs.blocks() as usize;
                        assert!(height >= saved.min(from));
                    }
                }
                days.finish(&mut logs).unwrap();
                check(&logs, &expected);
            }
            Step::Reorg(depth) => {
                chain.truncate(chain.len() - depth);
                logs.cut_to(Height(u32::try_from(chain.len() - 1).unwrap()), &[])
                    .unwrap();
            }
            Step::Refused(depth) => {
                let keep = u32::try_from(chain.len() - depth - 1).unwrap();
                assert!(logs.cut_to(Height(keep), &[]).is_err());
            }
        }
        // A reorg leaves the logs saved, the blocks before it too.
        save(&mut logs);
    }

    let expected = Expected::of(&chain);
    days.finish(&mut logs).unwrap();
    save(&mut logs);
    check(&logs, &expected);
    thread::scope(|scope| {
        scope.spawn(|| check_buckets(&logs, &expected));
        // What a reader in this process sees is what is saved.
        check_buckets(&logs.snapshot(), &expected);
    });

    let late_blocks = expected
        .blocks
        .iter()
        .filter(|block| block.header_time / 86_400 < block.day)
        .count();
    let empty_days = expected
        .blocks
        .windows(2)
        .filter(|pair| pair[1].day > pair[0].day + 1)
        .count();

    (late_blocks, empty_days, most_slices(&logs))
}

#[test]
fn days_and_miners_stay_right_through_reorgs_saves_and_reopening() {
    // Side by side: each takes a while, and they share nothing.
    let seeds = thread::scope(|scope| {
        [0, 1, 2]
            .map(|seed| scope.spawn(move || days_of_a_random_chain(seed)))
            .map(|chain| chain.join().unwrap())
    });

    let late_blocks: usize = seeds.iter().map(|&(late, _, _)| late).sum();
    let empty_days: usize = seeds.iter().map(|&(_, empty, _)| empty).sum();
    let slices = seeds.iter().map(|&(_, _, slices)| slices).max().unwrap();
    assert!(late_blocks > 0, "no block with a time before its day");
    assert!(empty_days > 0, "no day without a block");
    assert!(slices > 2, "no day in several slices");
}

fn row(inputs: &[u32], outputs: &[u32]) -> LinksValue {
    let side = |ids: &[u32]| {
        ids.iter()
            .map(|&id| LinksEntry {
                addr_id: AddrId(id),
                amount: 50,
            })
            .collect()
    };

    LinksValue {
        inputs: side(inputs),
        outputs: side(outputs),
    }
}

/// Appends a block of `day` whose coinbase pays `addr_id`, which is new if
/// it is the next one.
fn mine(logs: &mut Logs, days: &mut Days, day: u32, addr_id: u32) {
    let height = logs.blocks();
    let mut hash = [0; 32];
    hash[..4].copy_from_slice(&height.to_be_bytes());
    hash[4..8].copy_from_slice(&addr_id.to_be_bytes());
    let coinbase = row(&[], &[addr_id]);
    let new: &[[u8; 32]] = if addr_id == logs.addresses() {
        &[hash]
    } else {
        &[]
    };
    logs.append(logs::Block {
        hash,
        header_time: day * 86_400,
        bits: 0x207f_ffff,
        links: std::slice::from_ref(&coinbase),
        sources: &[Vec::new()],
        new_addresses: new,
        created: &[],
        spent: &[],
    })
    .unwrap();
    days.follow(logs, day * 86_400, &[coinbase]).unwrap();
}

/// What day `day` counts: each address and its coinbase outputs.
fn outputs(logs: &Snapshot, day: u32) -> Vec<(u32, u32)> {
    let record = logs.day(Day(day)).unwrap().unwrap();

    record
        .rows
        .iter()
        .map(|&(addr_id, row)| (addr_id.0, row.as_output))
        .collect()
}

#[test]
fn a_day_written_and_not_saved_is_counted_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut logs = Logs::create(dir.path()).unwrap();
    let mut days = Days::open(&mut logs).unwrap();
    for _ in 0..30 {
        mine(&mut logs, &mut days, 10, 0);
    }
    for _ in 0..100 {
        mine(&mut logs, &mut days, 11, 0);
    }
    save(&mut logs);
    // The last block of day 10 has 100 blocks above it, not yet 101.
    assert_eq!(logs.rollup_mark(), None);
    mine(&mut logs, &mut days, 11, 0);
    days.finish(&mut logs).unwrap();
    assert_eq!(logs.rollup_mark().unwrap().height, Height(29));

    let (mut logs, mut days) = reopen(dir.path(), logs, days);
    assert_eq!(logs.rollup_mark(), None);
    assert!(!logs.is_miner(AddrId(0)));
    mine(&mut logs, &mut days, 11, 0);
    days.finish(&mut logs).unwrap();
    assert_eq!(logs.rollup_mark().unwrap().height, Height(29));
    assert_eq!(outputs(&logs, 10), [(0, 30)]);
    assert!(logs.is_miner(AddrId(0)));
    assert!(days.ram_bytes() > 0);
}

#[test]
fn a_counted_block_that_reorgs_take_away_is_not_counted() {
    let dir = tempfile::tempdir().unwrap();
    let mut logs = Logs::create(dir.path()).unwrap();
    let mut days = Days::open(&mut logs).unwrap();
    // Blocks 0 to 149 are counted, and nothing is written yet.
    for _ in 0..250 {
        mine(&mut logs, &mut days, 10, 0);
    }
    // Two reorgs with no block between them take counted blocks away.
    logs.cut_to(Height(149), &[]).unwrap();
    logs.cut_to(Height(49), &[]).unwrap();
    for _ in 0..150 {
        mine(&mut logs, &mut days, 10, 1);
    }
    for _ in 0..101 {
        mine(&mut logs, &mut days, 11, 1);
    }
    days.finish(&mut logs).unwrap();

    assert_eq!(outputs(&logs, 10), [(0, 50), (1, 150)]);
}

#[test]
fn a_big_transaction_is_listed_and_its_links_read_from_its_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut logs = Logs::create(dir.path()).unwrap();
    let inputs: Vec<u32> = (0..101).collect();
    let outputs: Vec<u32> = (101..201).collect();
    let blocks = [
        row(&[], &[0]),
        // 10,100 links, more than are counted.
        row(&inputs, &outputs),
        row(&[1, 2], &[2, 3]),
    ];
    // The first block is of day 10, the 102 after it of day 11.
    for height in 0..103_u32 {
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&height.to_be_bytes());
        let (day, links) = if height == 0 {
            (10, &blocks[..])
        } else {
            (11, &blocks[..1])
        };
        logs.append(logs::Block {
            hash,
            header_time: day * 86_400,
            bits: 0x207f_ffff,
            links,
            sources: &vec![Vec::new(); links.len()],
            new_addresses: &[],
            created: &[],
            spent: &[],
        })
        .unwrap();
    }
    // The days of blocks that are there already are written from the open.
    Days::open(&mut logs).unwrap().finish(&mut logs).unwrap();
    assert_eq!(
        logs.rollup_mark(),
        Some(RollupMark {
            day: Day(10),
            height: Height(0)
        })
    );

    let (counts, big) = written_links(&logs);
    assert_eq!(
        counts.into_iter().collect::<Vec<_>>(),
        [((10, 1, 2), 1), ((10, 1, 3), 1), ((10, 2, 3), 1)]
    );
    assert_eq!(big, BTreeSet::from([(10, 0, 1)]));

    let got = edges(&logs, Level::Day, Day(10)).unwrap();
    assert!(got.complete);
    // The big one's links, and 2 to 3, which it does not make: it makes
    // none from 2 to itself or from 1 to 2 and 3, which are inputs.
    assert_eq!(got.rows.len(), 101 * 100 + 3);
    assert_eq!(got.rows.iter().map(|row| row.1).sum::<u32>(), 10_103);
}

/// A row from the addresses in to the addresses out.
fn spend(inputs: std::ops::Range<u32>, outputs: std::ops::Range<u32>) -> LinksValue {
    let side = |ids: std::ops::Range<u32>| {
        ids.map(|id| LinksEntry {
            addr_id: AddrId(id),
            amount: 1,
        })
        .collect()
    };

    LinksValue {
        inputs: side(inputs),
        outputs: side(outputs),
    }
}

/// The smallest RAM limit a reader of `dir` opens with.
fn smallest_reader(dir: &Path) -> u64 {
    let (mut refused, mut opens) = (0, 1 << 30);
    while opens - refused > 1 {
        let middle = u64::midpoint(refused, opens);
        if Reader::open(dir, middle).is_ok() {
            opens = middle;
        } else {
            refused = middle;
        }
    }

    opens
}

#[test]
fn links_written_with_a_large_limit_are_read_with_the_smallest() {
    // Seven transactions of as many links as are counted, more than one
    // frame holds, and one with too many to count, whose links the first
    // of the seven made too. The first is made again the next day.
    let counted: Vec<_> = (0..7)
        .map(|tx| spend(tx * 101..tx * 101 + 100, 1_000..1_100))
        .collect();
    let big = spend(0..101, 1_000..1_100);
    let coinbase = spend(0..0, 0..1);
    let mut first_day = vec![coinbase.clone()];
    first_day.extend(counted.clone());
    first_day.push(big);
    // Every address is paid enough to spend from.
    let mut funds = spend(0..0, 0..1_100);
    funds.outputs.iter_mut().for_each(|out| out.amount = 10);
    let mut blocks = vec![
        (1, vec![funds]),
        (1, first_day),
        (2, vec![coinbase.clone(), counted[0].clone()]),
    ];
    // Far enough past them that both days are closed for good.
    blocks.extend((0..102).map(|_| (3, vec![coinbase.clone()])));

    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
    let new: Vec<[u8; 32]> = (0..1_100_u32)
        .map(|id| {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&id.to_be_bytes());
            hash
        })
        .collect();
    let mut wanted = BTreeMap::new();
    for (height, (day, links)) in (0_u32..).zip(&blocks) {
        for (tx_index, row) in (0..).zip(links) {
            let key = LinksKey {
                height: Height(height),
                tx_index: TxIndex(tx_index),
            };
            for (from, to) in pairs(&key, row) {
                *wanted.entry((from.0, to.0)).or_insert(0) += 1;
            }
        }
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&height.to_be_bytes());
        engine
            .append(engine::Block {
                hash,
                header_time: day * 86_400,
                bits: 0,
                links,
                sources: &vec![Vec::new(); links.len()],
                new_addresses: if height == 0 { &new } else { &[] },
                created: &[],
                spent: &[],
            })
            .unwrap();
    }
    engine.finish_days().unwrap();
    engine.save().unwrap();
    // In the first frame of its day, in the big one and in the next day.
    assert_eq!(wanted[&(0, 1_000)], 3);
    assert_eq!(wanted.len(), 70_100);

    let written = Snapshot::open(dir.path()).unwrap();
    let parts: Vec<_> = written
        .day_links(Day(1))
        .map(|part| match part.unwrap() {
            DayLinks::Edges(edges) => edges.len(),
            DayLinks::Big(big) => {
                assert_eq!(big.len(), 1);
                0
            }
        })
        .collect();
    assert_eq!(parts, [65_536, 70_000 - 65_536, 0]);

    let mut reader = Reader::open(dir.path(), smallest_reader(dir.path())).unwrap();
    let found = reader.edges(Level::Month, Day(1)).unwrap();
    let found: Vec<_> = found
        .map(Result::unwrap)
        .map(|((from, to), count)| ((from.0, to.0), count))
        .collect();
    assert_eq!(found, wanted.into_iter().collect::<Vec<_>>());
}
