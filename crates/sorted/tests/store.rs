use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::Result;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::threads::{ThreadsKey, ThreadsValue};
use proptest::prelude::*;
use sorted::{Error, FAN_IN, Fixed, FixedTable, History, Options, Snapshot, Store, Table};

/// Small enough for a few hundred rows to make many blocks and files, in a
/// few slices of 16 ids.
fn small() -> Options {
    Options {
        shift: 4,
        ram_bytes: u64::MAX,
        block_bytes: 64,
        file_bytes: 2048,
        ..Options::ids()
    }
}

/// As `small`, with filters and slices picked by the first key byte.
fn hashed(ram_bytes: u64) -> Options {
    Options {
        shift: 30,
        ram_bytes,
        block_bytes: 64,
        file_bytes: 2048,
        ..Options::hashes()
    }
}

type Coins = Fixed<36, 12>;
type Model = BTreeMap<ThreadsKey, ThreadsValue>;

fn key(addr_id: u32, height: u32) -> ThreadsKey {
    ThreadsKey {
        addr_id: AddrId(addr_id),
        height: Height(height),
        tx_index: TxIndex(height % 3),
    }
}

/// The rows of save number `save`: one for each address picked, at a height
/// after that of every earlier save.
fn batch(save: u32, addresses: impl IntoIterator<Item = u32>) -> Model {
    addresses
        .into_iter()
        .map(|addr_id| {
            let balance = u64::from(addr_id) << (save % 40);
            (key(addr_id, save), ThreadsValue { balance })
        })
        .collect()
}

fn coin(number: u32) -> [u8; 36] {
    let mut key = [0; 36];
    key[..4].copy_from_slice(&number.wrapping_mul(2_654_435_761).to_be_bytes());
    key[32..].copy_from_slice(&number.to_be_bytes());
    key
}

fn commit<T: Table>(store: &mut Store<T>) -> Result<Vec<u8>> {
    let section = store.section();
    store.committed(&section)?;
    Ok(section)
}

fn check(store: &Store<History>, model: &Model, addresses: u32) -> Result<()> {
    let all = store.rows()?.collect::<Result<Vec<_>, _>>()?;
    assert!(all.iter().copied().eq(model.iter().map(|(&k, &v)| (k, v))));

    for addr_id in 0..addresses {
        let history = store
            .history(AddrId(addr_id))?
            .collect::<Result<Vec<_>, _>>()?;
        let expected: Vec<_> = model
            .iter()
            .filter(|(key, _)| key.addr_id.0 == addr_id)
            .map(|(&k, &v)| (k, v))
            .collect();
        assert_eq!(history, expected);
        assert_eq!(store.last(AddrId(addr_id))?, expected.last().copied());
    }
    store.verify()?;
    Ok(())
}

fn size(dir: &Path) -> Result<u64> {
    let mut size = 0;
    for entry in fs::read_dir(dir)? {
        size += entry?.metadata()?.len();
    }
    Ok(size)
}

