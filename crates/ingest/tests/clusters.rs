//! The clusters (#27): addresses spent together, grouped after a sync.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use bitcoin::{Block, BlockHash, ScriptBuf};
use codec::primitives::{AddrId, Height};
use codec::records::blocks::BlockKey;
use codec::records::clusters::{AddrClusterKey, ClusterDayKey, ClusterId, ClustersState};
use codec::records::rollups::{Day, DayRollupValue, Level, RollupMark};
use codec::traits::Encode;
use common::{block, coinbase, outpoint, script, tx, tx_paying};
use heed::types::Bytes;
use heed::{CommitOrAbort, Env};
use index::blocks::BlocksDb;
use index::clusters::ClustersDb;
use index::links::LinksDb;
use index::rollups::RollupsDb;
use index::undo::UNDO_BLOCKS;
use ingest::block_source::BlockSource;
use ingest::clusters::{
    BYTES_PER_ADDRESS, ClusterError, FILTER_VERSION, Regrouped, current_coinjoin_min, regroup,
};
use ingest::coinjoin::{DEFAULT_COINJOIN_MIN, is_likely_coinjoin};
use ingest::memory::Memory;
use ingest::rollback::{self, RollbackError};
use ingest::sync::Syncer;

const LIMIT: u64 = 1 << 30;

struct SliceSource<'a>(std::slice::Iter<'a, Block>);

impl BlockSource for SliceSource<'_> {
    type Error = Infallible;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        Ok(self.0.next().cloned())
    }
}

/// `len` blocks whose transactions spend one to three random coins each
/// and pay a few of 60 addresses, so groups form, grow and merge.
fn chain(len: u32, seed: u64) -> Vec<Block> {
    common::random_chain(len, seed)
}

fn open(dir: &Path) -> (Env, Env) {
    let (main, utxo) = (dir.join("main"), dir.join("utxo"));
    fs::create_dir_all(&main).unwrap();
    fs::create_dir_all(&utxo).unwrap();
    (
        index::open_env(main).unwrap(),
        index::utxo::open_env(utxo).unwrap(),
    )
}

/// Syncs `blocks` into the environments, resuming from what is there.
fn sync(main: &Env, utxo: &Env, blocks: &[Block], batch_txs: usize) {
    sync_with(main, utxo, blocks, batch_txs, Memory::default());
}

/// [`sync`], with `memory`.
fn sync_with(main: &Env, utxo: &Env, blocks: &[Block], batch_txs: usize, memory: Memory) {
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
    let syncer = Syncer::open(main, utxo, memory).unwrap();
    let start = blocks.len() - syncer.missing(&hashes).unwrap().len();
    let mut source = SliceSource(blocks[start..].iter());
    syncer
        .run(&mut source, batch_txs, &AtomicBool::new(false), |_, _| {})
        .unwrap();
}

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// Every row of the main environment's tables, by name.
fn all_rows(main: &Env) -> Vec<(&'static str, Rows)> {
    rows_of(
        main,
        &[
            "blocks",
            "addr_dict",
            "links",
            "threads",
            "undo",
            "day_rollups",
            "addr_flags",
            "day_edges",
            "big_edge_txs",
            "addr_clusters",
            "cluster_members",
            "cluster_day_rollups",
            "metadata",
        ],
    )
}

