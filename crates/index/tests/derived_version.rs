//! Finds an index whose derived tables come from another version.

use codec::primitives::{AddrId, Height};
use codec::records::flags::AddrFlags;
use codec::records::rollups::{Day, RollupMark};
use heed::types::Bytes;
use index::flags::FlagsDb;
use index::rollups::{DERIVED_VERSION, RollupsDb, outdated};

const MARK: RollupMark = RollupMark {
    day: Day(14_247),
    height: Height(0),
};

fn metadata(env: &heed::Env) -> heed::Database<'_, Bytes, Bytes> {
    env.create_databases_and_commit(env.write_txn().unwrap(), |opener, wtxn| {
        let db = opener.create_database::<Bytes, Bytes>(wtxn, Some("metadata"))?;
        Ok::<_, heed::Error>(heed::CommitOrAbort::<_, ()>::Commit(db))
    })
    .unwrap()
    .unwrap_commit()
}

fn tables(env: &heed::Env) -> Vec<Vec<u8>> {
    let rtxn = env.read_txn().unwrap();
    let names = env
        .open_databases_and_commit(rtxn, |opener, rtxn| {
            let main = opener
                .open_database::<Bytes, Bytes>(rtxn, None)?
                .expect("the main database");
            let names = main
                .iter(rtxn)?
                .map(|row| row.map(|(name, _)| name.to_vec()))
                .collect::<Result<Vec<_>, _>>()?;
            Ok::<_, heed::Error>(heed::CommitOrAbort::<(), _>::Abort(names))
        })
        .unwrap();
    match names {
        heed::CommitOrAbort::Abort(names) => names,
        heed::CommitOrAbort::Commit(()) => unreachable!(),
    }
}

#[test]
fn a_mark_without_the_current_version_is_outdated() {
    let dir = tempfile::tempdir().unwrap();
    let env = index::open_env(dir.path()).unwrap();
    assert!(!outdated(&env).unwrap(), "a fresh index");

    // The rollups without a mark: no day was written yet.
    let rollups = RollupsDb::open(&env).unwrap();
    assert!(!outdated(&env).unwrap(), "no mark");

    // A mark as the miner tags wrote it, with no version and no tables
    // after the rollups.
    let mut wtxn = env.write_txn().unwrap();
    rollups.set_mark(&mut wtxn, &MARK).unwrap();
    wtxn.commit().unwrap();
    let before = tables(&env);
    assert!(outdated(&env).unwrap(), "a mark and no version");
    assert_eq!(tables(&env), before, "the check created nothing");

    // Opened before the write transaction, which it would wait for.
    let metadata = metadata(&env);
    let mut wtxn = env.write_txn().unwrap();
    metadata
        .put(
            &mut wtxn,
            b"derived_version",
            &(DERIVED_VERSION + 1).to_be_bytes(),
        )
        .unwrap();
    wtxn.commit().unwrap();
    assert!(outdated(&env).unwrap(), "another version");

    let mut wtxn = env.write_txn().unwrap();
    rollups.set_mark_and_version(&mut wtxn, &MARK).unwrap();
    wtxn.commit().unwrap();
    assert!(!outdated(&env).unwrap(), "the current version");
}

#[test]
fn flags_read_back_and_a_missing_row_has_none() {
    let dir = tempfile::tempdir().unwrap();
    let env = index::open_env(dir.path()).unwrap();
    let flags = FlagsDb::open(&env).unwrap();

    let mut wtxn = env.write_txn().unwrap();
    flags.put(&mut wtxn, AddrId(0), AddrFlags::MINER).unwrap();
    wtxn.commit().unwrap();
    let rtxn = env.read_txn().unwrap();
    assert!(flags.is_miner(&rtxn, AddrId(0)).unwrap());
    assert!(!flags.is_miner(&rtxn, AddrId(1)).unwrap());
    assert!(!flags.is_empty(&rtxn).unwrap());
}