/// The files of the table. Other programs on Windows may put a
/// `<name>.SORTED.tmp` beside one for a moment, which is not one of them.
fn files(dir: &Path) -> Result<usize> {
    let mut count = 0;
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        count += usize::from(!name.to_string_lossy().ends_with(".SORTED.tmp"));
    }

    Ok(count)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Saves, merge steps and reopens in any order read as one sorted map,
    /// with files with and without filters mixed, and the filters in memory
    /// or not.
    #[test]
    fn a_history_reads_as_one_map(
        saves in prop::collection::vec(
            (
                prop::collection::btree_set(0_u32..60, 0..50),
                0_usize..4,
                any::<bool>(),
                any::<bool>(),
            ),
            1..30,
        ),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut options = small();
        let mut store = Store::<History>::open(dir.path(), &[], options).unwrap();
        let mut model = Model::new();

        for (save, (addresses, steps, reopen, filter)) in (0..).zip(saves) {
            // From here on, files are written with a filter, or without one.
            let reopen = reopen || filter != options.filter;
            options.filter = filter;
            if reopen {
                let section = store.section();
                drop(store);
                store = Store::open(dir.path(), &section, options).unwrap();
                store.sweep().unwrap();
            }
            let rows = batch(save, addresses);
            model.extend(rows.clone());
            store.flush(rows).unwrap();
            commit(&mut store).unwrap();
            for _ in 0..steps {
                store.merge_step().unwrap();
                commit(&mut store).unwrap();
            }
            check(&store, &model, 60).unwrap();
            // Without the filters.
            store.set_ram_bytes(store.index_bytes()).unwrap();
            check(&store, &model, 60).unwrap();
            store.set_ram_bytes(u64::MAX).unwrap();
        }
    }

    /// Puts, overwrites and deletes, with and without filters in memory.
    #[test]
    fn a_fixed_table_reads_as_a_map_and_the_newest_row_wins(
        saves in prop::collection::vec(
            (prop::collection::btree_map(0_u32..80, any::<bool>(), 0..40), 0_usize..3),
            1..30,
        ),
        ram_bytes in prop_oneof![Just(24_000_u64), Just(32_000), Just(u64::MAX)],
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::<Coins>::open(dir.path(), &[], hashed(ram_bytes)).unwrap();
        let mut model = BTreeMap::new();

        for (save, (changes, steps)) in (0_u32..).zip(saves) {
            let mut rows = BTreeMap::new();
            for (number, put) in changes {
                let value = put.then(|| [u8::try_from(save).unwrap(); 12]);
                rows.insert(coin(number), value);
                match value {
                    Some(value) => model.insert(coin(number), value),
                    None => model.remove(&coin(number)),
                };
            }
            store.flush(rows).unwrap();
            commit(&mut store).unwrap();
            for _ in 0..steps {
                store.merge_step().unwrap();
                commit(&mut store).unwrap();
            }

            for number in 0..90 {
                prop_assert_eq!(store.get(&coin(number)).unwrap(), model.get(&coin(number)).copied());
            }
            let mut all = Vec::new();
            FixedTable::for_each(&store, |key, value| all.push((*key, *value))).unwrap();
            prop_assert!(all.into_iter().eq(model.iter().map(|(&k, &v)| (k, v))));
            store.verify().unwrap();
            for file in fs::read_dir(dir.path()).unwrap() {
                let bytes = file.unwrap().metadata().unwrap().len();
                prop_assert!(bytes <= hashed(u64::MAX).file_bytes);
            }
        }
    }
}

#[test]
fn of_a_key_stored_twice_every_read_gives_the_newer_row() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<History>::open(dir.path(), &[], small())?;
    let key = key(1, 5);
    for balance in [10, 20] {
        store.flush([(key, ThreadsValue { balance })])?;
    }

    let newer = (key, ThreadsValue { balance: 20 });
    assert_eq!(store.last(AddrId(1))?, Some(newer));
    let history = store.history(AddrId(1))?.collect::<Result<Vec<_>, _>>()?;
    assert_eq!(history, [newer]);
    Ok(())
}

#[test]
fn a_range_ends_where_it_is_asked_to() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<History>::open(dir.path(), &[], small())?;
    let model = batch(0, 0..60);
    store.flush(model.clone())?;

    for (from, to) in [(3, 3), (10, 40), (15, 16), (59, 200), (70, 90)] {
        let found = store
            .range(key(from, 0), key(to, 0))?
            .collect::<Result<Vec<_>, _>>()?;
        let expected = model.range(key(from, 0)..=key(to, 0));
        assert!(found.into_iter().eq(expected.map(|(&k, &v)| (k, v))));
    }
    assert!(store.range(key(40, 0), key(2, 0))?.next().is_none());
    Ok(())
}

#[test]
fn merges_keep_runs_few_files_small_and_spare_space_to_a_slice() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<History>::open(dir.path(), &[], small())?;
    let mut model = Model::new();
    let mut largest = 0;

    for save in 0..70 {
        let rows = batch(save, (0..80).map(|n| n * 3 + save % 3));
        model.extend(rows.clone());
        store.flush(rows)?;
        commit(&mut store)?;

        loop {
            let before = size(dir.path())?;
            if !store.merge_step()? {
                break;
            }
            // Before the replaced files are deleted is when most is on disk.
            // 240 addresses are 15 slices, so one is a small part of it all.
            let after = size(dir.path())?;
            if save > 40 {
                assert!(after - before < before / 8, "{before} to {after}");
            }
            commit(&mut store)?;
        }
        for file in fs::read_dir(dir.path())? {
            largest = largest.max(file?.metadata()?.len());
        }
        // No slice keeps more than FAN_IN - 1 runs of each of its levels.
        assert!(files(dir.path())? <= 15 * (FAN_IN - 1) * 4);
    }

    assert!(largest <= small().file_bytes);
    assert!(largest > small().file_bytes / 2, "the cap was never near");
    check(&store, &model, 240)
}