/// Every row of the tables `names` of `env`.
fn rows_of(env: &Env, names: &[&'static str]) -> Vec<(&'static str, Rows)> {
    let dbs: Vec<_> = names
        .iter()
        .map(|&name| {
            env.create_databases_and_commit(env.write_txn().unwrap(), |opener, wtxn| {
                opener
                    .create_database::<Bytes, Bytes>(wtxn, Some(name))
                    .map(CommitOrAbort::<_, ()>::Commit)
            })
            .unwrap()
            .unwrap_commit()
        })
        .collect();
    let rtxn = env.read_txn().unwrap();
    names
        .iter()
        .copied()
        .zip(&dbs)
        .map(|(name, db)| {
            let rows = db
                .iter(&rtxn)
                .unwrap()
                .map(|row| row.map(|(key, value)| (key.to_vec(), value.to_vec())))
                .collect::<Result<_, _>>()
                .unwrap();
            (name, rows)
        })
        .collect()
}

/// The groups, worked out by a graph search over `links` up to `through`:
/// each address's group by its smallest member, and the number of
/// addresses then. It uses the same `CoinJoin` rule as the clusters on
/// purpose: the hand-built chains are what check the rule itself.
fn expected(main: &Env, through: Height, coinjoin_min: u32) -> (Vec<u32>, u32) {
    let links = LinksDb::open(main).unwrap();
    let blocks = BlocksDb::open(main).unwrap();
    let rtxn = main.read_txn().unwrap();
    let addresses = blocks
        .get(
            &rtxn,
            &BlockKey {
                height: Height(through.0 + 1),
            },
        )
        .unwrap()
        .unwrap()
        .first_addr_id
        .0;

    let mut neighbours: BTreeMap<u32, BTreeSet<u32>> = BTreeMap::new();
    for height in 0..=through.0 {
        for (key, value) in links.block(&rtxn, Height(height)).unwrap() {
            let amounts: Vec<u64> = value.outputs.iter().map(|entry| entry.amount).collect();
            if key.tx_index.0 == 0 || is_likely_coinjoin(value.inputs.len(), &amounts, coinjoin_min)
            {
                continue;
            }
            let inputs: Vec<u32> = value.inputs.iter().map(|entry| entry.addr_id.0).collect();
            for &a in &inputs {
                for &b in &inputs {
                    neighbours.entry(a).or_default().insert(b);
                }
            }
        }
    }

    let mut group = vec![u32::MAX; addresses as usize];
    for start in 0..addresses {
        if group[start as usize] != u32::MAX {
            continue;
        }
        // The first unvisited id is its group's smallest.
        let mut next = vec![start];
        group[start as usize] = start;
        while let Some(id) = next.pop() {
            for &other in neighbours.get(&id).into_iter().flatten() {
                if group[other as usize] == u32::MAX {
                    group[other as usize] = start;
                    next.push(other);
                }
            }
        }
    }

    (group, addresses)
}

/// Checks every read of the current grouping against the graph search.
fn check(main: &Env, state: ClustersState) {
    let (group, addresses) = expected(main, state.through, state.coinjoin_min);
    let clusters = ClustersDb::open(main).unwrap();
    let rtxn = main.read_txn().unwrap();

    for id in 0..addresses + 5 {
        let read = clusters.cluster_of(&rtxn, AddrId(id)).unwrap().unwrap();
        assert_eq!(read.state, state);
        let want = group.get(id as usize).copied().unwrap_or(id);
        assert_eq!(read.cluster, ClusterId(want), "address {id}");
    }

    let mut members = Vec::new();
    for (id, &root) in group.iter().enumerate() {
        let id = u32::try_from(id).unwrap();
        let size = group.iter().filter(|&&other| other == root).count();
        if size > 1 {
            members.push((ClusterId(root), AddrId(id)));
        }
    }
    members.sort_unstable();
    assert_eq!(clusters.members(&rtxn).unwrap(), members);
    assert!(
        members.iter().any(|(root, id)| root.0 != id.0),
        "some group"
    );

    // Nothing is left of the other generation.
    assert!(
        clusters
            .generation_is_empty(&rtxn, state.generation ^ 1)
            .unwrap()
    );
    drop(rtxn);
    check_rollups(main, state, &group);
}

/// The day of every block, from the block before it.
fn block_days(main: &Env) -> Vec<Day> {
    let blocks = BlocksDb::open(main).unwrap();
    let rtxn = main.read_txn().unwrap();
    let mut days: Vec<Day> = Vec::new();
    for height in 0.. {
        let Some(block) = blocks
            .get(
                &rtxn,
                &BlockKey {
                    height: Height(height),
                },
            )
            .unwrap()
        else {
            break;
        };
        days.push(Day::of_block(days.last().copied(), block.header_time));
    }
    days
}

/// Checks every bucket of the cluster rollups against a count from
/// `links`: each transaction once per group and side, `CoinJoin`s
/// included, up to the covered day, which ends at both the grouping and
/// the day rollups.
fn check_rollups(main: &Env, state: ClustersState, group: &[u32]) {
    let days = block_days(main);
    let links = LinksDb::open(main).unwrap();
    let rollups = RollupsDb::open(main).unwrap();
    let clusters = ClustersDb::open(main).unwrap();
    let rtxn = main.read_txn().unwrap();

    let Some(mark) = rollups.mark(&rtxn).unwrap() else {
        // No day is counted yet: every bucket is empty and partial.
        assert_eq!(state.covered, None);
        let bucket = clusters
            .bucket(&rtxn, Level::Year, days[0])
            .unwrap()
            .unwrap();
        assert!(bucket.rows.is_empty() && !bucket.complete);
        return;
    };
    let last = mark.height.min(state.through);
    let covered = Day(days[last.0 as usize + 1].0 - 1);
    assert_eq!(state.covered, Some(covered));
    assert!(covered <= mark.day || days.iter().all(|&day| day <= mark.day || day > covered));

    let mut want: BTreeMap<(Day, u32), DayRollupValue> = BTreeMap::new();
    for (height, &day) in (0..=state.through.0).zip(&days) {
        if day > covered {
            break;
        }
        for (key, value) in links.block(&rtxn, Height(height)).unwrap() {
            let side = |entries: &[codec::records::links::LinksEntry]| {
                entries
                    .iter()
                    .map(|entry| group[entry.addr_id.0 as usize])
                    .collect::<BTreeSet<u32>>()
            };
            if key.tx_index.0 != 0 {
                for id in side(&value.inputs) {
                    want.entry((day, id)).or_default().as_input += 1;
                }
            }
            for id in side(&value.outputs) {
                want.entry((day, id)).or_default().as_output += 1;
            }
        }
    }

    let first = days[0];
    for level in [Level::Day, Level::Week, Level::Month, Level::Year] {
        let mut day = level.start(first);
        while day.0 <= covered.0 + 40 {
            let bucket = clusters.bucket(&rtxn, level, day).unwrap().unwrap();
            let mut sums: BTreeMap<u32, DayRollupValue> = BTreeMap::new();
            for (&(_, id), value) in want.range((bucket.start, 0)..(bucket.next, 0)) {
                let sum = sums.entry(id).or_default();
                sum.as_input += value.as_input;
                sum.as_output += value.as_output;
            }
            let sums: Vec<_> = sums.into_iter().map(|(id, v)| (ClusterId(id), v)).collect();
            assert_eq!(bucket.rows, sums, "{level:?} from day {}", bucket.start.0);
            assert_eq!(bucket.complete, bucket.next.0 - 1 <= covered.0);
            day = bucket.next;
        }
    }
    assert!(
        want.keys()
            .any(|&(_, id)| group.iter().filter(|&&g| g == id).count() > 1)
    );
}

fn state(main: &Env) -> Option<ClustersState> {
    let clusters = ClustersDb::open(main).unwrap();
    let rtxn = main.read_txn().unwrap();
    clusters.state(&rtxn).unwrap()
}

#[test]
fn clusters_are_the_groups_a_graph_search_of_links_finds() {
    for seed in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let (main, utxo) = open(dir.path());
        let blocks = chain(240, seed);

        sync(&main, &utxo, &blocks[..180], 50);
        let Regrouped::New(first, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
            panic!("no grouping");
        };
        assert_eq!(first.generation, 0);
        assert_eq!(first.filter, FILTER_VERSION);
        assert_eq!(first.through, Height(179 - UNDO_BLOCKS - 1));
        check(&main, first);
        // Rows a later grouping left when it stopped part way.
        let clusters = ClustersDb::open(&main).unwrap();
        let mut wtxn = main.write_txn().unwrap();
        let key = AddrClusterKey {
            generation: 1,
            addr_id: AddrId(3),
        };
        clusters.put_addr(&mut wtxn, &key, ClusterId(0)).unwrap();
        wtxn.commit().unwrap();
        assert_eq!(
            regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap(),
            Regrouped::Unchanged(first)
        );
        check(&main, first);

        sync(&main, &utxo, &blocks, 50);
        let Regrouped::New(second, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
            panic!("no new grouping");
        };
        assert_eq!(second.generation, 1);
        assert_eq!(second.through, Height(239 - UNDO_BLOCKS - 1));
        check(&main, second);

        sync(&main, &utxo, &chain(260, seed), 50);
        let Regrouped::New(third, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
            panic!("no third grouping");
        };
        assert_eq!(third.generation, 0);
        check(&main, third);
    }
}

