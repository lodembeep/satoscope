//! Walks over an index, against chains drawn by hand and a plain search.

mod common;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use bitcoin::{Block, OutPoint, ScriptBuf};
use codec::primitives::{AddrId, Height, TxIndex};
use common::{coinbase, index, outpoint, random_chain, reader, script, tx};
use engine::Reader;
use ingest::block_source::{BlockSource, FixtureBlockSource};
use query::find;
use query::walk::{At, Cut, Direction, Limit, TxAt, WalkLimits, WalkResult, walk, walk_group};
use testkit::chain::{Expected, coinjoins};

const WIDE: WalkLimits = WalkLimits {
    hops: u32::MAX,
    fan_out: usize::MAX,
    txs: usize::MAX,
    nodes: usize::MAX,
    dust: 0,
};

fn indexed(chain: &[Block]) -> (tempfile::TempDir, Reader) {
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(chain));
    let reader = reader(dir.path());

    (dir, reader)
}

fn id(reader: &Reader, name: &str) -> AddrId {
    find(reader, &script(name)).unwrap().unwrap()
}

fn at(height: u32, tx_index: u32) -> TxAt {
    (Height(height), TxIndex(tx_index))
}

/// The names of a walk's addresses by hop.
fn named(reader: &Reader, names: &[&'static str], walk: &WalkResult) -> Vec<(&'static str, u32)> {
    let name = |addr_id| {
        *names
            .iter()
            .find(|name| id(reader, name) == addr_id)
            .unwrap()
    };
    walk.nodes
        .iter()
        .map(|node| (name(node.addr_id), node.hop))
        .collect()
}

/// The transactions of a walk and their hops.
fn txs(walk: &WalkResult) -> Vec<(TxAt, u32)> {
    walk.txs.iter().map(|tx| (tx.at, tx.hop)).collect()
}

/// The coins of a walk: made, spent, what each was worth.
fn coins(walk: &WalkResult) -> Vec<(TxAt, TxAt, u64)> {
    let coins = walk.coins.iter();
    coins
        .map(|coin| (coin.made, coin.spent, coin.amount))
        .collect()
}

#[test]
fn change_back_to_the_same_address_is_no_hop() {
    // Alice pays Bob from a coin of 1,000,000 and gets the rest back, then
    // pays Carol with it.
    let first = coinbase(0, vec![(script("alice"), 1_000_000)]);
    let to_bob = tx(
        &[outpoint(&first, 0)],
        vec![(script("bob"), 300_000), (script("alice"), 700_000)],
    );
    let to_carol = tx(&[outpoint(&to_bob, 1)], vec![(script("carol"), 700_000)]);
    let bob_pays = tx(&[outpoint(&to_bob, 0)], vec![(script("dan"), 300_000)]);
    let (_dir, reader) = indexed(&common::chain(vec![
        vec![first],
        vec![coinbase(1, Vec::new()), to_bob],
        vec![coinbase(2, Vec::new()), to_carol, bob_pays],
    ]));
    let names = ["alice", "bob", "carol", "dan"];
    let limits = WalkLimits { hops: 1, ..WIDE };

    // From the coinbase's side: Carol is as near as Bob, Dan is a hop further.
    let down = walk(
        &reader,
        id(&reader, "alice"),
        Direction::Inheritors,
        &limits,
    )
    .unwrap();
    assert_eq!(
        named(&reader, &names, &down),
        [("alice", 0), ("bob", 1), ("carol", 1)]
    );
    assert_eq!(txs(&down)[..2], [(at(1, 1), 0), (at(2, 1), 0)]);
    assert!(down.truncation.is_empty());

    // Back from Carol: the change leads on to where Alice's money came from.
    let up = walk(&reader, id(&reader, "carol"), Direction::Ancestors, &limits).unwrap();
    assert_eq!(named(&reader, &names, &up), [("carol", 0), ("alice", 1)]);
    assert_eq!(txs(&up), [(at(2, 1), 0), (at(1, 1), 0), (at(0, 0), 1)]);
    assert_eq!(
        coins(&up),
        [
            (at(1, 1), at(2, 1), 700_000),
            (at(0, 0), at(1, 1), 1_000_000)
        ]
    );
}

#[test]
fn a_coin_is_followed_and_not_every_payment_of_its_address() {
    // b is paid by a and later by z, and pays c with the first coin only.
    let first = coinbase(0, vec![(script("a"), 1_000_000)]);
    let second = coinbase(1, vec![(script("z"), 2_000_000)]);
    let from_a = tx(&[outpoint(&first, 0)], vec![(script("b"), 1_000_000)]);
    let from_z = tx(&[outpoint(&second, 0)], vec![(script("b"), 2_000_000)]);
    let to_c = tx(&[outpoint(&from_a, 0)], vec![(script("c"), 1_000_000)]);
    let (_dir, reader) = indexed(&common::chain(vec![
        vec![first],
        vec![second],
        vec![coinbase(2, Vec::new()), from_a],
        vec![coinbase(3, Vec::new()), from_z],
        vec![coinbase(4, Vec::new()), to_c],
    ]));

    let up = walk(&reader, id(&reader, "c"), Direction::Ancestors, &WIDE).unwrap();
    assert_eq!(
        named(&reader, &["a", "b", "c", "z"], &up),
        [("c", 0), ("b", 1), ("a", 2)]
    );
}

#[test]
fn dust_takes_no_place_from_a_payment() {
    // Two outputs of dust before the one that counts.
    let first = coinbase(0, vec![(script("a"), 200_000_000)]);
    let paid = tx(
        &[outpoint(&first, 0)],
        vec![
            (script("d"), 100),
            (script("e"), 100),
            (script("b"), 100_000_000),
        ],
    );
    let (_dir, reader) = indexed(&common::chain(vec![
        vec![first],
        vec![coinbase(1, Vec::new()), paid],
    ]));
    let limits = WalkLimits {
        fan_out: 2,
        dust: 546,
        ..WIDE
    };

    let down = walk(&reader, id(&reader, "a"), Direction::Inheritors, &limits).unwrap();
    assert_eq!(
        named(&reader, &["a", "b", "d", "e"], &down),
        [("a", 0), ("b", 1)]
    );
    assert_eq!(
        down.truncation.cuts,
        [Cut {
            limit: Limit::Dust,
            at: At::Tx(at(1, 1)),
            skipped: 2,
            more: false
        }]
    );
}

#[test]
fn unspent_coins_take_no_place_from_one_that_was_spent() {
    // a pays b, c and d, and only d pays on.
    let first = coinbase(0, vec![(script("a"), 1_000_000)]);
    let paid = tx(
        &[outpoint(&first, 0)],
        vec![
            (script("b"), 100_000),
            (script("c"), 100_000),
            (script("d"), 800_000),
        ],
    );
    let on = tx(&[outpoint(&paid, 2)], vec![(script("e"), 800_000)]);
    let (_dir, reader) = indexed(&common::chain(vec![
        vec![first],
        vec![coinbase(1, Vec::new()), paid],
        vec![coinbase(2, Vec::new()), on],
    ]));
    let limits = WalkLimits { fan_out: 1, ..WIDE };

    let down = walk(&reader, id(&reader, "a"), Direction::Inheritors, &limits).unwrap();
    assert_eq!(
        named(&reader, &["a", "b", "c", "d", "e"], &down),
        [("a", 0), ("b", 1), ("d", 1), ("e", 2)]
    );
    assert_eq!(coins(&down), [(at(1, 1), at(2, 1), 800_000)]);
}

#[test]
fn each_limit_says_what_it_left_out_and_where() {
    // a pays b and c, and is paid once more later.
    let first = coinbase(0, vec![(script("a"), 1_000_000)]);
    let second = coinbase(1, vec![(script("a"), 1_000_000)]);
    let paid = tx(
        &[outpoint(&first, 0)],
        vec![(script("b"), 400_000), (script("c"), 600_000)],
    );
    let again = tx(&[outpoint(&second, 0)], vec![(script("d"), 1_000_000)]);
    let (_dir, reader) = indexed(&common::chain(vec![
        vec![first],
        vec![second],
        vec![coinbase(2, Vec::new()), paid, again],
    ]));
    let a = id(&reader, "a");
    let cut_by = |limits| {
        let walk = walk(&reader, a, Direction::Inheritors, &limits).unwrap();
        (walk.nodes.len(), walk.truncation.cuts)
    };
    let cut = |limit, at| {
        [Cut {
            limit,
            at,
            skipped: 1,
            more: false,
        }]
    };

    let (nodes, cuts) = cut_by(WalkLimits { fan_out: 1, ..WIDE });
    assert_eq!(
        (nodes, cuts),
        (3, cut(Limit::FanOut, At::Tx(at(2, 1))).to_vec())
    );
    // Its history is the two coinbases, then the two payments.
    let (nodes, cuts) = cut_by(WalkLimits { txs: 3, ..WIDE });
    assert_eq!((nodes, cuts), (3, cut(Limit::Txs, At::Address(a)).to_vec()));
    let (nodes, cuts) = cut_by(WalkLimits { nodes: 2, ..WIDE });
    assert_eq!(
        (nodes, cuts),
        (3, cut(Limit::Nodes, At::Address(a)).to_vec())
    );
}

#[test]
fn the_committed_chain_has_no_coin_between_transactions() {
    // By hand: eleven blocks with a coinbase each. The first pays the genesis
    // key, and the ten others one address. Nothing is spent.
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ingest/fixtures/regtest-chain.hex"
    );
    let mut source = FixtureBlockSource::open(path).unwrap();
    let blocks: Vec<_> = std::iter::from_fn(|| source.next_block().unwrap()).collect();
    let (_dir, reader) = indexed(&blocks);
    assert_eq!(reader.next_addr_id().unwrap(), AddrId(2));

    for (id, paid) in [(0, 1), (1, 10)] {
        for (direction, starts) in [(Direction::Ancestors, paid), (Direction::Inheritors, 0)] {
            let got = walk(&reader, AddrId(id), direction, &WIDE).unwrap();
            assert_eq!(
                (got.nodes.len(), got.txs.len(), got.coins.len()),
                (1, starts, 0)
            );
            assert!(got.truncation.is_empty());
        }
    }
}

