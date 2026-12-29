//! The highest memory a process of the engine takes while it appends, saves,
//! merges, closes days and groups, and a reader's while it goes through a
//! year of them, against the limit each is given. On generated blocks, in
//! processes of their own. Slow, so ignored:
//!
//! `cargo test --release -p engine --test peak_memory -- --ignored --nocapture`
//!
//! The engine shares the limit with the sync, whose queues and address cache
//! this test does not have. So each peak of the engine is also held against
//! its own part: the limit less what those two may take.

// It reads `/proc`, which only Linux has.
#![cfg(target_os = "linux")]

use std::process::{Child, Command, Stdio};
use std::time::Instant;
use std::{env, fs};

use codec::coinjoin::DEFAULT_COINJOIN_MIN;
use codec::records::links::{LinksEntry, LinksValue};
use engine::days::{Day, Level};
use engine::{
    AddrId, Block, Engine, Height, LinksKey, Preparation, Reader, TxIndex, UtxoKey, UtxoValue, ram,
};

const GB: u64 = 1_000_000_000;

/// What tells a process to measure, and what: `engine <dir> <limit>` or
/// `reader <dir> <limit>`.
const TASK: &str = "SATOSCOPE_PEAK_MEMORY";

/// The blocks of a run, a year of them.
const BLOCKS: u32 = 600;

/// The transactions of a block, each with one input and two outputs, one to
/// an address not seen before. About half a full block, which keeps the run
/// short. With twice as many, both limits hold as well.
const TXS: u32 = 1_500;

/// A block spends half the outputs of the block this many before it.
const SPENT_AFTER: u32 = 10;

/// Every so many blocks, one transaction has too many links to count under
/// its day.
const BIG_EVERY: u32 = 50;

/// The inputs and outputs of that one.
const BIG: u32 = 101;

/// The headers of the chain, as a sync says.
const HEADERS: u64 = 930_000;

/// The blocks appended while the grouping runs, and while the reader reads.
const BESIDE_GROUPING: u32 = 150;
const BESIDE_READER: u32 = 150;

fn mix(a: u64) -> u64 {
    let mut z = a.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// 32 bytes that look random, different for each `kind` and `number`.
fn hash(kind: u64, number: u64) -> [u8; 32] {
    let mut hash = [0; 32];
    for (part, bytes) in (0..).zip(hash.as_chunks_mut::<8>().0) {
        *bytes = mix(mix(kind << 56 | number) + part).to_be_bytes();
    }
    hash
}

/// The coin that output `output` of block `block` makes. Outputs come in
/// twos, a transaction's. The first is to a new address.
fn coin(block: u32, output: u32) -> (UtxoKey, UtxoValue) {
    let number = u64::from(block) << 32 | u64::from(output);
    let new = block * TXS + output / 2;
    let addr_id = if output.is_multiple_of(2) {
        new
    } else {
        // One seen so far, but not the transaction's first: a side names
        // an address once.
        let seen = u64::from((block + 1) * TXS);
        let old = u32::try_from(mix(number) % seen).unwrap();
        if old == new { new + 1 } else { old }
    };
    let key = UtxoKey {
        txid: hash(1, u64::from(block) << 32 | u64::from(output / 2)),
        vout: output % 2,
    };
    let value = UtxoValue {
        addr_id: AddrId(addr_id),
        amount: u64::from(output) + 1,
        made: LinksKey {
            height: Height(block),
            tx_index: TxIndex(output / 2),
        },
    };

    (key, value)
}

fn entry(value: UtxoValue) -> LinksEntry {
    LinksEntry {
        addr_id: value.addr_id,
        amount: value.amount,
    }
}

fn append(engine: &mut Engine, number: u32) {
    let created: Vec<_> = (0..2 * TXS).map(|output| coin(number, output)).collect();
    let spent: Vec<_> = match number.checked_sub(SPENT_AFTER) {
        // An output of each of its transactions, the first and the second in
        // turn.
        Some(before) => (0..TXS).map(|tx| coin(before, 2 * tx + tx % 2)).collect(),
        None => Vec::new(),
    };
    let new: Vec<_> = (number * TXS..(number + 1) * TXS)
        .map(|id| hash(2, u64::from(id)))
        .collect();
    let mut links: Vec<_> = created
        .chunks(2)
        .enumerate()
        .map(|(tx, outputs)| LinksValue {
            inputs: spent
                .get(tx)
                .map(|&(_, value)| entry(value))
                .into_iter()
                .collect(),
            outputs: outputs.iter().map(|&(_, value)| entry(value)).collect(),
        })
        .collect();
    if number.is_multiple_of(BIG_EVERY) {
        // Of no amount, so that no balance has to hold it.
        let entries = |first: u32| {
            (first..first + BIG)
                .map(|id| LinksEntry {
                    addr_id: AddrId(id),
                    amount: 0,
                })
                .collect()
        };
        links.push(LinksValue {
            inputs: entries(0),
            outputs: entries(BIG),
        });
    }
    let sources: Vec<Vec<_>> = (0..links.len())
        .map(|tx| {
            let coin = spent.get(tx).map(|&(_, value)| value.into());
            coin.into_iter().collect()
        })
        .collect();
    engine
        .append(Block {
            hash: hash(3, u64::from(number)),
            // All within 1970.
            header_time: number * (364 * 86_400 / BLOCKS),
            bits: 0,
            links: &links,
            sources: &sources,
            new_addresses: &new,
            created: &created,
            spent: &spent,
        })
        .unwrap_or_else(|error| panic!("block {number}: {error}"));
    engine.take_saved().unwrap();
}

/// A line of `/proc/self/status`, in bytes.
fn status(name: &str) -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with(name)).unwrap();
    let kb: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kb * 1024
}