#[test]
fn a_chain_reorgs_can_reach_is_not_grouped() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    let blocks = chain(UNDO_BLOCKS + 2, 5);

    sync(&main, &utxo, &blocks[..=UNDO_BLOCKS as usize], 50);
    let before = all_rows(&main);
    assert_eq!(
        regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap(),
        Regrouped::TooShort
    );
    assert_eq!(all_rows(&main), before);

    sync(&main, &utxo, &blocks, 50);
    let Regrouped::New(state, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };
    assert_eq!(
        state.through,
        Height(0),
        "the tip less the undo depth, less one"
    );
}

#[test]
fn a_rollback_below_the_grouping_is_refused_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    let blocks = chain(240, 6);
    sync(&main, &utxo, &blocks, 50);
    let Regrouped::New(state, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };

    // As if the grouping reached past the undo records' floor, and the
    // rollups mark stayed below it.
    let clusters = ClustersDb::open(&main).unwrap();
    let rollups = RollupsDb::open(&main).unwrap();
    let mark = {
        let rtxn = main.read_txn().unwrap();
        rollups.mark(&rtxn).unwrap().unwrap()
    };
    let mut wtxn = main.write_txn().unwrap();
    let high = ClustersState {
        through: Height(220),
        ..state
    };
    clusters.set_state(&mut wtxn, &high).unwrap();
    let low = RollupMark {
        height: Height(150),
        ..mark
    };
    rollups.set_mark(&mut wtxn, &low).unwrap();
    wtxn.commit().unwrap();

    let utxo_names = ["utxo", "state"];
    let before = (all_rows(&main), rows_of(&utxo, &utxo_names));
    for to in [200, 219] {
        assert!(matches!(
            rollback::roll_back(&main, &utxo, Height(to)),
            Err(RollbackError::BelowGrouping { through: 220, .. })
        ));
        assert_eq!((all_rows(&main), rows_of(&utxo, &utxo_names)), before);
    }
    rollback::roll_back(&main, &utxo, Height(220)).unwrap();
}