#[test]
fn a_walk_from_a_large_group_says_what_it_left_out() {
    let (_dir, reader) = indexed(&common::large_group(12_000));
    let limits = WalkLimits::default();
    let starts = Cut {
        limit: Limit::Nodes,
        at: At::Address(AddrId(499)),
        skipped: 10_000,
        more: true,
    };

    let up = walk_group(&reader, AddrId(0), Direction::Ancestors, &limits).unwrap();
    assert_eq!((up.nodes.len(), up.txs.len()), (500, 1));
    assert_eq!(up.truncation.cuts, [starts]);
    // All of them paid one address, in one transaction.
    let down = walk_group(&reader, AddrId(0), Direction::Inheritors, &limits).unwrap();
    assert_eq!((down.nodes.len(), down.txs.len()), (501, 1));
    assert_eq!(down.truncation.cuts, [starts]);
}

/// The coins of a chain as its blocks alone tell it.
#[derive(Default)]
struct Coins {
    /// Every coin that was spent: made, spent, address, worth.
    spent: Vec<(TxAt, TxAt, u32, u64)>,
    /// What each transaction paid: address and worth.
    paid: BTreeMap<TxAt, Vec<(u32, u64)>>,
    /// The addresses each transaction spent a coin of.
    spenders: BTreeMap<TxAt, BTreeSet<u32>>,
}