#[test]
fn deletes_are_dropped_once_nothing_older_is_left() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<Coins>::open(dir.path(), &[], hashed(u64::MAX))?;
    let keys = || (0..50).map(coin).collect::<std::collections::BTreeSet<_>>();
    store.flush(keys().into_iter().map(|key| (key, Some([1; 12]))))?;
    for _ in 1..FAN_IN {
        store.flush(keys().into_iter().map(|key| (key, None)))?;
    }
    while store.merge_step()? {}
    commit(&mut store)?;

    assert_eq!(files(dir.path())?, 0);
    assert_eq!(store.get(&coin(1))?, None);
    Ok(())
}

#[test]
fn a_snapshot_reads_the_same_after_the_table_has_changed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<Coins>::open(dir.path(), &[], hashed(u64::MAX))?;
    for _ in 0..FAN_IN {
        store.flush([(coin(1), Some([1; 12]))])?;
    }
    let snapshot = store.snapshot();
    store.flush([(coin(1), None)])?;
    while store.merge_step()? {}
    commit(&mut store)?;

    assert_eq!(store.get(&coin(1))?, None);
    // Its files are deleted by now, and still open.
    let reader = std::thread::spawn(move || snapshot.get(&coin(1)));
    assert_eq!(reader.join().expect("no panic")?, Some([1; 12]));
    Ok(())
}

/// A crash after a flush or a merge, before the new section was stored.
#[test]
fn the_stored_section_opens_until_the_new_one_is_committed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<History>::open(dir.path(), &[], small())?;
    let mut model = Model::new();
    for save in 0..4 {
        let rows = batch(save, 0..100);
        model.extend(rows.clone());
        store.flush(rows)?;
    }
    let stored = commit(&mut store)?;

    store.flush(batch(4, 0..100))?;
    assert!(store.merge_step()?);
    assert!(store.merge_step()?);
    // Files the stored section names stay, even after committed and sweep.
    store.committed(&stored)?;
    store.sweep()?;
    drop(store);
    fs::write(dir.path().join("00000000000000ff.sorted.tmp"), b"half")?;
    fs::write(dir.path().join("other"), b"not ours")?;

    let mut store = Store::<History>::open(dir.path(), &stored, small())?;
    store.sweep()?;
    check(&store, &model, 100)?;
    let kept = files(dir.path())?;
    assert!(store.merge_step()?);
    check(&store, &model, 100)?;
    assert!(files(dir.path())? > kept);
    assert!(dir.path().join("other").exists());
    assert!(!dir.path().join("00000000000000ff.sorted.tmp").exists());
    Ok(())
}

#[test]
fn bad_rows_are_refused_and_change_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<History>::open(dir.path(), &[], small())?;
    let row = |addr_id| (key(addr_id, 1), ThreadsValue { balance: 1 });
    let empty = store.section();

    for rows in [vec![row(2), row(1)], vec![row(1), row(1)]] {
        assert!(matches!(store.flush(rows), Err(Error::Unsorted)));
    }
    // Also when the two are in different files, or slices.
    let mut rows: Vec<_> = (0..500).map(row).collect();
    rows.push(row(0));
    assert!(matches!(store.flush(rows), Err(Error::Unsorted)));
    assert_eq!(store.section(), empty);
    store.flush([])?;
    assert_eq!(store.section(), empty);
    store.sweep()?;
    assert_eq!(files(dir.path())?, 0);

    // The same through the trait: all or nothing, and empty is fine.
    let coins = tempfile::tempdir()?;
    let mut store = Store::<Coins>::open(coins.path(), &[], hashed(u64::MAX))?;
    FixedTable::flush(&mut store, [(coin(1), Some([1; 12]))])?;
    let before = store.section();
    FixedTable::flush(&mut store, [])?;
    // The bad row is in a later slice than rows already written.
    let mut rows: Vec<_> = (2..200).map(|n| (coin(n), Some([2; 12]))).collect();
    rows.sort_unstable();
    rows.last_mut().expect("rows").1 = Some([0xFF; 12]);
    let marker = FixedTable::flush(&mut store, rows);
    assert!(matches!(marker, Err(Error::Marker)));
    assert_eq!(store.section(), before);
    assert_eq!(store.get(&coin(2))?, None);
    Ok(())
}

