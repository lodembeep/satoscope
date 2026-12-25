//! Walks over an index, against a chain drawn by hand and a plain search.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use codec::primitives::AddrId;
use common::{coinbase, index, outpoint, random_chain, reader, script, tx};
use engine::Reader;
use ingest::block_source::{BlockSource, FixtureBlockSource};
use query::find;
use query::lifeline::lifeline;
use query::walk::{Cut, Direction, Limit, WalkLimits, WalkResult, walk, walk_group};
use testkit::chain::{Expected, coinjoins};

const WIDE: WalkLimits = WalkLimits {
    hops: u32::MAX,
    fan_out: usize::MAX,
    txs: usize::MAX,
    nodes: usize::MAX,
    dust: 0,
};

fn id(reader: &Reader, name: &str) -> AddrId {
    find(reader, &script(name)).unwrap().unwrap()
}

type Hop = (&'static str, u32);
type Link = (&'static str, &'static str);

/// The names of a walk's addresses by hop, and of its links.
fn named(reader: &Reader, names: &[&'static str], walk: &WalkResult) -> (Vec<Hop>, Vec<Link>) {
    let name = |addr_id| {
        *names
            .iter()
            .find(|name| id(reader, name) == addr_id)
            .unwrap()
    };
    (
        walk.nodes
            .iter()
            .map(|node| (name(node.addr_id), node.hop))
            .collect(),
        walk.edges
            .iter()
            .map(|edge| (name(edge.from), name(edge.to)))
            .collect(),
    )
}

#[test]
fn both_ways_are_right_on_a_chain_drawn_by_hand() {
    // The miners m and n pay a. a pays b and gets change. b and c together
    // pay d, and an output that only holds dust pays e.
    let first = coinbase(0, vec![(script("m"), 5_000), (script("c"), 700)]);
    let second = coinbase(1, vec![(script("n"), 5_000)]);
    let to_a = tx(
        &[outpoint(&first, 0), outpoint(&second, 0)],
        vec![(script("a"), 9_000)],
    );
    let to_b = tx(
        &[outpoint(&to_a, 0)],
        vec![(script("b"), 4_000), (script("a"), 5_000)],
    );
    let to_d = tx(
        &[outpoint(&to_b, 0), outpoint(&first, 1)],
        vec![(script("d"), 4_000), (script("e"), 100)],
    );
    let expected = Expected::of(&common::chain(vec![
        vec![first],
        vec![second],
        vec![coinbase(2, Vec::new()), to_a, to_b, to_d],
    ]));
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &expected);
    let reader = reader(dir.path());
    let names = ["m", "n", "a", "b", "c", "d", "e"];
    assert_eq!(find(&reader, &script("nobody")).unwrap(), None);

    let up = walk(&reader, id(&reader, "d"), Direction::Ancestors, &WIDE).unwrap();
    let (nodes, edges) = named(&reader, &names, &up);
    assert_eq!(
        nodes,
        [("d", 0), ("b", 1), ("c", 1), ("a", 2), ("m", 3), ("n", 3)]
    );
    assert_eq!(
        edges,
        [("b", "d"), ("c", "d"), ("a", "b"), ("m", "a"), ("n", "a")]
    );
    assert!(up.truncation.is_empty());
    // The link names its transaction.
    assert_eq!((up.edges[0].height.0, up.edges[0].tx_index.0), (2, 3));

    let limits = WalkLimits { hops: 2, ..WIDE };
    let down = walk(&reader, id(&reader, "m"), Direction::Inheritors, &limits).unwrap();
    let (nodes, edges) = named(&reader, &names, &down);
    assert_eq!(nodes, [("m", 0), ("a", 1), ("b", 2)]);
    assert_eq!(edges, [("m", "a"), ("a", "b")]);

    // Each limit says what it left out, and where.
    let b = id(&reader, "b");
    let cut_by = |limits: WalkLimits, from: &str, direction| {
        let walk = walk(&reader, id(&reader, from), direction, &limits).unwrap();
        let (nodes, _) = named(&reader, &names, &walk);
        (nodes, walk.truncation.cuts)
    };
    let cut = |limit, addr_id, skipped| {
        [Cut {
            limit,
            addr_id,
            skipped,
            more: false,
        }]
    };
    let (nodes, cuts) = cut_by(WalkLimits { dust: 546, ..WIDE }, "b", Direction::Inheritors);
    assert_eq!(nodes, [("b", 0), ("d", 1)]);
    assert_eq!(cuts, cut(Limit::Dust, b, 1));
    let (nodes, cuts) = cut_by(
        WalkLimits { fan_out: 1, ..WIDE },
        "b",
        Direction::Inheritors,
    );
    assert_eq!(nodes, [("b", 0), ("d", 1)]);
    assert_eq!(cuts, cut(Limit::FanOut, b, 1));
    // Its first transaction only pays it.
    let (nodes, cuts) = cut_by(WalkLimits { txs: 1, ..WIDE }, "b", Direction::Inheritors);
    assert_eq!(nodes, [("b", 0)]);
    assert_eq!(cuts, cut(Limit::Txs, b, 1));
}

#[test]
fn the_committed_chain_has_no_link() {
    // By hand: eleven blocks with a coinbase each. The first pays the genesis
    // key, and the ten others one address, 50 BTC each.
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ingest/fixtures/regtest-chain.hex"
    );
    let mut source = FixtureBlockSource::open(path).unwrap();
    let blocks: Vec<_> = std::iter::from_fn(|| source.next_block().unwrap()).collect();
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(&blocks));
    let reader = reader(dir.path());
    assert_eq!(reader.next_addr_id().unwrap(), AddrId(2));

    for (id, coins) in [(0, 1), (1, 10)] {
        let life: Vec<_> = lifeline(&reader, AddrId(id))
            .unwrap()
            .map(|tx| {
                let tx = tx.unwrap();
                (tx.height.0, tx.sent, tx.received, tx.balance)
            })
            .collect();
        let want: Vec<_> = (0..coins)
            .map(|n| {
                let coin = 50 * 100_000_000;
                (n + id, None, Some(coin), u64::from(n + 1) * coin)
            })
            .collect();
        assert_eq!(life, want);
        for direction in [Direction::Ancestors, Direction::Inheritors] {
            let got = walk(&reader, AddrId(id), direction, &WIDE).unwrap();
            assert_eq!((got.nodes.len(), got.edges.len()), (1, 0));
            assert!(got.truncation.is_empty());
        }
    }
}