#[test]
fn the_smallest_and_a_large_memory_give_the_same_index() {
    let blocks = chain(400, 7);
    let build = |memory: Memory, batch_txs: usize| {
        let dir = tempfile::tempdir().unwrap();
        let (main, utxo) = open(dir.path());
        sync_with(&main, &utxo, &blocks, batch_txs, memory);
        assert!(matches!(
            regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap(),
            Regrouped::New(..)
        ));
        (all_rows(&main), rows_of(&utxo, &["utxo", "state"]))
    };

    // One block in each queue and saves of a few blocks, as at the
    // smallest limit with large blocks, and every queue and save as large
    // as any limit gives.
    let small = build(
        Memory::default().with_queue_bytes(0).with_save_bytes(2_000),
        3,
    );
    let large = build(Memory::default(), usize::MAX);
    for ((name, small), (_, large)) in small.0.iter().zip(&large.0) {
        assert_eq!(small, large, "table {name}");
    }
    assert_eq!(small.1, large.1, "the UTXO map");
}

#[test]
fn too_little_memory_is_refused_before_anything_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    let blocks = chain(220, 6);
    sync(&main, &utxo, &blocks[..180], 50);
    let Regrouped::New(old, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };

    sync(&main, &utxo, &blocks, 50);
    let through = 219 - UNDO_BLOCKS - 1;
    let (_, addresses) = expected(&main, Height(through), DEFAULT_COINJOIN_MIN);
    let before = all_rows(&main);
    let Err(ClusterError::TooLittleMemory { needed, .. }) = regroup(&main, 0, DEFAULT_COINJOIN_MIN)
    else {
        panic!("not refused");
    };
    // At least the union-find and member pairs, and the day of each block.
    assert!(needed >= u64::from(addresses) * BYTES_PER_ADDRESS + u64::from(through + 2) * 4);
    let error = regroup(&main, needed - 1, DEFAULT_COINJOIN_MIN).unwrap_err();
    assert!(
        matches!(
            error,
            ClusterError::TooLittleMemory { needed: n, limit, .. } if n == needed && limit == needed - 1
        ),
        "{error}"
    );
    assert!(error.to_string().contains(" 1 more than "), "{error}");
    assert_eq!(all_rows(&main), before, "nothing changed");
    assert_eq!(state(&main), Some(old));

    assert!(matches!(
        regroup(&main, needed, DEFAULT_COINJOIN_MIN),
        Ok(Regrouped::New(..))
    ));
}