#[test]
fn a_section_that_does_not_fit_is_refused() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<History>::open(dir.path(), &[], small())?;
    store.flush(batch(0, 0..40))?;
    let section = store.section();
    drop(store);

    let open =
        |bytes: &[u8], options| Store::<History>::open(dir.path(), bytes, options).map(|_| ());
    open(&section, small())?;
    for length in 1..section.len() {
        assert!(matches!(
            open(&section[..length], small()),
            Err(Error::Section(_))
        ));
    }
    let other = Options {
        shift: 5,
        ..small()
    };
    assert!(matches!(open(&section, other), Err(Error::Section(_))));
    Ok(())
}

#[test]
fn filters_are_loaded_as_far_as_the_memory_allows() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<Coins>::open(dir.path(), &[], hashed(u64::MAX))?;
    store.flush(sorted_coins(0..300, Some([1; 12])))?;
    let section = store.section();
    let everything = store.held_bytes();
    drop(store);

    let open = |ram| Store::<Coins>::open(dir.path(), &section, hashed(ram));
    // The indexes have to fit, and the error says by how much they do not.
    let Err(Error::Share { share, needed, .. }) = open(0) else {
        panic!("indexes in no memory");
    };
    assert_eq!(share, 0);
    assert!(needed < everything);
    assert!(matches!(open(needed - 1), Err(Error::Share { .. })));
    assert_eq!(open(needed)?.held_bytes(), needed);
    let some = open(everything - 1)?.held_bytes();
    assert!(needed < some && some < everything);

    // The same while the table is open. A refused share changes nothing.
    let mut store = open(u64::MAX)?;
    assert_eq!(store.held_bytes(), everything);
    store.set_ram_bytes(needed)?;
    assert_eq!(store.held_bytes(), needed);
    assert!(matches!(
        store.set_ram_bytes(needed - 1),
        Err(Error::Share { .. })
    ));
    assert_eq!(store.get(&coin(7))?, Some([1; 12]));
    assert_eq!(store.get(&coin(700))?, None);
    store.set_ram_bytes(u64::MAX)?;
    assert_eq!(store.held_bytes(), everything);

    let needs = Store::<Coins>::needs(&hashed(0), 300);
    assert!(needs.minimum < needs.wanted);
    Ok(())
}

fn sorted_coins(
    numbers: std::ops::Range<u32>,
    value: Option<[u8; 12]>,
) -> BTreeMap<[u8; 36], Option<[u8; 12]>> {
    numbers.map(|number| (coin(number), value)).collect()
}

/// Flushes and merges until the indexes alone no longer fit a small share.
#[test]
fn a_long_run_stays_inside_a_small_share() -> Result<()> {
    const SHARE: u64 = 12_000;
    let options = Options {
        block_bytes: 512,
        file_bytes: 4096,
        ..hashed(SHARE)
    };
    let dir = tempfile::tempdir()?;
    let mut store = Store::<Coins>::open(dir.path(), &[], options)?;
    let unlimited = Options {
        ram_bytes: u64::MAX,
        ..options
    };
    let mut model = BTreeMap::new();
    let mut without_filters = 0;
    let mut merges = 0;

    let (rows, needed) = 'run: {
        for save in 0..2000_u32 {
            // New coins, and some of the old ones spent.
            let mut rows = sorted_coins(save * 8..save * 8 + 10, Some([3; 12]));
            rows.extend(sorted_coins(save * 3..save * 3 + 2, None));
            match store.flush(rows.clone()) {
                Ok(()) => {}
                Err(Error::Share { needed, .. }) => break 'run (rows, needed),
                Err(error) => return Err(error.into()),
            }
            for (key, value) in rows {
                match value {
                    Some(value) => model.insert(key, value),
                    None => model.remove(&key),
                };
            }
            assert!(store.held_bytes() <= SHARE);
            commit(&mut store)?;
            loop {
                match store.merge_step() {
                    Ok(true) => merges += 1,
                    Ok(false) | Err(Error::Share { .. }) => break,
                    Err(error) => return Err(error.into()),
                }
                assert!(store.held_bytes() <= SHARE);
                commit(&mut store)?;
            }

            if save % 16 == 0 {
                for number in 0..save * 8 + 20 {
                    assert_eq!(store.get(&coin(number))?, model.get(&coin(number)).copied());
                }
                let all = Store::<Coins>::open(dir.path(), &store.section(), unlimited)?;
                without_filters += u32::from(store.held_bytes() < all.held_bytes());
            }
        }
        panic!("the share never ran out");
    };
    assert!(merges > 20, "{merges} merges");
    assert!(without_filters > 0, "every filter always fit");

    // Nothing changed, and the share that the error names is enough.
    let stored = store.section();
    assert!(needed > SHARE);
    assert!(matches!(
        store.flush(rows.clone()),
        Err(Error::Share { .. })
    ));
    assert_eq!(store.section(), stored);
    store.set_ram_bytes(needed)?;
    store.flush(rows)?;
    assert!(store.held_bytes() <= needed);
    store.verify()?;
    Ok(())
}