#[test]
fn a_walk_from_a_large_group_says_what_it_left_out() {
    let expected = Expected::of(&common::large_group(12_000));
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &expected);
    let reader = reader(dir.path());
    let limits = WalkLimits::default();

    let up = walk_group(&reader, AddrId(0), Direction::Ancestors, &limits).unwrap();
    assert_eq!(up.nodes.len(), 500);
    let starts = Cut {
        limit: Limit::Nodes,
        addr_id: AddrId(499),
        skipped: 10_000,
        more: true,
    };
    assert_eq!(up.truncation.cuts, [starts]);
    // All of them paid one address.
    let down = walk_group(&reader, AddrId(0), Direction::Inheritors, &limits).unwrap();
    assert_eq!((down.nodes.len(), down.edges.len()), (501, 500));
    assert_eq!(down.truncation.cuts, [starts]);
}

/// Every address next to another, and the links, by looking at every
/// transaction: from who spent to who was paid.
fn links(expected: &Expected) -> BTreeSet<(u32, u32)> {
    let rows = expected.blocks.iter().flat_map(|block| &block.links);
    rows.flat_map(|row| {
        let from = row.inputs.iter().map(|entry| entry.addr_id.0);
        from.flat_map(|from| row.outputs.iter().map(move |to| (from, to.addr_id.0)))
    })
    .filter(|(from, to)| from != to)
    .collect()
}

/// The hop of each address that `starts` reach within `hops`.
fn search(
    links: &BTreeSet<(u32, u32)>,
    starts: &[u32],
    direction: Direction,
    hops: u32,
) -> BTreeMap<u32, u32> {
    let mut next = BTreeMap::<u32, Vec<u32>>::new();
    for &(from, to) in links {
        match direction {
            Direction::Ancestors => next.entry(to).or_default().push(from),
            Direction::Inheritors => next.entry(from).or_default().push(to),
        }
    }
    let mut found: BTreeMap<u32, u32> = starts.iter().map(|&start| (start, 0)).collect();
    for hop in 0..hops {
        let edge: Vec<u32> = found
            .iter()
            .filter(|(_, at)| **at == hop)
            .map(|(&id, _)| id)
            .collect();
        for to in edge.iter().filter_map(|id| next.get(id)).flatten() {
            found.entry(*to).or_insert(hop + 1);
        }
    }
    found
}

