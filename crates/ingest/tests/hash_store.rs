//! The same hash for the same chain from an LMDB index and an engine folder,
//! and every change to one of them found, in the table it is in.

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use bitcoin::p2p::Magic;
use bitcoin::{Block, OutPoint, ScriptBuf};
use codec::primitives::Height;
use codec::records::rollups::Day;
use common::node::FakeNode;
use common::{Random, block, coinbase, op_return, outpoint, script, tx};
use engine::Reader;
use ingest::follow::{Config, Event, follow, follow_engine};
use ingest::memory::Memory;
use ingest::store_digest::{
    Comparison, Cut, Grouping, LMDB_TABLES, Lmdb, State, TABLES, compare, engine_state,
    hash_engine, hash_lmdb,
};
use tokio::sync::{mpsc, oneshot};

/// Where the two branches part.
const FORK: u32 = 270;

/// The block that spends 101 coins of 101 addresses into 101 more: more
/// links than one `day_edges` row may hold.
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
        last_height: last,
        memory: Memory::default(),
    }
}

fn open_lmdb(dir: &Path) -> (heed::Env, heed::Env) {
    let (main, utxo) = (dir.join("main"), dir.join("utxo"));
    std::fs::create_dir_all(&main).unwrap();
    std::fs::create_dir_all(&utxo).unwrap();
    (
        index::open_env(main).unwrap(),
        index::utxo::open_env(utxo).unwrap(),
    )
}

/// Follows `first`, then `then`, which replaces its last blocks, into the
/// LMDB index at `lmdb` or the engine folder at `engine`; then runs to the
/// tip again, which groups the addresses.
async fn build(lmdb: Option<&Path>, engine: Option<&Path>, first: &[Block], then: &[Block]) {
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
        let engine = engine.map(Path::to_path_buf);
        let lmdb = lmdb.map(open_lmdb);
        tokio::spawn(async move {
            match (lmdb, engine) {
                (Some((main, utxo)), _) => follow(config, main, utxo, stopped, on_event).await,
                (None, Some(dir)) => follow_engine(config, &dir, None, stopped, on_event)
                    .await
                    .map(|_| ()),
                (None, None) => unreachable!(),
            }
        })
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

    let last = Some(then.len() - 1);
    let config = config(node.addr, &then[0], last);
    let never = std::future::pending::<()>();
    if let Some(dir) = engine {
        follow_engine(config, dir, None, never, |_| {})
            .await
            .unwrap();
    } else if let Some(dir) = lmdb {
        let (main, utxo) = open_lmdb(dir);
        follow(config, main.clone(), utxo, never, |_| {})
            .await
            .unwrap();
        ingest::clusters::regroup(&main, 1 << 30, 5).unwrap();
    }
}

/// Both stores, built from the same chains, and removed after the test.
struct Stores {
    lmdb: tempfile::TempDir,
    engine: tempfile::TempDir,
    tip: u32,
}

/// A copy of the LMDB index, to change.
fn lmdb_copy(stores: &Stores) -> (tempfile::TempDir, heed::Env, heed::Env) {
    let copy = tempfile::tempdir().unwrap();
    for env in ["main", "utxo"] {
        let (from, to) = (stores.lmdb.path().join(env), copy.path().join(env));
        std::fs::create_dir_all(&to).unwrap();
        for file in std::fs::read_dir(&from).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
        }
    }
    let (main, utxo) = open_lmdb(copy.path());
    (copy, main, utxo)
}

fn compared(stores: &Stores, main: &heed::Env, utxo: &heed::Env) -> Comparison {
    let mut reader = Reader::open(stores.engine.path(), 1 << 30).unwrap();
    compare(&Lmdb { main, utxo }, &mut reader).unwrap()
}

/// A table changed, whether it is in the coin map's environment, how, which
/// of its rows, and the tables found to differ, the first first.
type Case<'a> = (
    &'a str,
    bool,
    Change,
    &'a dyn Fn(&[u8]) -> bool,
    &'a [&'a str],
);

/// How a table is changed.
enum Change {
    /// A byte of the value of the row at a third of the table.
    Value,
    /// The row at a third of the table deleted.
    Delete,
    /// A row added after the last.
    Add,
}