#[test]
fn what_a_snapshot_holds_counts_until_it_is_gone() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<Coins>::open(dir.path(), &[], hashed(u64::MAX))?;
    for _ in 0..FAN_IN {
        store.flush(sorted_coins(0..100, Some([1; 12])))?;
    }
    let before = store.held_bytes();
    let snapshot = store.snapshot();
    while store.merge_step()? {}
    commit(&mut store)?;

    // The replaced files keep their indexes, not their filters, and what
    // readers hold is outside the share.
    let pinned = store.pinned_bytes();
    assert!(pinned > 0 && pinned < before);
    assert!(store.held_bytes() > pinned);
    let held = store.held_bytes();
    store.set_ram_bytes(held - pinned)?;
    assert_eq!(snapshot.get(&coin(5))?, Some([1; 12]));

    drop(snapshot);
    assert_eq!(store.pinned_bytes(), 0);
    assert_eq!(store.held_bytes(), held - pinned);
    Ok(())
}

/// Each byte of a file changed in turn, and the file cut at each length:
/// an error, never other rows.
#[test]
fn damage_is_never_read_as_data() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<Coins>::open(dir.path(), &[], hashed(u64::MAX))?;
    store.flush((0..20).map(|n| {
        let mut key = coin(n);
        key[0] = 0;
        key[1] = u8::try_from(n).unwrap_or(0);
        (key, Some([2; 12]))
    }))?;
    let section = store.section();
    let path = dir.path().join("0000000000000000.sorted");
    let good = fs::read(&path)?;
    drop(store);

    let read = || -> Result<(), Error> {
        let store = Store::<Coins>::open(dir.path(), &section, hashed(u64::MAX))?;
        store.rows()?.collect::<Result<Vec<_>, _>>()?;
        store.verify()
    };
    read()?;

    for at in 0..good.len() {
        for flip in [0x01, 0x80] {
            let mut bad = good.clone();
            bad[at] ^= flip;
            fs::write(&path, &bad)?;
            assert!(matches!(read(), Err(Error::Damaged { .. })), "byte {at}");
        }
        fs::write(&path, &good[..at])?;
        assert!(matches!(read(), Err(Error::Damaged { .. })), "cut at {at}");
    }
    Ok(())
}

/// Four saves in one slice, so that a merge is due.
fn four_saves(dir: &Path) -> Result<(Store<History>, Model)> {
    let mut store = Store::<History>::open(dir, &[], small())?;
    let mut model = Model::new();
    for save in 0..u32::try_from(FAN_IN)? {
        let rows = batch(save, 0..16);
        model.extend(&rows);
        store.flush(rows)?;
    }
    commit(&mut store)?;
    Ok((store, model))
}

#[test]
fn a_merge_runs_beside_saves_and_commits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut store, mut model) = four_saves(dir.path())?;

    let merge = store.prepare_merge()?.expect("a merge is due");
    // The slice is taken, so no second merge of it starts.
    assert!(store.prepare_merge()?.is_none());
    assert!(!store.merge_step()?);

    // A save and its commit, before the merge has run.
    let rows = batch(10, 0..16);
    model.extend(&rows);
    store.flush(rows)?;
    commit(&mut store)?;

    let merged = std::thread::spawn(move || merge.run()).join().unwrap()?;

    // And between its run and its install, with a sweep, which leaves the
    // new files alone.
    let rows = batch(11, 0..16);
    model.extend(&rows);
    store.flush(rows)?;
    let section = commit(&mut store)?;
    store.sweep()?;
    check(&store, &model, 16)?;

    store.install(merged)?;
    check(&store, &model, 16)?;
    assert_ne!(store.section(), section);
    let section = commit(&mut store)?;
    let kept = files(dir.path())?;
    store.sweep()?;
    assert_eq!(files(dir.path())?, kept, "nothing was left over");

    drop(store);
    check(
        &Store::<History>::open(dir.path(), &section, small())?,
        &model,
        16,
    )
}