/// Panics unless the walk is what [`search`] finds.
fn check(
    links: &BTreeSet<(u32, u32)>,
    starts: &[u32],
    direction: Direction,
    hops: u32,
    got: &WalkResult,
) {
    let want = search(links, starts, direction, hops);
    let nodes: BTreeMap<u32, u32> = got
        .nodes
        .iter()
        .map(|node| (node.addr_id.0, node.hop))
        .collect();
    assert_eq!(nodes.len(), got.nodes.len(), "an address is there twice");
    assert_eq!(nodes, want);

    // Every link of the addresses that were not at the last hop, once.
    let edges: BTreeSet<_> = got
        .edges
        .iter()
        .map(|edge| (edge.from.0, edge.to.0))
        .collect();
    assert_eq!(edges.len(), got.edges.len(), "a link is there twice");
    let near = |&(from, to): &(u32, u32)| match direction {
        Direction::Ancestors => to,
        Direction::Inheritors => from,
    };
    let inside = |link: &&(u32, u32)| want.get(&near(link)).is_some_and(|&hop| hop < hops);
    assert_eq!(edges, links.iter().filter(inside).copied().collect());
    assert!(got.truncation.is_empty());
}

#[test]
fn walks_find_what_a_search_finds() {
    let expected = Expected::of(&random_chain(4));
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &expected);
    let reader = reader(dir.path());
    let links = links(&expected);

    let mut farthest = 0;
    let addresses = u32::try_from(expected.addresses.len()).unwrap();
    // A walk over the whole chain is slow without optimizations.
    for id in (0..addresses).step_by(40) {
        for direction in [Direction::Ancestors, Direction::Inheritors] {
            for hops in [1, 2, 30] {
                let limits = WalkLimits { hops, ..WIDE };
                let got = walk(&reader, AddrId(id), direction, &limits).unwrap();
                check(&links, &[id], direction, hops, &got);
                farthest = farthest.max(got.nodes.last().unwrap().hop);
            }
        }
    }
    assert!(farthest > 3, "{farthest}");
}

#[test]
fn limits_hold_and_the_same_walk_gives_the_same_answer() {
    let expected = Expected::of(&random_chain(5));
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &expected);
    let reader = reader(dir.path());
    let links = links(&expected);
    let limits = WalkLimits {
        hops: 4,
        fan_out: 3,
        txs: 5,
        nodes: 20,
        dust: 0,
    };

    let mut seen = BTreeSet::new();
    for id in 0..u32::try_from(expected.addresses.len()).unwrap() {
        for direction in [Direction::Ancestors, Direction::Inheritors] {
            let got = walk(&reader, AddrId(id), direction, &limits).unwrap();
            assert_eq!(got, walk(&reader, AddrId(id), direction, &limits).unwrap());
            assert!(got.nodes.len() <= 20 && got.nodes.last().unwrap().hop <= 4);
            let mut taken = BTreeMap::<u32, usize>::new();
            for edge in &got.edges {
                assert!(links.contains(&(edge.from.0, edge.to.0)));
                let near = match direction {
                    Direction::Ancestors => edge.to,
                    Direction::Inheritors => edge.from,
                };
                *taken.entry(near.0).or_default() += 1;
            }
            assert!(taken.values().all(|&taken| taken <= 3));
            // Whatever is missing is said.
            let whole = search(&links, &[id], direction, 4);
            if got.nodes.len() < whole.len() {
                assert!(!got.truncation.is_empty(), "address {id}");
            }
            seen.extend(got.truncation.cuts.iter().map(|cut| cut.limit as u8));
        }
    }
    let all = [Limit::FanOut, Limit::Txs, Limit::Nodes].map(|limit| limit as u8);
    assert_eq!(seen, BTreeSet::from(all));
}

#[test]
fn a_group_is_walked_from_all_its_addresses() {
    let expected = Expected::of(&coinjoins().0);
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &expected);
    let reader = reader(dir.path());
    let links = links(&expected);

    let (_, groups) = reader.grouping().unwrap().unwrap();
    let mut members = BTreeMap::<u32, Vec<u32>>::new();
    for id in 0..u32::try_from(expected.addresses.len()).unwrap() {
        members
            .entry(groups.group_of(AddrId(id)).unwrap().0)
            .or_default()
            .push(id);
    }
    let limits = WalkLimits { hops: 2, ..WIDE };
    for starts in members.values() {
        for direction in [Direction::Ancestors, Direction::Inheritors] {
            let got = walk_group(&reader, AddrId(starts[0]), direction, &limits).unwrap();
            check(&links, starts, direction, 2, &got);
        }
    }
}