/// Starts the peak again from what is held now.
fn reset_peak() {
    fs::write("/proc/self/clear_refs", "5").unwrap();
}

/// The engine's own part of the limit: without the sync's queues and its
/// address cache.
fn own(shares: &ram::Shares, limit: u64) -> u64 {
    limit - (shares.sync - ram::PROCESS) - shares.address_cache
}

/// The peak of one phase of the engine, and the least its own part was.
struct Phase {
    name: &'static str,
    started: Instant,
    own: u64,
    limit: u64,
}

impl Phase {
    fn start(name: &'static str, engine: &Engine, limit: u64) -> Self {
        reset_peak();
        Self {
            name,
            started: Instant::now(),
            own: own(engine.shares(), limit),
            limit,
        }
    }

    fn look(&mut self, engine: &Engine) {
        self.own = self.own.min(own(engine.shares(), self.limit));
    }

    fn end(mut self, engine: &Engine) {
        self.look(engine);
        println!(
            "phase={} peak={} own={} seconds={}",
            self.name,
            status("VmHWM:"),
            self.own,
            self.started.elapsed().as_secs()
        );
        // All the waits so far: what a phase added shows against the one
        // before.
        println!("waits={:?} after {}", engine.waits(), self.name);
    }
}

fn run_engine(dir: &str, limit: u64) {
    let mut engine = Engine::open_for_chain(dir, limit, HEADERS).unwrap();
    let grouped_from = BLOCKS - BESIDE_GROUPING - BESIDE_READER;

    let mut phase = Phase::start("appending", &engine, limit);
    for number in 0..grouped_from {
        append(&mut engine, number);
        phase.look(&engine);
    }
    println!("shares={:?}", engine.shares());
    phase.end(&engine);

    let phase = Phase::start("saving", &engine, limit);
    engine.save().unwrap();
    phase.end(&engine);

    let phase = Phase::start("closing-days", &engine, limit);
    engine.finish_days().unwrap();
    engine.save().unwrap();
    phase.end(&engine);

    let mut phase = Phase::start("grouping", &engine, limit);
    let prepared = engine.prepare_grouping(DEFAULT_COINJOIN_MIN).unwrap();
    assert!(matches!(prepared, Preparation::Prepared(_)), "{prepared:?}");
    engine.start_grouping(0).unwrap().unwrap();
    phase.look(&engine);
    for number in grouped_from..grouped_from + BESIDE_GROUPING {
        append(&mut engine, number);
        phase.look(&engine);
    }
    engine.finish_grouping().unwrap().unwrap();
    engine.save().unwrap();
    phase.end(&engine);

    let mut phase = Phase::start("beside-a-reader", &engine, limit);
    let mut reader = spawn(&format!("reader {dir} {limit}"));
    let mut number = grouped_from + BESIDE_GROUPING;
    while number < BLOCKS {
        append(&mut engine, number);
        phase.look(&engine);
        number += 1;
    }
    engine.save().unwrap();
    phase.end(&engine);
    let running = reader.try_wait().unwrap().is_none();
    println!("reader-still-reading-after-the-blocks={running}");
    print!("{}", finished(reader));
}

