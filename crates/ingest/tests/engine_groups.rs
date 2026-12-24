//! The groups a run and `regroup` make in the engine, against a plain
//! search of the chain: addresses spent together (#27), but not through a
//! likely `CoinJoin` (#28). The engine's own tests cover how it builds them.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use bitcoin::{Block, ScriptBuf};
use codec::coinjoin::{DEFAULT_COINJOIN_MIN, is_likely_coinjoin};
use codec::primitives::AddrId;
use codec::records::rollups::{Day, Level};
use common::engine::{linked, reader, sync, tables};
use common::{block, coinbase, outpoint, random_chain, script, tx, tx_paying};
use ingest::follow::{Grouped, regroup_engine};
use ingest::memory::Memory;
use testkit::chain::Expected;

/// The last block of a grouping is this far below the tip.
const BELOW_TIP: usize = 101;

/// Each address's group, by its smallest member, after the blocks of
/// `chain` up to `through`: a plain search.
fn search(expected: &Expected, through: usize, coinjoin_min: u32) -> Vec<u32> {
    let mut group: Vec<u32> = (0..expected.blocks[through + 1].first_addr_id).collect();
    for block in &expected.blocks[..=through] {
        for row in block.links.iter().skip(1) {
            let amounts: Vec<u64> = row.outputs.iter().map(|entry| entry.amount).collect();
            if is_likely_coinjoin(row.inputs.len(), &amounts, coinjoin_min) {
                continue;
            }
            for other in row.inputs.iter().skip(1) {
                let a = group[row.inputs[0].addr_id.0 as usize];
                let b = group[other.addr_id.0 as usize];
                for one in &mut group {
                    if *one == a.max(b) {
                        *one = a.min(b);
                    }
                }
            }
        }
    }
    group
}

/// Checks the folder's groups, and what each did, against [`search`].
/// Returns how many addresses are in a group of two or more.
fn check(dir: &Path, chain: &[Block], coinjoin_min: u32) -> usize {
    let expected = Expected::of(chain);
    let through = chain.len() - 1 - BELOW_TIP;
    let group = search(&expected, through, coinjoin_min);
    let mut reader = reader(dir);
    let (listed, groups) = reader.grouping().unwrap().expect("grouped");
    assert_eq!(listed.through.0 as usize, through);
    assert_eq!(listed.coinjoin_min, coinjoin_min);
    for (id, &root) in (0..).zip(&group) {
        assert_eq!(groups.group_of(AddrId(id)).unwrap(), AddrId(root), "{id}");
    }

    // A group counts a transaction once a side, up to the last day that
    // both the days and the grouping reach.
    let counted = (expected.closed().unwrap() as usize).min(through);
    let covered = expected.blocks[counted + 1].day - 1;
    let mut want = BTreeMap::<u32, (u32, u32)>::new();
    for block in expected.blocks[..=through]
        .iter()
        .filter(|b| b.day <= covered)
    {
        for (number, row) in block.links.iter().enumerate() {
            let side = |entries: &[codec::records::links::LinksEntry]| -> BTreeSet<u32> {
                let root = |id: u32| group.get(id as usize).copied().unwrap_or(id);
                entries.iter().map(|entry| root(entry.addr_id.0)).collect()
            };
            if number != 0 {
                for id in side(&row.inputs) {
                    want.entry(id).or_default().0 += 1;
                }
            }
            for id in side(&row.outputs) {
                want.entry(id).or_default().1 += 1;
            }
        }
    }
    let mut got = BTreeMap::<u32, (u32, u32)>::new();
    let first = expected.blocks[0].day;
    let mut day = Level::Year.start(Day(first));
    while day.0 <= covered {
        let rows = reader.group_bucket(Level::Year, day).unwrap().unwrap();
        for row in rows {
            let (id, value) = row.unwrap();
            let sum = got.entry(id.0).or_default();
            sum.0 += value.as_input;
            sum.1 += value.as_output;
        }
        day = Level::Year.next(day);
    }
    assert_eq!(got, want);

    let mut size = BTreeMap::<u32, usize>::new();
    for &root in &group {
        *size.entry(root).or_default() += 1;
    }
    size.values().filter(|&&size| size > 1).sum()
}

