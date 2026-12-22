//! The coins and balances over the real tables of the `sorted` crate.

use std::collections::BTreeMap;
use std::path::Path;

use codec::primitives::{AddrId, Height};
use codec::records::utxo::{UtxoKey, UtxoValue};
use coins::{CoinStore, Section, needs};
use sorted::{Fixed, Options, Store};

type Coins = CoinStore<Store<Fixed<36, 12>>, Store<Fixed<4, 8>>>;

fn open(dir: &Path, section: Option<&(Height, Vec<u8>)>) -> Coins {
    let section = section.map_or(
        Section {
            replay_from: Height(0),
            coins: Vec::new(),
            balances: Vec::new(),
        },
        |(replay_from, bytes)| Section::from_bytes(*replay_from, bytes).unwrap(),
    );
    let coins = Store::open(&dir.join("coins"), &section.coins, Options::hashes()).unwrap();
    let balances = Store::open(&dir.join("balances"), &section.balances, Options::ids()).unwrap();

    CoinStore::new(coins, balances, section.replay_from, needs(100).wanted).unwrap()
}

fn key(n: u32) -> UtxoKey {
    let mut txid = [0; 32];
    // Spread over the slices, which the first byte of a txid picks.
    txid[0] = n.to_le_bytes()[0].wrapping_mul(37);
    txid[1..5].copy_from_slice(&n.to_be_bytes());
    UtxoKey { txid, vout: 0 }
}

/// Block `height` creates 20 coins and spends every other one of the block
/// before it.
fn block(height: u32) -> [Vec<(UtxoKey, UtxoValue)>; 2] {
    let coin = |n: u32| {
        let value = UtxoValue {
            addr_id: AddrId(n % 17),
            amount: u64::from(n) + 1,
        };
        (key(n), value)
    };
    let created = (height * 20..height * 20 + 20).map(coin).collect();
    let spent = match height.checked_sub(1) {
        Some(before) => (before * 20..before * 20 + 20)
            .step_by(2)
            .map(coin)
            .collect(),
        None => Vec::new(),
    };
    [created, spent]
}

#[test]
fn saved_merged_and_reopened_coins_are_those_of_a_plain_map() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), None);
    let mut unspent = BTreeMap::new();
    let mut stored = None;

    for height in 0..30 {
        let [created, spent] = block(height);
        store.apply(Height(height), &created, &spent).unwrap();
        unspent.extend(created);
        for (key, _) in spent {
            unspent.remove(&key);
        }

        // Save every other block, and restart now and then from the last
        // section, which leaves a block to replay.
        if height % 2 == 0 {
            store.flush().unwrap();
            while store.merge_step().unwrap() {}
            let section = store.section();
            stored = Some((section.replay_from, section.to_bytes()));
            store.committed(&section).unwrap();
        }
        if height % 7 == 0 && height > 0 {
            drop(store);
            store = open(dir.path(), stored.as_ref());
            let from = store.section().replay_from.0;
            for replayed in from..=height {
                let [created, spent] = block(replayed);
                store.apply(Height(replayed), &created, &spent).unwrap();
            }
        }
    }

    store.flush().unwrap();
    store.verify(64).unwrap();
    let mut balances = BTreeMap::new();
    for n in 0..30 * 20 {
        assert_eq!(store.get(&key(n)).unwrap(), unspent.get(&key(n)).copied());
    }
    for coin in unspent.values() {
        *balances.entry(coin.addr_id).or_insert(0) += coin.amount;
    }
    for addr_id in (0..17).map(AddrId) {
        let expected = balances.get(&addr_id).copied().unwrap_or(0);
        assert_eq!(store.balance(addr_id).unwrap(), expected);
    }
}