#[test]
fn a_grouping_stopped_part_way_leaves_the_old_one_readable() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    let blocks = chain(220, 7);
    sync(&main, &utxo, &blocks[..180], 50);
    let Regrouped::New(old, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };
    sync(&main, &utxo, &blocks, 50);

    // The rows a grouping that stopped after its first commits left.
    let clusters = ClustersDb::open(&main).unwrap();
    let reads = |main: &Env| -> (Vec<_>, _) {
        let rtxn = main.read_txn().unwrap();
        let years = clusters
            .bucket(&rtxn, Level::Year, old.covered.unwrap())
            .unwrap();
        let groups = (0..200)
            .map(|id| clusters.cluster_of(&rtxn, AddrId(id)).unwrap())
            .collect();
        (groups, years)
    };
    let before = reads(&main);
    let mut wtxn = main.write_txn().unwrap();
    for id in 0..30 {
        let key = AddrClusterKey {
            generation: old.generation ^ 1,
            addr_id: AddrId(id),
        };
        clusters.put_addr(&mut wtxn, &key, ClusterId(0)).unwrap();
        let day = ClusterDayKey {
            generation: old.generation ^ 1,
            day: old.covered.unwrap(),
            cluster: ClusterId(id),
        };
        let value = DayRollupValue {
            as_input: 9,
            as_output: 9,
        };
        clusters.put_day(&mut wtxn, &day, &value).unwrap();
    }
    wtxn.commit().unwrap();
    assert_eq!(reads(&main), before, "the old grouping reads the same");

    let Regrouped::New(new, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };
    check(&main, new);
}

#[test]
fn the_same_chain_gives_the_same_bytes() {
    let blocks = chain(200, 8);
    let tables = |batch_txs| {
        let dir = tempfile::tempdir().unwrap();
        let (main, utxo) = open(dir.path());
        sync(&main, &utxo, &blocks, batch_txs);
        regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap();
        all_rows(&main)
            .into_iter()
            .filter(|(name, _)| {
                ["addr_clusters", "cluster_members", "cluster_day_rollups"].contains(name)
            })
            .collect::<Vec<_>>()
    };
    let one = tables(7);
    assert_eq!(one.len(), 3);
    assert!(one.iter().all(|(_, rows)| !rows.is_empty()));
    assert_eq!(one, tables(1_000));
}

/// A chain where ten addresses get three coins each, then one transaction
/// spends the coins `coins` lists (owner, which of its coins) into `equal`
/// outputs of one amount and as many of others, five other addresses of
/// one owner spend together, and the third coins of owners 0 and 1 are
/// spent together.
fn candidate_chain(coins: &[(u32, u32)], equal: u8, others: u8) -> Vec<Block> {
    let mut blocks = Vec::new();
    let first = coinbase(0);
    blocks.push(block(vec![first.clone()]));

    let owners: Vec<ScriptBuf> = (0..10_u8).map(|i| script(&[b'p', i])).collect();
    let fund = tx_paying(
        &[outpoint(&first, 1)],
        (0..30_u64)
            .map(|i| (owners[usize::try_from(i % 10).unwrap()].clone(), 1_000 + i))
            .collect(),
    );
    let coin = |owner: u32, which: u32| outpoint(&fund, owner + 10 * which);
    let candidate = tx_paying(
        &coins
            .iter()
            .map(|&(owner, which)| coin(owner, which))
            .collect::<Vec<_>>(),
        (0..equal)
            .map(|i| (script(&[b'q', i]), 777))
            .chain((0..others).map(|i| (script(&[b'o', i]), 900 + u64::from(i))))
            .collect(),
    );
    let spend = tx_paying(
        &(5..10).map(|i| coin(i, 0)).collect::<Vec<_>>(),
        (0..5_u64).map(|i| (script(b"r"), 100 + i)).collect(),
    );
    let pair = tx(&[coin(0, 2), coin(1, 2)], vec![script(b"s")]);
    for (height, txs) in [
        (1, vec![fund.clone()]),
        (2, vec![candidate]),
        (3, vec![spend]),
        (4, vec![pair]),
    ] {
        let mut all = vec![coinbase(height)];
        all.extend(txs);
        blocks.push(block(all));
    }
    for height in 5..260 {
        blocks.push(block(vec![coinbase(height)]));
    }
    for (height, block) in (0..).zip(&mut blocks) {
        block.header.time = 1_231_006_505 + height * 600;
    }
    blocks
}