impl Coins {
    fn of(chain: &[Block], reader: &Reader) -> Self {
        let id = |script: &ScriptBuf| find(reader, script).unwrap().unwrap().0;
        let mut unspent = HashMap::<OutPoint, (TxAt, u32, u64)>::new();
        let mut coins = Self::default();
        for (height, block) in (0..).zip(chain) {
            for (tx_index, tx) in (0..).zip(&block.txdata) {
                let here = at(height, tx_index);
                if tx_index != 0 {
                    for input in &tx.input {
                        let (made, addr, amount) = unspent.remove(&input.previous_output).unwrap();
                        coins.spent.push((made, here, addr, amount));
                        coins.spenders.entry(here).or_default().insert(addr);
                    }
                }
                let txid = tx.compute_txid();
                for (vout, output) in (0..).zip(&tx.output) {
                    if output.script_pubkey.is_op_return() {
                        continue;
                    }
                    let (addr, amount) = (id(&output.script_pubkey), output.value.to_sat());
                    coins.paid.entry(here).or_default().push((addr, amount));
                    // A repeated coinbase makes the earlier coin unspendable.
                    unspent.insert(OutPoint::new(txid, vout), (here, addr, amount));
                }
            }
        }

        coins
    }

    /// Whether a coin of `addr` that `made` made is change.
    fn change(&self, made: TxAt, addr: u32) -> bool {
        self.spenders
            .get(&made)
            .is_some_and(|spent| spent.contains(&addr))
    }

