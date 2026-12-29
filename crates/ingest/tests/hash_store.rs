//! The same hash for two engine folders built from the same chain in other
//! ways (#30), and a folder of another chain found to differ.

mod common;

use std::path::Path;
use std::time::Duration;

use bitcoin::p2p::Magic;
use bitcoin::{Block, OutPoint, ScriptBuf};
use codec::primitives::Height;
use codec::records::rollups::Day;
use common::node::FakeNode;
use common::{Random, block, coinbase, op_return, outpoint, script, tx};
use engine::Reader;
use ingest::follow::{Config, Event, follow_engine, regroup_engine};
use ingest::memory::Memory;
use ingest::store_digest::{
    Comparison, Cut, Grouping, State, TABLES, compare, engine_state, hash_engine,
};
use tokio::sync::{mpsc, oneshot};

/// Where the two branches part.
const FORK: u32 = 270;

/// The block that spends 101 coins of 101 addresses into 101 more: more
/// links than the engine keeps written out for one transaction.
const BIG: u32 = 120;

/// A block of hourly blocks, so the chain spans days. Transactions spend
/// one to three coins into a few of 60 addresses, some with `OP_RETURN`.
fn mine(chain: &mut Vec<Block>, random: &mut Random, coins: &mut Vec<OutPoint>, nonce: u32) {
    let height = u32::try_from(chain.len()).unwrap();
    let base = coinbase(height + nonce);
    let mut made = vec![outpoint(&base, 1)];
    let mut txs = vec![base];

    if height == BIG - 1 || height == BIG {
        // A coin to 101 new addresses, then those 101 coins to 101 more.
        let spent: Vec<OutPoint> = if height == BIG {
            coins.drain(coins.len() - 101..).collect()
        } else {
            vec![coins.swap_remove(0)]
        };
        let tag = if height == BIG { b'c' } else { b'b' };
        let outputs: Vec<ScriptBuf> = (0..101_u8).map(|n| script(&[tag, n])).collect();
        let payment = tx(&spent, outputs);
        made.extend((0..101).map(|vout| outpoint(&payment, vout)));
        txs.push(payment);
    } else {
        for _ in 0..random.below(4) {
            if coins.len() < 4 {
                break;
            }
            let spent: Vec<OutPoint> = (0..=random.below(3))
                .map(|_| coins.swap_remove(random.below(coins.len())))
                .collect();
            let mut outputs: Vec<ScriptBuf> = (0..=random.below(3))
                .map(|_| script(&[b'a', u8::try_from(random.below(60)).unwrap()]))
                .collect();
            if random.below(5) == 0 {
                outputs.push(op_return());
            }
            let payment = tx(&spent, outputs);
            let count = u32::try_from(payment.output.len()).unwrap();
            made.extend(
                (0..count)
                    .filter(|&vout| !payment.output[vout as usize].script_pubkey.is_op_return())
                    .map(|vout| outpoint(&payment, vout)),
            );
            txs.push(payment);
        }
    }
    coins.extend(made);

    let mut next = block(txs);
    next.header.time = 1_231_006_505 + height * 3_600;
    if let Some(previous) = chain.last() {
        next.header.prev_blockhash = previous.block_hash();
    }
    chain.push(next);
}

/// The chain followed first, and the one that replaces its last blocks.
fn chains() -> (Vec<Block>, Vec<Block>) {
    let (mut random, mut coins, mut shared) = (Random(7), Vec::new(), Vec::new());
    while shared.len() <= FORK as usize {
        mine(&mut shared, &mut random, &mut coins, 0);
    }
    let branch = |len, seed, nonce| {
        let (mut random, mut coins, mut chain) = (Random(seed), coins.clone(), shared.clone());
        for _ in 0..len {
            mine(&mut chain, &mut random, &mut coins, nonce);
        }
        chain
    };

    (branch(8, 1, 1_000), branch(14, 2, 2_000))
}

fn config(peer: std::net::SocketAddr, genesis: &Block, last: Option<usize>) -> Config {
    Config {
        peers: vec![peer],
        magic: Magic::REGTEST,
        genesis: genesis.block_hash(),
        window: 4,
        min_peers: 1,
        batch_txs: 40,
        save_every: None,
        last_height: last,
        memory: Memory::default(),
    }
}

/// Follows `first`, then `then`, which replaces its last blocks, into the
/// folder at `dir`; then runs to the tip again, which groups the addresses.
async fn follow_both(dir: &Path, first: &[Block], then: &[Block]) {
    let node = FakeNode::start(first);
    let (up_to_date, mut heights) = mpsc::unbounded_channel();
    let (shutdown, stopped) = oneshot::channel::<()>();
    let stopped = async move {
        let _ = stopped.await;
    };
    let on_event = move |event: Event<'_>| {
        if let Event::UpToDate { height } = event {
            let _ = up_to_date.send(height);
        }
    };
    let run = {
        let config = config(node.addr, &first[0], None);
        let dir = dir.to_path_buf();
        tokio::spawn(async move { follow_engine(config, &dir, None, stopped, on_event).await })
    };
    for chain in [first, then] {
        node.set_chain(chain);
        tokio::time::timeout(Duration::from_secs(60), async {
            while heights.recv().await.unwrap() != chain.len() - 1 {}
        })
        .await
        .expect("caught up");
    }
    shutdown.send(()).unwrap();
    run.await.unwrap().unwrap();

    finish(dir, node.addr, then).await;
}