fn regroup(dir: &Path, coinjoin_min: Option<u32>) -> Grouped {
    regroup_engine(dir, &Memory::default(), coinjoin_min).unwrap()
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

#[tokio::test(flavor = "multi_thread")]
async fn a_run_groups_what_a_search_finds_and_again_as_the_chain_grows() {
    let blocks = linked(random_chain(260, 1));
    let dir = tempfile::tempdir().unwrap();
    for len in [180, 260] {
        sync(dir.path(), &blocks[..len]).await.unwrap();
        assert!(check(dir.path(), &blocks[..len], DEFAULT_COINJOIN_MIN) > 0);
    }

    // The same bytes as a folder that saw the whole chain at once.
    let whole = tempfile::tempdir().unwrap();
    sync(whole.path(), &blocks).await.unwrap();
    assert_eq!(tables(dir.path()), tables(whole.path()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_chain_reorgs_can_reach_is_not_grouped() {
    let blocks = linked(random_chain(u32::try_from(BELOW_TIP).unwrap(), 5));
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks).await.unwrap();
    assert!(reader(dir.path()).grouping().unwrap().is_none());
    assert_eq!(regroup(dir.path(), None), Grouped::TooShort);
}

/// Coins spent (owner, which), equal outputs, other outputs, transactions
/// skipped, addresses grouped.
type Case = (&'static [(u32, u32)], u8, u8, u64, usize);

#[tokio::test(flavor = "multi_thread")]
async fn a_likely_coinjoin_joins_nothing_and_is_counted() {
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
        let blocks = linked(candidate_chain(spent, equal, others));
        let dir = tempfile::tempdir().unwrap();
        sync(dir.path(), &blocks).await.unwrap();
        let case = format!("{} coins, {equal} equal outputs", spent.len());
        assert_eq!(
            check(dir.path(), &blocks, DEFAULT_COINJOIN_MIN),
            grouped,
            "{case}"
        );
        // Grouped again from nothing at the same limit, it says what it
        // left out.
        regroup(dir.path(), Some(100));
        let Grouped::New { coinjoins, .. } = regroup(dir.path(), Some(DEFAULT_COINJOIN_MIN)) else {
            panic!("not grouped again");
        };
        assert_eq!(coinjoins, want_skipped, "{case}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_coinjoin_limit_is_a_setting_kept_with_the_groups() {
    // Four addresses into four outputs of one amount: a CoinJoin from 3 or
    // 4 on, not at 5.
    let blocks = linked(candidate_chain(&[(0, 0), (1, 0), (2, 0), (3, 0)], 4, 0));
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks).await.unwrap();
    assert_eq!(check(dir.path(), &blocks, 5), 9);
    let at_five = tables(dir.path());

    assert!(matches!(
        regroup(dir.path(), Some(3)),
        Grouped::New {
            coinjoins: 1,
            coinjoin_min: 3,
            ..
        }
    ));
    assert_eq!(check(dir.path(), &blocks, 3), 7);
    // Asked for none, or for the same, it is kept, and so it is by a run.
    assert!(matches!(regroup(dir.path(), None), Grouped::Unchanged(_)));
    assert!(matches!(
        regroup(dir.path(), Some(3)),
        Grouped::Unchanged(_)
    ));
    sync(dir.path(), &blocks).await.unwrap();
    assert_eq!(check(dir.path(), &blocks, 3), 7);

    // Under 2 is refused, and changes nothing.
    let at_three = tables(dir.path());
    for min in [0, 1] {
        assert!(regroup_engine(dir.path(), &Memory::default(), Some(min)).is_err());
    }
    assert_eq!(tables(dir.path()), at_three);

    regroup(dir.path(), Some(5));
    assert_eq!(tables(dir.path()), at_five);
}