    /// Compares a walk from `starts` with what a plain search finds.
    fn check(&self, starts: &[u32], direction: Direction, hops: u32, got: &WalkResult) {
        let back = direction == Direction::Ancestors;
        // The transactions that paid a start, or that a start spent in.
        let mut found: BTreeMap<TxAt, u32> = if back {
            let paid = self.paid.iter();
            paid.filter(|(_, paid)| paid.iter().any(|(addr, _)| starts.contains(addr)))
                .map(|(&tx, _)| (tx, 0))
                .collect()
        } else {
            let spenders = self.spenders.iter();
            spenders
                .filter(|(_, spent)| starts.iter().any(|addr| spent.contains(addr)))
                .map(|(&tx, _)| (tx, 0))
                .collect()
        };
        // Until nothing gets nearer.
        loop {
            let mut nearer = false;
            for &(made, spent, addr, _) in &self.spent {
                let (from, to) = if back { (spent, made) } else { (made, spent) };
                let Some(&hop) = found.get(&from) else {
                    continue;
                };
                let there = hop + u32::from(!self.change(made, addr));
                if hop < hops && found.get(&to).is_none_or(|&known| there < known) {
                    found.insert(to, there);
                    nearer = true;
                }
            }
            if !nearer {
                break;
            }
        }
        let got_txs: BTreeMap<TxAt, u32> = txs(got).into_iter().collect();
        assert_eq!(got_txs.len(), got.txs.len(), "a transaction is there twice");
        assert_eq!(got_txs, found);

        // Every coin of the transactions under the last hop, once.
        let looked = |tx: TxAt| found.get(&tx).is_some_and(|&hop| hop < hops);
        let mut want = BTreeMap::new();
        let mut addresses: BTreeMap<u32, u32> = starts.iter().map(|&addr| (addr, 0)).collect();
        let mut reach = |addr, hop: u32| {
            let known = addresses.entry(addr).or_insert(hop);
            *known = (*known).min(hop);
        };
        for &(made, spent, addr, amount) in &self.spent {
            let near = if back { spent } else { made };
            if looked(near) {
                *want.entry((made, spent, addr)).or_insert(0) += amount;
                if back {
                    reach(addr, found[&near] + 1);
                }
            }
        }
        if !back {
            for (tx, paid) in &self.paid {
                if looked(*tx) {
                    for &(addr, _) in paid {
                        reach(addr, found[tx] + 1);
                    }
                }
            }
        }
        let got_coins: BTreeMap<_, _> = got
            .coins
            .iter()
            .map(|coin| ((coin.made, coin.spent, coin.addr_id.0), coin.amount))
            .collect();
        assert_eq!(got_coins.len(), got.coins.len(), "a coin is there twice");
        assert_eq!(got_coins, want);
        let got_addresses: BTreeMap<u32, u32> = got
            .nodes
            .iter()
            .map(|node| (node.addr_id.0, node.hop))
            .collect();
        assert_eq!(
            got_addresses.len(),
            got.nodes.len(),
            "an address is there twice"
        );
        assert_eq!(got_addresses, addresses);
        assert!(got.truncation.is_empty());
    }
}