/// Runs to the last block of `chain`, which groups the addresses.
async fn finish(dir: &Path, peer: std::net::SocketAddr, chain: &[Block]) {
    let config = config(peer, &chain[0], Some(chain.len() - 1));
    let never = std::future::pending::<()>();
    follow_engine(config, dir, None, never, |_| {})
        .await
        .unwrap();
}

/// A folder built from `chain` in one run.
async fn straight(chain: &[Block]) -> tempfile::TempDir {
    let node = FakeNode::start(chain);
    let dir = tempfile::tempdir().unwrap();
    finish(dir.path(), node.addr, chain).await;
    dir
}

fn open(dir: &Path) -> Reader {
    Reader::open(dir, 1 << 30).unwrap()
}

fn compared(first: &Path, second: &Path) -> Comparison {
    compare(&mut open(first), &mut open(second)).unwrap()
}

fn names(comparison: &Comparison) -> Vec<&str> {
    comparison
        .differences
        .iter()
        .map(|difference| difference.table.as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn two_folders_of_one_chain_hash_the_same_and_another_chain_differs() {
    let (first, then) = chains();
    let tip = u32::try_from(then.len() - 1).unwrap();

    // One went through a reorg in several runs, the other took the chain at
    // once.
    let followed = tempfile::tempdir().unwrap();
    follow_both(followed.path(), &first, &then).await;
    let at_once = straight(&then).await;

    let comparison = compared(followed.path(), at_once.path());
    assert_eq!(comparison.differences, []);
    assert_eq!(comparison.tables.len(), TABLES.len());
    assert!(comparison.cut.flags);
    for table in &comparison.tables {
        assert!(table.rows > 0, "{} has rows", table.name);
    }
    let mut reader = open(at_once.path());
    let state = engine_state(&reader).unwrap();
    assert_eq!(state.tip, Some(Height(tip)));
    assert_eq!(state.grouping.expect("grouped").through.0, tip - 101);
    // Hashed on its own, a folder gives the same hashes.
    assert_eq!(
        hash_engine(&mut reader, &Cut::of(&state)).unwrap(),
        comparison.tables
    );

    // The last block a second later: its row differs, and nothing else.
    let mut later = then.clone();
    later.last_mut().unwrap().header.time += 1;
    let later = straight(&later).await;
    let comparison = compared(followed.path(), later.path());
    assert_eq!(names(&comparison), ["blocks"]);
    let difference = &comparison.differences[0];
    assert_ne!(difference.first.hash, difference.second.hash);
    let key = ingest::store_digest::hex(&tip.to_be_bytes());
    assert!(
        difference.at.starts_with(&format!("{key}: the first has ")),
        "{}",
        difference.at
    );

    // Another branch of the same length.
    let mut other = first.clone();
    let (mut random, mut coins) = (Random(3), Vec::new());
    while other.len() < then.len() {
        mine(&mut other, &mut random, &mut coins, 3_000);
    }
    let other = straight(&other).await;
    let comparison = compared(followed.path(), other.path());
    for table in ["blocks", "links", "utxo", "undo"] {
        assert!(names(&comparison).contains(&table), "{table}");
    }

    // Groups made with another limit.
    let memory = Memory::new(1, None, None).unwrap();
    regroup_engine(at_once.path(), &memory, Some(6)).unwrap();
    let comparison = compared(followed.path(), at_once.path());
    let groups = comparison
        .differences
        .iter()
        .find(|difference| difference.table == "groups")
        .expect("the groups differ");
    assert!(
        groups.at.starts_with("the groups were made differently"),
        "{}",
        groups.at
    );
}

#[test]
fn folders_at_other_blocks_are_refused() {
    let at = |tip: u32| State {
        tip: Some(Height(tip)),
        covered: Some(Day(3)),
        grouping: None,
    };
    let refused = Cut::of_both(&at(10), &at(11)).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "the folders end at other blocks: the first at 10, the second at 11"
    );

    // Other last days: the day tables stop at the earlier one, and the
    // miner flags, which have no day, are left out.
    let later = State {
        covered: Some(Day(4)),
        ..at(10)
    };
    let cut = Cut::of_both(&at(10), &later).unwrap();
    assert_eq!((cut.covered, cut.flags), (Some(Day(3)), false));

    // Groups made with another limit are not compared as groups.
    let grouped = |coinjoin_min| State {
        grouping: Some(Grouping {
            through: Height(1),
            rule: 1,
            coinjoin_min,
            covered: Some(Day(2)),
        }),
        ..at(10)
    };
    assert!(
        Cut::of_both(&grouped(5), &grouped(6))
            .unwrap()
            .grouping
            .is_none()
    );
    assert_eq!(
        Cut::of_both(&grouped(5), &grouped(5)).unwrap().grouping,
        grouped(5).grouping
    );
}
