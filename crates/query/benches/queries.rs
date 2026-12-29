//! How fast questions are answered (#36): a life of 1,000 transactions should
//! take under 10 ms and a walk with the default limits under 100 ms.
//!
//! `cargo bench -p query` measures. As a test, each one only runs once, and
//! no time is judged. `opened` makes a new reader for each question, so its
//! filters and newest blocks are read again; `held` asks one that is open.
//! The system has the files in memory in both: what a first read from the
//! disk costs is measured on a real index, with the example `time_queries`.

#[path = "../tests/common/mod.rs"]
mod common;

use std::hint::black_box;
use std::path::Path;

use bitcoin::{Block, OutPoint, Transaction};
use codec::primitives::AddrId;
use common::{chain, coinbase, index, outpoint, reader, script, tx};
use criterion::{Criterion, criterion_group, criterion_main};
use engine::Reader;
use ingest::block_source::{BlockSource, FixtureBlockSource};
use query::find;
use query::lifeline::lifeline;
use query::walk::{Direction, WalkLimits, walk, walk_group};
use testkit::chain::Expected;

/// Blocks, and the payments in each.
const BLOCKS: u32 = 400;
const PAYMENTS: u32 = 50;

/// How many addresses the payments go to.
const PEOPLE: usize = 10_000;

/// A chain where `life` is in 1,000 transactions, and `busy` is paid in most
/// of the others and spends often, as an exchange does.
fn payments() -> Vec<Block> {
    let mut random = 7_u64;
    let mut below = |n: usize| {
        random = random
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(random >> 33).unwrap() % n
    };
    let mut coins: Vec<OutPoint> = Vec::new();
    let mut made = 0;
    let blocks = (0..BLOCKS).map(|height| {
        let first = coinbase(height, vec![(script("miner"), 1 << 40); 50]);
        coins.extend((0..50).map(|vout| outpoint(&first, vout)));
        let mut txs: Vec<Transaction> = vec![first];
        for _ in 0..PAYMENTS {
            let spent: Vec<_> = (0..=below(2))
                .map(|_| coins.swap_remove(below(coins.len())))
                .collect();
            let mut paid: Vec<_> = (0..2)
                .map(|_| (script(&format!("p{}", below(PEOPLE))), 100_000))
                .collect();
            // Every twentieth payment, 1,000 in all.
            if made % 20 == 0 {
                paid.push((script("life"), 100_000));
            } else if made % 3 != 0 {
                paid.push((script("busy"), 100_000));
            }
            made += 1;
            let payment = tx(&spent, paid);
            // The coins of `life` stay, so that it is in no other.
            coins.extend((0..2).map(|vout| outpoint(&payment, vout)));
            if payment.output.len() == 3 && payment.output[2].script_pubkey == script("busy") {
                coins.push(outpoint(&payment, 2));
            }
            txs.push(payment);
        }
        txs
    });

    chain(blocks.collect())
}

/// The committed regtest chain.
fn fixture() -> Vec<Block> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ingest/fixtures/regtest-chain.hex");
    let mut source = FixtureBlockSource::open(path).unwrap();
    std::iter::from_fn(|| source.next_block().unwrap()).collect()
}

fn life(reader: &Reader, addr_id: AddrId) -> usize {
    let life = lifeline(reader, addr_id).unwrap();
    life.map(Result::unwrap).count()
}

fn on_the_fixture(bench: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(&fixture()));
    let reader = reader(dir.path());
    let mut group = bench.benchmark_group("fixture");
    group.bench_function("lifeline", |bench| {
        bench.iter(|| life(&reader, black_box(AddrId(0))));
    });
    group.bench_function("ancestors", |bench| {
        let limits = WalkLimits::default();
        bench.iter(|| walk(&reader, black_box(AddrId(0)), Direction::Ancestors, &limits).unwrap());
    });
    group.finish();
}

fn on_a_generated_chain(bench: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(&payments()));
    let held = reader(dir.path());
    let id = |name| find(&held, &script(name)).unwrap().unwrap();
    let (long, busy, normal) = (id("life"), id("busy"), id("p7"));
    assert_eq!(life(&held, long), 1_000);
    let limits = WalkLimits::default();

    let mut group = bench.benchmark_group("generated");
    group.sample_size(20);
    group.bench_function("lifeline_1000/opened", |bench| {
        bench.iter(|| life(&reader(dir.path()), black_box(long)));
    });
    group.bench_function("lifeline_1000/held", |bench| {
        bench.iter(|| life(&held, black_box(long)));
    });
    for (name, start) in [("normal", normal), ("busy", busy)] {
        for direction in [Direction::Ancestors, Direction::Inheritors] {
            let found = walk(&held, start, direction, &limits).unwrap();
            println!(
                "{name} {direction:?}: {} addresses, {} transactions, {} coins, {} cuts",
                found.nodes.len(),
                found.txs.len(),
                found.coins.len(),
                found.truncation.cuts.len()
            );
            group.bench_function(format!("walk/{name}/{direction:?}/opened"), |bench| {
                bench.iter(|| {
                    let reader = reader(dir.path());
                    walk(&reader, black_box(start), direction, &limits).unwrap()
                });
            });
            group.bench_function(format!("walk/{name}/{direction:?}/held"), |bench| {
                bench.iter(|| walk(&held, black_box(start), direction, &limits).unwrap());
            });
        }
    }
    group.finish();
}

/// From one address of a group of 50,000, which is far past every limit.
fn on_a_large_group(bench: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(&common::large_group(50_000)));
    let reader = reader(dir.path());
    let limits = WalkLimits::default();
    let mut group = bench.benchmark_group("large_group");
    group.sample_size(20);
    for direction in [Direction::Ancestors, Direction::Inheritors] {
        group.bench_function(format!("{direction:?}"), |bench| {
            bench.iter(|| walk_group(&reader, black_box(AddrId(9)), direction, &limits).unwrap());
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    on_the_fixture,
    on_a_generated_chain,
    on_a_large_group
);
criterion_main!(benches);
