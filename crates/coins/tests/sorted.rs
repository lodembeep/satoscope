//! The coins and balances over the real tables of the `sorted` crate.

use std::collections::BTreeMap;
use std::path::Path;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksKey;
use codec::records::utxo::{UtxoKey, UtxoValue};
use coins::{BalancesOnDisk, CoinStore, CoinsOnDisk, Error, Section};

type Coins = CoinStore<CoinsOnDisk, BalancesOnDisk>;

/// A budget with room left over for the tables of these tests.
const ROOMY: u64 = 256 << 20;

/// What the list keeps: the height to replay from, and the section's bytes.
type Stored = (Height, Vec<u8>);

fn open(dir: &Path, stored: Option<&Stored>, budget: u64) -> Result<Coins, Error> {
    let section = stored.map_or_else(Section::empty, |(replay_from, bytes)| {
        Section::from_bytes(*replay_from, bytes).unwrap()
    });

    Coins::open(dir, &section, budget, 100)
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
            made: LinksKey {
                height: Height(n / 20),
                tx_index: TxIndex(n % 20),
            },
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

/// Saves, merges and restarts over 30 blocks, and checks what is read back.
fn run(budget: u64) {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), None, budget).unwrap();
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
            let section = store.section().unwrap();
            stored = Some((section.replay_from, section.to_bytes()));
            store.committed(&section).unwrap();
        }
        if height % 7 == 0 && height > 0 {
            drop(store);
            store = open(dir.path(), stored.as_ref(), budget).unwrap();
            let from = store.section().unwrap().replay_from.0;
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

#[test]
fn any_budget_gives_the_coins_of_a_plain_map() {
    // No room for filters, and room for everything.
    for budget in [Coins::needs(600, 17, 100).min, ROOMY] {
        run(budget);
    }
}

#[test]
fn the_budget_can_change_while_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), None, ROOMY).unwrap();
    let [created, spent] = block(0);
    store.apply(Height(0), &created, &spent).unwrap();

    let buffers = 2 * store.buffer_room();
    let Err(Error::BudgetTooSmall { needed, .. }) = store.set_budget(buffers - 1) else {
        panic!("less than the buffers");
    };
    assert_eq!(needed, buffers);

    // Nothing left for the tables: the save is refused and keeps the coins.
    store.set_budget(buffers).unwrap();
    let Err(Error::BudgetTooSmall { needed, .. }) = store.flush() else {
        panic!("no room to save");
    };
    store.set_budget(needed).unwrap();
    store.flush().unwrap();
    for &(key, coin) in &created {
        assert_eq!(store.get(&key).unwrap(), Some(coin));
    }
}

/// Merges run on their own thread across several saves, and are installed
/// in the store or in a save that has the tables.
#[test]
fn merges_run_beside_saves() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), None, ROOMY).unwrap();
    let mut unspent = BTreeMap::new();
    let mut merging: Option<std::thread::JoinHandle<_>> = None;
    let mut installed = [0, 0, 0];

    for height in 0..60 {
        let [created, spent] = block(height);
        store.apply(Height(height), &created, &spent).unwrap();
        unspent.extend(created);
        for (key, _) in spent {
            unspent.remove(&key);
        }

        let mut save = store.freeze().unwrap();
        save.write().unwrap();
        // In turns, the finished merge goes into the save, into the store
        // while the save is out, and into the store once it is back.
        let into = height % 3;
        if into < 2
            && let Some(thread) = merging.take()
        {
            let merged = thread.join().unwrap();
            if into == 0 {
                save.install(merged).unwrap();
            } else {
                store.install(merged).unwrap();
            }
            installed[into as usize] += 1;
        }
        save.committed(&save.section().unwrap()).unwrap();
        store.finish(save);
        if into == 2
            && let Some(thread) = merging.take()
        {
            store.install(thread.join().unwrap()).unwrap();
            let section = store.section().unwrap();
            store.committed(&section).unwrap();
            installed[2] += 1;
        }
        if merging.is_none()
            && let Some(merge) = store.prepare_merge().unwrap()
        {
            merging = Some(std::thread::spawn(move || merge.run().unwrap()));
        }

        for n in 0..height * 20 + 20 {
            assert_eq!(store.get(&key(n)).unwrap(), unspent.get(&key(n)).copied());
        }
    }
    assert!(installed.iter().all(|&count| count > 0), "{installed:?}");
    drop(merging);
    store.verify(64).unwrap();
}

