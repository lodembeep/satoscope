//! Lifelines against the answers worked out from the blocks themselves.

mod common;

use std::collections::BTreeMap;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksEntry;
use codec::records::rollups::{Day, Level};
use common::{append, coinbase, index, random_chain, reader, script};
use engine::Engine;
use logs::LogError;
use query::QueryError;
use query::lifeline::{Appearance, MOST_MEMBERS, group_counts, group_lifeline, lifeline};
use testkit::chain::{Expected, coinjoins};

fn amount(side: &[LinksEntry], members: &[u32]) -> Option<u64> {
    side.iter()
        .filter(|entry| members.contains(&entry.addr_id.0))
        .map(|entry| entry.amount)
        .reduce(|a, b| a + b)
}

/// What `members` did together, by looking at every transaction.
fn search(expected: &Expected, members: &[u32]) -> Vec<Appearance> {
    let mut balance = 0;
    let mut found = Vec::new();
    for (height, block) in (0..).zip(&expected.blocks) {
        for (tx_index, row) in (0..).zip(&block.links) {
            let sent = amount(&row.inputs, members);
            let received = amount(&row.outputs, members);
            if sent.is_some() || received.is_some() {
                balance = balance + received.unwrap_or(0) - sent.unwrap_or(0);
                found.push(Appearance {
                    height: Height(height),
                    tx_index: TxIndex(tx_index),
                    sent,
                    received,
                    balance,
                });
            }
        }
    }
    found
}

#[test]
fn every_address_has_the_life_a_search_finds() {
    for seed in [1, 2] {
        let expected = Expected::of(&random_chain(seed));
        let dir = tempfile::tempdir().unwrap();
        index(dir.path(), &expected);
        let reader = reader(dir.path());

        let mut longest = 0;
        for id in 0..u32::try_from(expected.addresses.len()).unwrap() {
            let got: Vec<_> = lifeline(&reader, AddrId(id))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(got, search(&expected, &[id]), "address {id}");
            assert_eq!(
                got.last().map(|last| last.balance),
                expected.balances.get(&id).copied(),
                "balance {id}"
            );
            longest = longest.max(got.len());
        }
        // More than is read at a time.
        assert!(longest > 64, "{longest}");
        let past = AddrId(u32::try_from(expected.addresses.len()).unwrap());
        assert_eq!(lifeline(&reader, past).unwrap().count(), 0);
    }
}

#[test]
fn a_group_has_one_life_with_each_transaction_once() {
    let expected = Expected::of(&coinjoins().0);
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &expected);
    let mut reader = reader(dir.path());

    let mut groups = BTreeMap::<u32, Vec<u32>>::new();
    let (_, found) = reader.grouping().unwrap().unwrap();
    let covered = found.files().covered.unwrap();
    for id in 0..u32::try_from(expected.addresses.len()).unwrap() {
        let group = found.group_of(AddrId(id)).unwrap();
        groups.entry(group.0).or_default().push(id);
    }
    assert!(groups.values().any(|members| members.len() > 10));
    assert!(groups.values().any(|members| members.len() == 1));

    for (&group, members) in &groups {
        // Any member stands for its group.
        let asked = AddrId(*members.last().unwrap());
        let got: Vec<_> = group_lifeline(&reader, asked)
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(got, search(&expected, members), "group {group}");
    }

    // A transaction counts once a side, on the days that are covered.
    for level in [Level::Day, Level::Month] {
        for (group, members) in groups.iter().step_by(7) {
            let mut want = BTreeMap::<Day, (u32, u32)>::new();
            for tx in search(&expected, members) {
                let day = Day(expected.blocks[tx.height.0 as usize].day);
                if day <= covered {
                    let sum = want.entry(level.start(day)).or_default();
                    sum.0 += u32::from(tx.sent.is_some());
                    sum.1 += u32::from(tx.received.is_some());
                }
            }
            let got: BTreeMap<_, _> = group_counts(&mut reader, AddrId(members[0]), level)
                .unwrap()
                .into_iter()
                .map(|(day, value)| (day, (value.as_input, value.as_output)))
                .collect();
            assert_eq!(got, want, "group {group}");
        }
    }
}

#[test]
fn a_group_too_large_is_refused_and_still_counted() {
    // One transaction spends a coin of each of too many addresses.
    let many = u32::try_from(MOST_MEMBERS).unwrap() + 1;
    let paid = (0..many).map(|n| (script(&format!("m{n}")), 10)).collect();
    let first = coinbase(0, paid);
    let coins: Vec<_> = (0..many)
        .map(|vout| common::outpoint(&first, vout))
        .collect();
    let joined = common::tx(&coins, vec![(script("all"), 10)]);
    let mut blocks = vec![vec![first], vec![coinbase(1, Vec::new()), joined]];
    blocks.extend((2..400).map(|height| vec![coinbase(height, vec![(script("miner"), 50)])]));
    let expected = Expected::of(&common::chain(blocks));
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &expected);
    let mut reader = reader(dir.path());

    let refused = group_lifeline(&reader, AddrId(5)).err().unwrap();
    assert!(
        matches!(
            refused,
            QueryError::LargeGroup {
                group: 0,
                most: MOST_MEMBERS
            }
        ),
        "{refused}"
    );
    let counts = group_counts(&mut reader, AddrId(5), Level::Year).unwrap();
    let counts: Vec<_> = counts
        .iter()
        .map(|(_, row)| (row.as_input, row.as_output))
        .collect();
    assert_eq!(counts, [(1, 1)]);
}

#[test]
fn groups_are_asked_for_only_once_there_are_some() {
    let expected = Expected::of(&random_chain(3)[..20]);
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &expected);
    let mut reader = reader(dir.path());
    let refused = group_lifeline(&reader, AddrId(0)).err().unwrap();
    assert!(matches!(refused, QueryError::NotGrouped), "{refused}");
    let refused = group_counts(&mut reader, AddrId(0), Level::Day).unwrap_err();
    assert!(matches!(refused, QueryError::NotGrouped), "{refused}");
}

#[test]
fn a_reorg_ends_a_lifeline_with_an_error() {
    let miner = |height| vec![coinbase(height, vec![(script("miner"), 50)])];
    let expected = Expected::of(&common::chain((0..300).map(miner).collect()));
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
    append(&mut engine, &expected);

    let reader = reader(dir.path());
    let mut life = lifeline(&reader, AddrId(0)).unwrap();
    assert_eq!(life.next().unwrap().unwrap().height, Height(0));
    engine.cut_to(Height(290)).unwrap();
    // Some were read before the reorg. Nothing after it is given.
    let rest: Vec<_> = life.collect();
    assert!(rest.len() < 100, "{}", rest.len());
    let (last, before) = rest.split_last().unwrap();
    assert!(before.iter().all(Result::is_ok));
    assert!(
        matches!(
            last,
            Err(QueryError::Index(engine::Error::Logs(LogError::Reorged)))
        ),
        "{last:?}"
    );
}
