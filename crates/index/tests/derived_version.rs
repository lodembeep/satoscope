//! Finds an index made before the miner tags.

use codec::primitives::{AddrId, Height};
use codec::records::flags::AddrFlags;
use codec::records::rollups::{Day, RollupMark};
use index::flags::{FlagsDb, missing};
use index::rollups::RollupsDb;

fn set_mark(env: &heed::Env) {
    let rollups = RollupsDb::open(env).unwrap();
    let mut wtxn = env.write_txn().unwrap();
    rollups
        .set_mark(
            &mut wtxn,
            &RollupMark {
                day: Day(14_247),
                height: Height(0),
            },
        )
        .unwrap();
    wtxn.commit().unwrap();
}

#[test]
fn an_index_with_a_rollup_mark_and_no_flags_table_misses_the_tags() {
    let dir = tempfile::tempdir().unwrap();
    let env = index::open_env(dir.path()).unwrap();
    assert!(!missing(&env).unwrap(), "a fresh index");

    // The rollups without the mark: no day was written yet.
    RollupsDb::open(&env).unwrap();
    assert!(!missing(&env).unwrap(), "no mark");

    set_mark(&env);
    assert!(missing(&env).unwrap(), "a mark and no addr_flags table");
    let rtxn = env.read_txn().unwrap();
    let created = env
        .open_databases_and_commit(rtxn, |opener, rtxn| {
            let flags = opener.open_database::<heed::types::Bytes, heed::types::Bytes>(
                rtxn,
                Some(index::flags::DB_NAME),
            )?;
            Ok::<_, heed::Error>(heed::CommitOrAbort::<(), _>::Abort(flags.is_some()))
        })
        .unwrap();
    assert!(
        matches!(created, heed::CommitOrAbort::Abort(false)),
        "the check created no table"
    );
}

#[test]
fn an_empty_flags_table_misses_the_tags_and_a_tag_is_enough() {
    let dir = tempfile::tempdir().unwrap();
    let env = index::open_env(dir.path()).unwrap();
    set_mark(&env);
    let flags = FlagsDb::open(&env).unwrap();
    assert!(missing(&env).unwrap());

    let mut wtxn = env.write_txn().unwrap();
    flags.put(&mut wtxn, AddrId(0), AddrFlags::MINER).unwrap();
    wtxn.commit().unwrap();
    assert!(!missing(&env).unwrap());
    let rtxn = env.read_txn().unwrap();
    assert!(flags.is_miner(&rtxn, AddrId(0)).unwrap());
    assert!(!flags.is_miner(&rtxn, AddrId(1)).unwrap());
}