/// Coins spent (owner, which), equal outputs, other outputs, transactions
/// skipped, addresses grouped.
type Case = (&'static [(u32, u32)], u8, u8, u64, usize);

#[test]
fn a_likely_coinjoin_joins_nothing_and_is_counted() {
    // (coins spent, equal outputs, other outputs, skipped, grouped addresses)
    let cases: [Case; 5] = [
        (&[(0, 0), (1, 0), (2, 0), (3, 0), (4, 0)], 5, 0, 1, 7),
        // Six coins of five addresses.
        (
            &[(0, 0), (1, 0), (2, 0), (3, 0), (4, 0), (0, 1)],
            5,
            0,
            1,
            7,
        ),
        // Five coins of four addresses.
        (&[(0, 0), (1, 0), (2, 0), (3, 0), (0, 1)], 5, 0, 0, 9),
        (&[(0, 0), (1, 0), (2, 0), (3, 0)], 5, 0, 0, 9),
        // Five addresses, four equal outputs.
        (&[(0, 0), (1, 0), (2, 0), (3, 0), (4, 0)], 4, 1, 0, 10),
    ];
    for (spent, equal, others, want_skipped, grouped) in cases {
        let dir = tempfile::tempdir().unwrap();
        let (main, utxo) = open(dir.path());
        sync(&main, &utxo, &candidate_chain(spent, equal, others), 50);
        let Regrouped::New(state, skipped) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap()
        else {
            panic!("no grouping");
        };
        let case = format!("{} coins, {equal} equal outputs", spent.len());
        assert_eq!(skipped, want_skipped, "{case}");
        check(&main, state);

        // Two groups: the five addresses of one owner, and the pair, alone
        // when the candidate was left out, else with the candidate's.
        let clusters = ClustersDb::open(&main).unwrap();
        let rtxn = main.read_txn().unwrap();
        let members = clusters.members(&rtxn).unwrap();
        let groups: BTreeSet<ClusterId> = members.iter().map(|(cluster, _)| *cluster).collect();
        assert_eq!((members.len(), groups.len()), (grouped, 2), "{case}");
    }
}

/// The rows of the three cluster tables, without the generation byte that
/// starts every key.
fn cluster_rows(main: &Env) -> Vec<(&'static str, Rows)> {
    rows_of(
        main,
        &["addr_clusters", "cluster_members", "cluster_day_rollups"],
    )
    .into_iter()
    .map(|(name, rows)| {
        let rows = rows
            .into_iter()
            .map(|(key, value)| (key[1..].to_vec(), value))
            .collect();
        (name, rows)
    })
    .collect()
}

#[test]
fn the_coinjoin_limit_is_a_setting_kept_with_the_groups() {
    // Four addresses into four outputs of one amount: a CoinJoin from 3 or
    // 4 on, not at 5.
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    sync(
        &main,
        &utxo,
        &candidate_chain(&[(0, 0), (1, 0), (2, 0), (3, 0)], 4, 0),
        50,
    );
    let grouped = |main: &Env| {
        ClustersDb::open(main)
            .unwrap()
            .members(&main.read_txn().unwrap())
            .unwrap()
            .len()
    };

    assert_eq!(current_coinjoin_min(&main).unwrap(), DEFAULT_COINJOIN_MIN);
    let Regrouped::New(five, 0) = regroup(&main, LIMIT, 5).unwrap() else {
        panic!("not grouped with nothing left out");
    };
    assert_eq!(five.coinjoin_min, 5);
    check(&main, five);
    assert_eq!(grouped(&main), 9);
    let at_five = cluster_rows(&main);

    let Regrouped::New(three, 1) = regroup(&main, LIMIT, 3).unwrap() else {
        panic!("not grouped again with the candidate left out");
    };
    assert_eq!((three.coinjoin_min, three.through), (3, five.through));
    check(&main, three);
    assert_eq!(grouped(&main), 7);
    assert_eq!(current_coinjoin_min(&main).unwrap(), 3, "a run keeps it");
    assert_eq!(
        regroup(&main, LIMIT, 3).unwrap(),
        Regrouped::Unchanged(three)
    );

    // Back to 5, the groups are those of the first grouping, in the other
    // generation.
    let Regrouped::New(again, 0) = regroup(&main, LIMIT, 5).unwrap() else {
        panic!("not grouped again at 5");
    };
    assert_eq!(again.generation, three.generation ^ 1);
    assert_eq!(cluster_rows(&main), at_five);
}

#[test]
fn a_regroup_at_another_limit_stopped_before_the_switch_keeps_the_old_one() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    let blocks = chain(220, 7);
    sync(&main, &utxo, &blocks[..180], 50);
    let Regrouped::New(old, _) = regroup(&main, LIMIT, 4).unwrap() else {
        panic!("no grouping");
    };
    let clean = all_rows(&main);

    // What a regroup at 3 leaves when it stops before its state is
    // written: rows of the other generation only.
    let clusters = ClustersDb::open(&main).unwrap();
    let mut wtxn = main.write_txn().unwrap();
    for id in 0..30 {
        let key = AddrClusterKey {
            generation: old.generation ^ 1,
            addr_id: AddrId(id),
        };
        clusters.put_addr(&mut wtxn, &key, ClusterId(0)).unwrap();
        let day = ClusterDayKey {
            generation: old.generation ^ 1,
            day: old.covered.unwrap(),
            cluster: ClusterId(id),
        };
        let value = DayRollupValue {
            as_input: 9,
            as_output: 9,
        };
        clusters.put_day(&mut wtxn, &day, &value).unwrap();
    }
    wtxn.commit().unwrap();
    assert_eq!(state(&main), Some(old), "the old state is current");

    // The next run regroups with the stored limit: nothing to group, and
    // the leftovers are gone.
    let stored = current_coinjoin_min(&main).unwrap();
    assert_eq!(stored, 4);
    assert_eq!(
        regroup(&main, LIMIT, stored).unwrap(),
        Regrouped::Unchanged(old)
    );
    assert_eq!(all_rows(&main), clean);

    // Leftovers again, then the chain grows: the new grouping keeps 4.
    let mut wtxn = main.write_txn().unwrap();
    let key = AddrClusterKey {
        generation: old.generation ^ 1,
        addr_id: AddrId(3),
    };
    clusters.put_addr(&mut wtxn, &key, ClusterId(0)).unwrap();
    wtxn.commit().unwrap();
    sync(&main, &utxo, &blocks, 50);
    let stored = current_coinjoin_min(&main).unwrap();
    let Regrouped::New(new, _) = regroup(&main, LIMIT, stored).unwrap() else {
        panic!("not grouped again");
    };
    assert_eq!(new.coinjoin_min, 4);
    assert!(new.through > old.through);
    check(&main, new);
}