/// A merge that finishes while a save has the tables goes in when they are
/// back. An error there, other than a lack of room, is not lost.
#[test]
#[cfg_attr(windows, ignore = "Windows renames no folder whose files are open")]
fn a_held_merge_that_cannot_go_in_is_told_at_the_next_save() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("store");
    let away = root.path().join("away");
    let mut store = open(&dir, None, ROOMY).unwrap();
    let mut height = 0;
    let merge = loop {
        let [created, spent] = block(height);
        store.apply(Height(height), &created, &spent).unwrap();
        store.flush().unwrap();
        height += 1;
        if let Some(merge) = store.prepare_merge().unwrap() {
            break merge;
        }
        assert!(height < 100, "no merge to run");
    };
    let merged = merge.run().unwrap();

    let mut save = store.freeze().unwrap();
    save.write().unwrap();
    store.install(merged).unwrap();
    save.committed(&save.section().unwrap()).unwrap();
    // The folders are gone when the merge is put in.
    std::fs::rename(&dir, &away).unwrap();
    store.finish(save);
    std::fs::rename(&away, &dir).unwrap();

    assert!(matches!(store.freeze(), Err(Error::Table(_))));
    // Told once: the store saves on.
    store.flush().unwrap();
}

/// Each save is written and merged on another thread. Blocks go on, and
/// every coin reads right all the while.
#[test]
fn blocks_go_on_while_a_save_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), None, ROOMY).unwrap();
    let mut unspent = BTreeMap::new();
    let mut writing: Option<std::thread::JoinHandle<_>> = None;

    for height in 0..30 {
        let [created, spent] = block(height);
        store.apply(Height(height), &created, &spent).unwrap();
        unspent.extend(created);
        for (key, _) in spent {
            unspent.remove(&key);
        }

        if let Some(thread) = writing.take() {
            // Read in a loop until the save is done, and once after.
            loop {
                let done = thread.is_finished();
                for n in 0..height * 20 + 20 {
                    assert_eq!(store.get(&key(n)).unwrap(), unspent.get(&key(n)).copied());
                }
                if done {
                    break;
                }
            }
            store.finish(thread.join().unwrap());
            for n in 0..height * 20 + 20 {
                assert_eq!(store.get(&key(n)).unwrap(), unspent.get(&key(n)).copied());
            }
        }

        let mut save = store.freeze().unwrap();
        assert!(store.saving_bytes() > 0);
        writing = Some(std::thread::spawn(move || {
            save.write().unwrap();
            while save.merge_step().unwrap() {}
            save.committed(&save.section().unwrap()).unwrap();
            save
        }));
    }
    store.finish(writing.take().unwrap().join().unwrap());
    store.verify(64).unwrap();
    assert_eq!(store.saving_bytes(), 0);
}

#[test]
fn a_budget_that_cannot_hold_the_indexes_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), None, ROOMY).unwrap();
    let [created, spent] = block(0);
    store.apply(Height(0), &created, &spent).unwrap();
    store.flush().unwrap();
    let section = store.section().unwrap();
    let stored = (section.replay_from, section.to_bytes());
    drop(store);

    let Err(Error::BudgetTooSmall { needed, .. }) = open(dir.path(), Some(&stored), 100) else {
        panic!("100 bytes hold no buffer");
    };
    open(dir.path(), Some(&stored), needed).unwrap();
}

#[test]
fn files_the_section_does_not_name_are_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(dir.path(), None, ROOMY).unwrap();
    let [created, spent] = block(0);
    store.apply(Height(0), &created, &spent).unwrap();
    // Written, but the crash comes before the list is.
    store.flush().unwrap();
    drop(store);

    let files = || std::fs::read_dir(dir.path().join("coins")).unwrap().count();
    assert_ne!(files(), 0);
    let mut store = open(dir.path(), None, ROOMY).unwrap();
    assert_eq!(files(), 0);
    store.apply(Height(0), &created, &spent).unwrap();
}

#[test]
fn what_is_wanted_is_never_below_the_minimum() {
    for size in [0, 1, 1_000_000, 200_000_000] {
        let needs = Coins::needs(size, size / 3, 1_000_000);

        assert!(needs.min <= needs.wanted);
    }
}

/// At the smallest budget that opens, every merge that is due can run
/// beside a save.
#[test]
fn the_smallest_budget_leaves_room_for_a_merge() {
    let dir = tempfile::tempdir().unwrap();
    let Err(Error::BudgetTooSmall { needed, .. }) = open(dir.path(), None, 0) else {
        panic!("coins in no memory");
    };
    let mut store = open(dir.path(), None, needed).unwrap();
    let mut merges = 0;
    for height in 0..30 {
        let [created, spent] = block(height);
        store.apply(Height(height), &created, &spent).unwrap();
        store.flush().unwrap();
        while let Some(merge) = store.prepare_merge().unwrap() {
            store.install(merge.run().unwrap()).unwrap();
            merges += 1;
        }
        let section = store.section().unwrap();
        store.committed(&section).unwrap();
    }
    assert!(merges > 0);
    store.verify(64).unwrap();
    assert!(needed <= Coins::needs(600, 17, 100).min);
}