fn run_reader(dir: &str, limit: u64) {
    reset_peak();
    let started = Instant::now();
    let mut reader = Reader::open(dir, limit).unwrap();
    let year = |reader: &mut Reader| {
        let counts = reader.bucket(Level::Year, Day(0)).unwrap();
        let counts = counts.map(Result::unwrap).count();
        let links = reader.edges(Level::Year, Day(0)).unwrap();
        (counts, links.map(Result::unwrap).count())
    };
    let (counts, links) = year(&mut reader);
    reader.refresh().unwrap();
    year(&mut reader);
    println!(
        "phase=reader peak={} own={limit} seconds={} counts={counts} links={links}",
        status("VmHWM:"),
        started.elapsed().as_secs()
    );
}

/// This test in a process of its own, to do `task`.
fn spawn(task: &str) -> Child {
    Command::new(env::current_exe().unwrap())
        .args([
            "--ignored",
            "--nocapture",
            "--test-threads=1",
            "--exact",
            "the_peak_memory_stays_within_the_limit",
        ])
        .env(TASK, task)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

/// The lines of measurements a process printed, once it is done.
fn finished(child: Child) -> String {
    let run = child.wait_with_output().unwrap();
    let out = String::from_utf8(run.stdout).unwrap();
    assert!(run.status.success(), "{out}");

    out.lines()
        .filter_map(|line| {
            let found = ["phase=", "shares=", "waits=", "reader-"]
                .iter()
                .find_map(|name| line.find(name))?;
            Some(format!("{}\n", &line[found..]))
        })
        .collect()
}

#[test]
#[ignore = "takes minutes: see the module's text"]
fn the_peak_memory_stays_within_the_limit() {
    if let Ok(task) = env::var(TASK) {
        let [what, dir, limit] = task.split(' ').collect::<Vec<_>>()[..] else {
            panic!("{task}");
        };
        let limit = limit.parse().unwrap();
        if what == "engine" {
            run_engine(dir, limit);
        } else {
            run_reader(dir, limit);
        }
        return;
    }

    let mut over = Vec::new();
    for limit in [GB, 2 * GB] {
        // Gone with all in it at the end of the turn, or on a panic.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_str().unwrap();
        let out = finished(spawn(&format!("engine {path} {limit}")));
        println!("limit {limit}");
        print!("{out}");
        for line in out.lines().filter(|line| line.starts_with("phase=")) {
            let field = |name: &str| {
                let (_, rest) = line.split_once(name).unwrap();
                rest.split(' ').next().unwrap()
            };
            let peak: u64 = field("peak=").parse().unwrap();
            let own: u64 = field("own=").parse().unwrap();
            println!(
                "limit {limit} {}: peak {} MB, {}% of the limit, own part {} MB",
                field("phase="),
                peak / 1_000_000,
                peak * 100 / limit,
                own / 1_000_000,
            );
            if peak > own {
                over.push(format!("limit {limit}: {line}"));
            }
        }
    }
    assert!(over.is_empty(), "{over:#?}");
}