#[test]
fn walks_find_what_a_search_finds() {
    let chain = random_chain(4);
    let (_dir, reader) = indexed(&chain);
    let coins = Coins::of(&chain, &reader);

    let mut farthest = 0;
    // A walk over the whole chain is slow without optimizations.
    for id in (0..reader.next_addr_id().unwrap().0).step_by(40) {
        for direction in [Direction::Ancestors, Direction::Inheritors] {
            for hops in [1, 2, 30] {
                let limits = WalkLimits { hops, ..WIDE };
                let got = walk(&reader, AddrId(id), direction, &limits).unwrap();
                coins.check(&[id], direction, hops, &got);
                farthest = farthest.max(got.txs.iter().map(|tx| tx.hop).max().unwrap_or(0));
            }
        }
    }
    assert!(farthest > 3, "{farthest}");
}

#[test]
fn limits_hold_and_the_same_walk_gives_the_same_answer() {
    let chain = random_chain(5);
    let (_dir, reader) = indexed(&chain);
    let limits = WalkLimits {
        hops: 4,
        fan_out: 2,
        txs: 5,
        nodes: 20,
        dust: 0,
    };

    let mut seen = BTreeSet::new();
    for id in 0..reader.next_addr_id().unwrap().0 {
        for direction in [Direction::Ancestors, Direction::Inheritors] {
            let got = walk(&reader, AddrId(id), direction, &limits).unwrap();
            assert_eq!(got, walk(&reader, AddrId(id), direction, &limits).unwrap());
            assert!(got.txs.len() <= 20 && got.txs.iter().all(|tx| tx.hop <= 4));
            let mut taken = BTreeMap::<TxAt, usize>::new();
            for coin in &got.coins {
                let near = match direction {
                    Direction::Ancestors => coin.spent,
                    Direction::Inheritors => coin.made,
                };
                *taken.entry(near).or_default() += 1;
            }
            assert!(taken.values().all(|&taken| taken <= 2));
            seen.extend(got.truncation.cuts.iter().map(|cut| cut.limit as u8));
        }
    }
    let all = [Limit::FanOut, Limit::Txs, Limit::Nodes].map(|limit| limit as u8);
    assert_eq!(seen, BTreeSet::from(all));
}

#[test]
fn a_group_is_walked_from_all_its_addresses() {
    let chain = coinjoins().0;
    let (_dir, reader) = indexed(&chain);
    let coins = Coins::of(&chain, &reader);

    let (_, groups) = reader.grouping().unwrap().unwrap();
    let mut members = BTreeMap::<u32, Vec<u32>>::new();
    for id in 0..reader.next_addr_id().unwrap().0 {
        members
            .entry(groups.group_of(AddrId(id)).unwrap().0)
            .or_default()
            .push(id);
    }
    let limits = WalkLimits { hops: 2, ..WIDE };
    for starts in members.values() {
        for direction in [Direction::Ancestors, Direction::Inheritors] {
            let got = walk_group(&reader, AddrId(starts[0]), direction, &limits).unwrap();
            coins.check(starts, direction, 2, &got);
        }
    }
}