#[test]
fn a_coinjoin_limit_under_two_is_refused_before_anything_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    sync(&main, &utxo, &chain(200, 9), 50);
    regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap();
    let before = all_rows(&main);
    for min in [0, 1] {
        assert!(matches!(
            regroup(&main, LIMIT, min),
            Err(ClusterError::CoinJoinMinTooSmall(m)) if m == min
        ));
    }
    assert_eq!(all_rows(&main), before);
}

#[test]
fn a_state_from_before_the_stored_limit_is_grouped_again() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    sync(&main, &utxo, &chain(200, 9), 50);
    let Regrouped::New(made, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };

    // The 13 bytes of the state before #22, of the other generation.
    let mut old = made.encode();
    old[0] ^= 1;
    let metadata = open_metadata(&main);
    let mut wtxn = main.write_txn().unwrap();
    metadata
        .put(&mut wtxn, b"clusters_state", &old[..13])
        .unwrap();
    wtxn.commit().unwrap();
    assert_eq!(state(&main), None, "it reads as no grouping");

    let Regrouped::New(again, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("not grouped again");
    };
    check(&main, again);
    // Nothing of either earlier generation is left.
    let generations: BTreeSet<u8> = rows_of(
        &main,
        &["addr_clusters", "cluster_members", "cluster_day_rollups"],
    )
    .into_iter()
    .flat_map(|(_, rows)| rows.into_iter().map(|(key, _)| key[0]))
    .collect();
    assert_eq!(generations, BTreeSet::from([again.generation]));
}

fn open_metadata(main: &Env) -> heed::Database<'_, Bytes, Bytes> {
    main.create_databases_and_commit(main.write_txn().unwrap(), |opener, wtxn| {
        opener
            .create_database::<Bytes, Bytes>(wtxn, Some("metadata"))
            .map(CommitOrAbort::<_, ()>::Commit)
    })
    .unwrap()
    .unwrap_commit()
}