#[test]
fn a_crash_between_the_steps_of_a_merge_loses_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut store, mut model) = four_saves(dir.path())?;
    let merged = store.prepare_merge()?.expect("a merge is due").run()?;
    let rows = batch(10, 0..16);
    model.extend(&rows);
    store.flush(rows)?;
    let section = commit(&mut store)?;
    let written = files(dir.path())?;

    // As a crash does: nothing is dropped, so nothing is cleaned up.
    std::mem::forget(merged);
    drop(store);
    let mut store = Store::<History>::open(dir.path(), &section, small())?;
    check(&store, &model, 16)?;
    store.sweep()?;
    assert!(files(dir.path())? < written, "the merge's files are swept");

    // The merge is due again, and its files take no name that was used.
    assert!(store.merge_step()?);
    check(&store, &model, 16)?;
    Ok(())
}

#[test]
fn a_merge_for_another_table_is_refused_and_its_files_go() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut store, model) = four_saves(dir.path())?;
    let before = files(dir.path())?;
    let merged = store.prepare_merge()?.expect("a merge is due").run()?;
    let section = store.section();
    drop(store);

    let mut store = Store::<History>::open(dir.path(), &section, small())?;
    assert!(matches!(store.install(merged), Err(Error::Stale(_))));
    assert_eq!(store.section(), section);
    assert_eq!(files(dir.path())?, before);
    check(&store, &model, 16)
}

#[test]
fn a_merge_that_is_given_up_frees_its_slice() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut store, model) = four_saves(dir.path())?;
    let before = files(dir.path())?;

    drop(store.prepare_merge()?.expect("a merge is due"));
    drop(store.prepare_merge()?.expect("still due").run()?);
    assert_eq!(files(dir.path())?, before);
    assert!(store.merge_step()?);
    check(&store, &model, 16)
}

#[test]
fn a_failed_save_or_merge_leaves_no_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut store, model) = four_saves(dir.path())?;
    let before = files(dir.path())?;

    // Out of order only after files of the slice are written.
    let row = |addr_id| (key(addr_id, 20), ThreadsValue { balance: 1 });
    let mut rows: Vec<_> = (100..600).map(row).collect();
    rows.push(row(100));
    assert!(matches!(store.flush(rows), Err(Error::Unsorted)));
    assert_eq!(files(dir.path())?, before);

    // A merge that reads a damaged block fails after it began to write.
    let path = fs::read_dir(dir.path())?
        .map(|entry| Ok(entry?.path()))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .max()
        .unwrap();
    let mut bytes = fs::read(&path)?;
    let spot = bytes.len() / 4;
    bytes[spot] ^= 1;
    fs::write(&path, bytes)?;
    assert!(store.merge_step().is_err());
    assert_eq!(files(dir.path())?, before);
    drop((store, model));
    Ok(())
}

#[test]
fn a_replaced_file_that_cannot_be_deleted_is_tried_again() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut store, _) = four_saves(dir.path())?;
    assert!(store.merge_step()?);
    let section = store.section();

    // A directory in the place of one replaced file cannot be removed as a
    // file.
    let first = dir.path().join("0000000000000000.sorted");
    fs::remove_file(&first)?;
    fs::create_dir(&first)?;
    assert!(store.committed(&section).is_err());
    let left = files(dir.path())?;

    fs::remove_dir(&first)?;
    fs::write(&first, b"")?;
    store.committed(&section)?;
    assert_eq!(files(dir.path())?, left - 1);
    Ok(())
}

#[test]
fn a_reader_reads_on_while_the_writer_merges_and_deletes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (mut store, model) = four_saves(dir.path())?;
    let section = store.section();
    let reader = Snapshot::<History>::open(dir.path(), &section, small())?;

    assert!(store.merge_step()?);
    let merged = commit(&mut store)?;

    // Its files are deleted now, and it still has them.
    let rows = reader.rows()?.collect::<Result<Vec<_>, _>>()?;
    assert!(rows.into_iter().eq(model.iter().map(|(&k, &v)| (k, v))));
    // The old section cannot be opened any more, and says why.
    assert!(matches!(
        Snapshot::<History>::open(dir.path(), &section, small()),
        Err(Error::Gone(_))
    ));
    Snapshot::<History>::open(dir.path(), &merged, small())?;
    Ok(())
}