/// Changes `table` of `env` as `change` says, and says which row.
fn change(env: &heed::Env, table: &str, change: &Change, keep: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    let [db] = index::existing(env, [table]).unwrap();
    let mut wtxn = env.write_txn().unwrap();
    let rows: Vec<(Vec<u8>, Vec<u8>)> = db
        .iter(&wtxn)
        .unwrap()
        .map(Result::unwrap)
        .filter(|(key, _)| keep(key))
        .map(|(key, value)| (key.to_vec(), value.to_vec()))
        .collect();
    assert!(!rows.is_empty(), "{table} has rows");
    let (mut key, mut value) = rows[rows.len() / 3].clone();
    match change {
        Change::Value => {
            value[0] ^= 1;
            db.put(&mut wtxn, &key, &value).unwrap();
        }
        Change::Delete => {
            assert!(db.delete(&mut wtxn, &key).unwrap());
        }
        Change::Add => {
            key.clone_from(&rows.last().unwrap().0);
            *key.last_mut().unwrap() ^= 0x80;
            assert!(db.get(&wtxn, &key).unwrap().is_none());
            db.put(&mut wtxn, &key, &rows.last().unwrap().1).unwrap();
        }
    }
    wtxn.commit().unwrap();
    key
}

fn names(comparison: &Comparison) -> BTreeSet<&str> {
    comparison
        .differences
        .iter()
        .map(|difference| difference.table.as_str())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn both_stores_hash_the_same_and_any_change_is_found() {
    let (first, then) = chains();
    let stores = Stores {
        lmdb: tempfile::tempdir().unwrap(),
        engine: tempfile::tempdir().unwrap(),
        tip: u32::try_from(then.len() - 1).unwrap(),
    };
    build(Some(stores.lmdb.path()), None, &first, &then).await;
    build(None, Some(stores.engine.path()), &first, &then).await;

    tokio::task::spawn_blocking(move || {
        the_same_chain_hashes_the_same(&stores);
        every_table_of_the_lmdb_index_is_listed(&stores);
        a_change_to_any_table_is_found_in_it(&stores);
        groups_made_another_way_are_a_difference(&stores);
    })
    .await
    .unwrap();
}

fn the_same_chain_hashes_the_same(stores: &Stores) {
    let (main, utxo) = open_lmdb(stores.lmdb.path());
    let lmdb = Lmdb {
        main: &main,
        utxo: &utxo,
    };
    let mut reader = Reader::open(stores.engine.path(), 1 << 30).unwrap();
    let (lmdb_state, engine_state) = (lmdb.state().unwrap(), engine_state(&reader).unwrap());
    let tip = Height(stores.tip);
    assert_eq!(lmdb_state.tip, Some(tip));
    // Nothing differs, so every day and the miner flags are compared.
    assert_eq!(lmdb_state, engine_state);
    let grouping = lmdb_state.grouping.expect("grouped");
    assert_eq!(grouping.through.0, tip.0 - 101);

    // A folder of the other kind is refused.
    assert!(Reader::open(stores.lmdb.path().join("main"), 1 << 30).is_err());
    assert!(index::open_env_read_only(stores.engine.path()).is_err());

    let comparison = compare(&lmdb, &mut reader).unwrap();
    assert_eq!(comparison.differences, []);
    assert!(comparison.cut.flags);
    for table in &comparison.tables {
        assert!(table.rows > 0, "{} has rows", table.name);
    }

    // Hashed on their own, each store gives the same hashes.
    let cut = Cut::of(&lmdb_state);
    assert_eq!(hash_lmdb(&lmdb, &cut).unwrap(), comparison.tables);
    assert_eq!(hash_engine(&mut reader, &cut).unwrap(), comparison.tables);

    // The tables kept as they are hash as `hash_index` hashes them.
    let raw: Vec<_> = index::digest::tables(&main)
        .unwrap()
        .into_iter()
        .chain(index::digest::tables(&utxo).unwrap())
        .filter(|table| {
            ["blocks", "addr_dict", "links", "threads", "utxo"].contains(&table.name.as_str())
        })
        .collect();
    assert_eq!(raw.len(), 5);
    for table in raw {
        assert!(comparison.tables.contains(&table), "{}", table.name);
    }
}

fn every_table_of_the_lmdb_index_is_listed(stores: &Stores) {
    let (main, utxo) = open_lmdb(stores.lmdb.path());
    let mut found: Vec<(String, String)> = Vec::new();
    for (env, name) in [(&main, "main"), (&utxo, "utxo")] {
        for table in index::digest::tables(env).unwrap() {
            found.push((name.to_owned(), table.name));
        }
    }
    let listed: Vec<(String, String)> = LMDB_TABLES
        .iter()
        .map(|&(env, table, _)| (env.to_owned(), table.to_owned()))
        .collect();
    found.sort();
    let mut sorted = listed.clone();
    sorted.sort();
    assert_eq!(found, sorted);
    assert_eq!(TABLES.len(), 13);
}

fn a_change_to_any_table_is_found_in_it(stores: &Stores) {
    let tip = stores.tip;
    let in_undo = move |key: &[u8]| {
        let height = u32::from_be_bytes(key[..4].try_into().unwrap());
        height + 100 > tip
    };
    let all = |_: &[u8]| true;
    let not_big = |key: &[u8]| u32::from_be_bytes(key[..4].try_into().unwrap()) != BIG;
    let cases: [Case<'_>; 16] = [
        ("blocks", false, Change::Value, &all, &["blocks"]),
        ("addr_dict", false, Change::Value, &all, &["addr_dict"]),
        ("links", false, Change::Value, &not_big, &["links"]),
        ("links", false, Change::Delete, &not_big, &["links"]),
        (
            "threads",
            false,
            Change::Value,
            &all,
            &["threads", "balances"],
        ),
        ("undo", false, Change::Value, &in_undo, &["undo"]),
        ("utxo", true, Change::Value, &all, &["utxo"]),
        ("utxo", true, Change::Add, &all, &["utxo"]),
        (
            "day_rollups",
            false,
            Change::Value,
            &all,
            &["day_rollups", "group_days"],
        ),
        ("addr_flags", false, Change::Value, &all, &["addr_flags"]),
        ("addr_flags", false, Change::Add, &all, &["addr_flags"]),
        ("day_edges", false, Change::Value, &all, &["edges"]),
        ("big_edge_txs", false, Change::Delete, &all, &["edges"]),
        ("addr_clusters", false, Change::Value, &all, &["groups"]),
        (
            "cluster_members",
            false,
            Change::Delete,
            &all,
            &["group_members"],
        ),
        (
            "cluster_day_rollups",
            false,
            Change::Value,
            &all,
            &["group_days"],
        ),
    ];

    for (table, in_utxo, how, keep, want) in cases {
        let (_copy, main, utxo) = lmdb_copy(stores);
        let key = change(if in_utxo { &utxo } else { &main }, table, &how, keep);
        let comparison = compared(stores, &main, &utxo);
        let found = names(&comparison);
        assert!(found.contains(want[0]), "{table}: found {found:?}");
        assert!(
            found.iter().all(|name| want.contains(name)),
            "{table}: found {found:?}"
        );
        let first = &comparison.differences[0];
        assert_eq!(first.table, want[0]);
        assert_ne!(first.lmdb.hash, first.engine.hash, "{table}");
        if ["blocks", "addr_dict", "links", "undo", "utxo", "addr_flags"].contains(&table) {
            assert!(
                first.first.starts_with(&ingest::store_digest::hex(&key)),
                "{table}: {}",
                first.first
            );
        }
        match how {
            Change::Delete if table == "links" => {
                assert!(
                    first.first.ends_with("missing from LMDB"),
                    "{}",
                    first.first
                );
            }
            Change::Add => {
                assert!(
                    first.first.ends_with("missing from the engine"),
                    "{}",
                    first.first
                );
            }
            _ => {}
        }
    }
}

#[test]
fn stores_at_other_blocks_are_refused() {
    let at = |tip: u32| State {
        tip: Some(Height(tip)),
        covered: Some(Day(3)),
        grouping: None,
    };
    let refused = Cut::of_both(&at(10), &at(11)).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "the stores end at other blocks: LMDB at 10, the engine at 11"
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

fn groups_made_another_way_are_a_difference(stores: &Stores) {
    let (_copy, main, utxo) = lmdb_copy(stores);
    ingest::clusters::regroup(&main, 1 << 30, 6).unwrap();
    let comparison = compared(stores, &main, &utxo);
    let groups = comparison
        .differences
        .iter()
        .find(|difference| difference.table == "groups")
        .expect("the groups differ");
    assert!(
        groups.first.starts_with("the groups were made differently"),
        "{}",
        groups.first
    );
}