#[test]
fn a_grouping_made_with_another_filter_is_made_again() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    sync(&main, &utxo, &chain(200, 9), 50);
    let Regrouped::New(made, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };

    let clusters = ClustersDb::open(&main).unwrap();
    let mut wtxn = main.write_txn().unwrap();
    let older = ClustersState { filter: 0, ..made };
    clusters.set_state(&mut wtxn, &older).unwrap();
    wtxn.commit().unwrap();

    let Regrouped::New(again, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("not made again");
    };
    assert_eq!(
        (again.filter, again.through),
        (FILTER_VERSION, made.through)
    );
    check(&main, again);
    assert_eq!(
        regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap(),
        Regrouped::Unchanged(again)
    );
}

#[test]
fn a_group_that_gets_a_smaller_id_takes_its_rollups_along() {
    let mut blocks = candidate_chain(&[(5, 1), (6, 1)], 1, 1);
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    sync(&main, &utxo, &blocks[..110], 50);
    let Regrouped::New(first, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };
    check(&main, first);
    let clusters = ClustersDb::open(&main).unwrap();
    let root_of = |main: &Env, id: AddrId| {
        let rtxn = main.read_txn().unwrap();
        clusters.cluster_of(&rtxn, id).unwrap().unwrap().cluster
    };
    // Owner 5's addresses are grouped. Find its id from the members.
    let rtxn = main.read_txn().unwrap();
    let before: BTreeSet<ClusterId> = clusters
        .members(&rtxn)
        .unwrap()
        .iter()
        .map(|(cluster, _)| *cluster)
        .collect();
    drop(rtxn);

    // A late transaction joins owner 2, an older address, to owner 6.
    let fund = &blocks[1].txdata[1];
    let late = tx(
        &[outpoint(fund, 2 + 20), outpoint(fund, 6 + 20)],
        vec![script(b"t")],
    );
    let late_block = block(vec![coinbase(500), late]);
    blocks.insert(110, late_block);
    for (height, block) in (0..).zip(&mut blocks) {
        block.header.time = 1_231_006_505 + height * 600;
    }
    sync(&main, &utxo, &blocks, 50);
    let Regrouped::New(second, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no new grouping");
    };
    check(&main, second);
    let rtxn = main.read_txn().unwrap();
    let after: BTreeSet<ClusterId> = clusters
        .members(&rtxn)
        .unwrap()
        .iter()
        .map(|(cluster, _)| *cluster)
        .collect();
    drop(rtxn);
    // The group of owners 5 and 6 now has owner 2's smaller id.
    let moved: Vec<_> = before.difference(&after).collect();
    assert_eq!(moved.len(), 1, "{before:?} {after:?}");
    let smaller = root_of(&main, AddrId(moved[0].0));
    assert!(smaller < *moved[0]);
}

#[test]
fn a_day_longer_than_one_read_is_counted_whole() {
    // 1,100 blocks on one day, more than one read transaction holds, then
    // a second day.
    let mut blocks = chain(1_250, 10);
    for (height, block) in (0..).zip(&mut blocks) {
        block.header.time = if height < 1_100 {
            1_231_027_200
        } else {
            1_231_027_200 + 86_400 + height
        };
    }
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    sync(&main, &utxo, &blocks, 500);
    let Regrouped::New(state, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };
    assert_eq!(state.covered, Some(Day(1_231_027_200 / 86_400)));
    check(&main, state);
}

#[test]
fn block_times_that_run_backwards_keep_their_days() {
    let base = 1_231_027_200;
    let mut blocks = chain(400, 11);
    for (height, block) in (0_u32..).zip(&mut blocks) {
        let mut time = base + height * 600;
        if height % 7 == 0 {
            time -= 7_200;
        }
        if height % 11 == 0 {
            time -= 43_000;
        }
        block.header.time = time;
    }
    // A block's day never goes back: a running maximum.
    let mut latest = 0;
    let days: Vec<Day> = blocks
        .iter()
        .map(|block| {
            latest = latest.max(block.header.time / 86_400);
            Day(latest)
        })
        .collect();

    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    sync(&main, &utxo, &blocks, 50);
    assert_eq!(block_days(&main), days);
    let Regrouped::New(state, _) = regroup(&main, LIMIT, DEFAULT_COINJOIN_MIN).unwrap() else {
        panic!("no grouping");
    };
    check(&main, state);
}