#[test]
fn a_reader_creates_and_deletes_nothing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let absent = dir.path().join("absent");
    let empty = Snapshot::<History>::open(&absent, &[], small())?;
    assert_eq!(empty.rows()?.count(), 0);
    assert!(!absent.exists());

    let table = dir.path().join("table");
    let (mut store, _) = four_saves(&table)?;
    let section = store.section();
    // Left by a save that did not finish.
    fs::write(table.join("00000000000000ff.sorted.tmp"), b"half")?;
    store.flush(batch(10, 0..16))?;
    drop(store);
    let kept = files(&table)?;
    Snapshot::<History>::open(&table, &section, small())?;
    assert_eq!(files(&table)?, kept);

    let tight = Options {
        ram_bytes: 1,
        ..small()
    };
    assert!(matches!(
        Snapshot::<History>::open(&table, &section, tight),
        Err(Error::Share { .. })
    ));
    Ok(())
}

/// The writer's own view always reads and counts in the share. A reader's
/// view stops past the cap, and neither makes a save fail.
#[test]
fn an_old_view_never_stops_the_writer() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut store = Store::<Coins>::open(dir.path(), &[], hashed(u64::MAX))?;
    let save = |store: &mut Store<Coins>| -> Result<()> {
        store.flush(sorted_coins(0..100, Some([1; 12])))?;
        while store.merge_step()? {}
        commit(store)?;
        Ok(())
    };
    save(&mut store)?;
    // Room for the rows and their merges, and nothing for old views.
    let share = store.minimum_bytes(100 * (FAN_IN as u64 + 1));
    store.set_ram_bytes(share)?;
    store.set_views_bytes(0);

    let old = store.snapshot();
    let own = store.keep();
    let reader = own.clone();
    for _ in 0..FAN_IN {
        store.flush(sorted_coins(0..100, Some([2; 12])))?;
    }
    while store.merge_step()? {}
    commit(&mut store)?;

    assert_eq!(own.get(&coin(5))?, Some([1; 12]));
    assert!(store.pinned_bytes() > 0);
    assert!(store.minimum_bytes(0) > store.pinned_bytes());
    drop(own);
    // What only it held now goes past the cap, at the next write.
    for _ in 0..20 {
        save(&mut store)?;
    }
    assert_eq!(store.pinned_bytes(), 0);
    for view in [old, reader] {
        assert!(matches!(view.get(&coin(5)), Err(Error::StaleView(_))));
        assert!(matches!(view.rows().map(|_| ()), Err(Error::StaleView(_))));
    }
    assert_eq!(store.get(&coin(5))?, Some([1; 12]));
    Ok(())
}

#[test]
fn a_merge_picked_beside_a_flush_leaves_it_room_at_any_share() -> Result<()> {
    const ROWS: u32 = 2000;
    let rows = |save: u32| {
        let first = save * ROWS;
        let mut rows: Vec<_> = (first..first + ROWS)
            .map(|number| (coin(number), Some([1; 12])))
            .collect();
        rows.sort_unstable_by_key(|row| row.0);
        rows
    };
    // A table with a merge due.
    let due = |dir: &Path| -> Result<Store<Coins>> {
        let options = Options {
            ram_bytes: u64::MAX,
            ..Options::hashes()
        };
        let mut store = Store::open(dir, &[], options)?;
        for save in 0..u32::try_from(FAN_IN)? {
            store.flush(rows(save))?;
            commit(&mut store)?;
        }
        Ok(store)
    };
    let room = due(tempfile::tempdir()?.path())?.minimum_bytes(0);

    let (mut given, mut refused) = (0, 0);
    for step in 0..40 {
        let dir = tempfile::tempdir()?;
        let mut store = due(dir.path())?;
        if store.set_ram_bytes(room * (30 + 3 * step) / 40).is_err() {
            continue;
        }
        match store.prepare_merge_beside(u64::from(ROWS)) {
            Ok(Some(merge)) => {
                given += 1;
                store.flush(rows(9))?;
                drop(merge);
            }
            Ok(None) => panic!("a merge is due"),
            Err(Error::Share { .. }) => refused += 1,
            Err(error) => return Err(error.into()),
        }
    }
    assert!(given > 0 && refused > 0, "{given} given, {refused} refused");

    Ok(())
}
