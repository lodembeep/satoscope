//! The clusters (#27): addresses spent together, grouped after a sync.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use bitcoin::{Block, BlockHash, OutPoint, ScriptBuf};
use codec::primitives::{AddrId, Height};
use codec::records::blocks::BlockKey;
use codec::records::clusters::{AddrClusterKey, ClusterId, ClustersState};
use common::{block, coinbase, outpoint, script, tx};
use heed::types::Bytes;
use heed::{CommitOrAbort, Env};
use index::blocks::BlocksDb;
use index::clusters::ClustersDb;
use index::links::LinksDb;
use index::undo::UNDO_BLOCKS;
use ingest::block_source::BlockSource;
use ingest::clusters::{BYTES_PER_ADDRESS, ClusterError, FILTER_VERSION, Regrouped, regroup};
use ingest::memory::Memory;
use ingest::sync::Syncer;

const LIMIT: u64 = 1 << 30;

struct SliceSource<'a>(std::slice::Iter<'a, Block>);

impl BlockSource for SliceSource<'_> {
    type Error = Infallible;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        Ok(self.0.next().cloned())
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap() % n
    }
}

/// `len` blocks whose transactions spend one to three random coins each
/// and pay a few of 60 addresses, so groups form, grow and merge.
fn chain(len: u32, seed: u64) -> Vec<Block> {
    let mut random = Random(seed);
    let mut coins: Vec<OutPoint> = Vec::new();
    let mut blocks = Vec::new();

    for height in 0..len {
        let base = coinbase(height);
        let mut txs = vec![base.clone()];
        let mut made = vec![outpoint(&base, 1)];
        for _ in 0..random.below(4) {
            if coins.is_empty() {
                break;
            }
            let spent: Vec<OutPoint> = (0..=random.below(3).min(coins.len() - 1))
                .map(|_| coins.swap_remove(random.below(coins.len())))
                .collect();
            let outputs: Vec<ScriptBuf> = (0..=random.below(3))
                .map(|_| script(&[b'a', u8::try_from(random.below(60)).unwrap()]))
                .collect();
            let count = u32::try_from(outputs.len()).unwrap();
            let payment = tx(&spent, outputs);
            made.extend((0..count).map(|vout| outpoint(&payment, vout)));
            txs.push(payment);
        }
        coins.extend(made);

        let mut block = block(txs);
        block.header.time = 1_231_006_505 + height * 600;
        blocks.push(block);
    }

    blocks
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
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
    let syncer = Syncer::open(main, utxo, Memory::default()).unwrap();
    let start = blocks.len() - syncer.missing(&hashes).unwrap().len();
    let mut source = SliceSource(blocks[start..].iter());
    syncer
        .run(&mut source, batch_txs, &AtomicBool::new(false), |_, _| {})
        .unwrap();
}

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// Every row of the main environment's tables, by name.
fn all_rows(main: &Env) -> Vec<(&'static str, Rows)> {
    let names = [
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
        "metadata",
    ];
    let dbs: Vec<_> = names
        .iter()
        .map(|&name| {
            main.create_databases_and_commit(main.write_txn().unwrap(), |opener, wtxn| {
                opener
                    .create_database::<Bytes, Bytes>(wtxn, Some(name))
                    .map(CommitOrAbort::<_, ()>::Commit)
            })
            .unwrap()
            .unwrap_commit()
        })
        .collect();
    let rtxn = main.read_txn().unwrap();
    names
        .into_iter()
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
/// addresses then.
fn expected(main: &Env, through: Height) -> (Vec<u32>, u32) {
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
            if key.tx_index.0 == 0 {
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
    let (group, addresses) = expected(main, state.through);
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
        let Regrouped::New(first) = regroup(&main, LIMIT).unwrap() else {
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
        assert_eq!(regroup(&main, LIMIT).unwrap(), Regrouped::Unchanged(first));
        check(&main, first);

        sync(&main, &utxo, &blocks, 50);
        let Regrouped::New(second) = regroup(&main, LIMIT).unwrap() else {
            panic!("no new grouping");
        };
        assert_eq!(second.generation, 1);
        assert_eq!(second.through, Height(239 - UNDO_BLOCKS - 1));
        check(&main, second);

        sync(&main, &utxo, &chain(260, seed), 50);
        let Regrouped::New(third) = regroup(&main, LIMIT).unwrap() else {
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
    assert_eq!(regroup(&main, LIMIT).unwrap(), Regrouped::TooShort);
    assert_eq!(all_rows(&main), before);

    sync(&main, &utxo, &blocks, 50);
    let Regrouped::New(state) = regroup(&main, LIMIT).unwrap() else {
        panic!("no grouping");
    };
    assert_eq!(
        state.through,
        Height(0),
        "the tip less the undo depth, less one"
    );
}

#[test]
fn too_little_memory_is_refused_before_anything_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    let blocks = chain(220, 6);
    sync(&main, &utxo, &blocks[..180], 50);
    let Regrouped::New(old) = regroup(&main, LIMIT).unwrap() else {
        panic!("no grouping");
    };

    sync(&main, &utxo, &blocks, 50);
    let (_, addresses) = expected(&main, Height(219 - UNDO_BLOCKS - 1));
    let needed = u64::from(addresses) * BYTES_PER_ADDRESS;
    let before = all_rows(&main);
    let error = regroup(&main, needed - 1).unwrap_err();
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

    assert!(matches!(regroup(&main, needed), Ok(Regrouped::New(_))));
}

#[test]
fn a_grouping_stopped_part_way_leaves_the_old_one_readable() {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = open(dir.path());
    let blocks = chain(220, 7);
    sync(&main, &utxo, &blocks[..180], 50);
    let Regrouped::New(old) = regroup(&main, LIMIT).unwrap() else {
        panic!("no grouping");
    };
    sync(&main, &utxo, &blocks, 50);

    // The rows a grouping that stopped after its first commits left.
    let clusters = ClustersDb::open(&main).unwrap();
    let reads = |main: &Env| -> Vec<_> {
        let rtxn = main.read_txn().unwrap();
        (0..200)
            .map(|id| clusters.cluster_of(&rtxn, AddrId(id)).unwrap())
            .collect()
    };
    let before = reads(&main);
    let mut wtxn = main.write_txn().unwrap();
    for id in 0..30 {
        let key = AddrClusterKey {
            generation: old.generation ^ 1,
            addr_id: AddrId(id),
        };
        clusters.put_addr(&mut wtxn, &key, ClusterId(0)).unwrap();
    }
    wtxn.commit().unwrap();
    assert_eq!(reads(&main), before, "the old grouping reads the same");

    let Regrouped::New(new) = regroup(&main, LIMIT).unwrap() else {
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
        regroup(&main, LIMIT).unwrap();
        all_rows(&main)
            .into_iter()
            .filter(|(name, _)| ["addr_clusters", "cluster_members"].contains(name))
            .collect::<Vec<_>>()
    };
    let one = tables(7);
    assert_eq!(one.len(), 2);
    assert!(one.iter().all(|(_, rows)| !rows.is_empty()));
    assert_eq!(one, tables(1_000));
}
