use heed::{CommitOrAbort, types::Bytes};
use index::utxo::UtxoDb;
use index::{IndexError, LAYOUT_VERSION, open_env};
use tempfile::tempdir;

fn open_metadata(env: &heed::Env) -> heed::Database<'_, Bytes, Bytes> {
    let rtxn = env.read_txn().unwrap();

    env.open_databases_and_commit(rtxn, |opener, rtxn| {
        opener
            .open_database::<Bytes, Bytes>(rtxn, Some("metadata"))
            .map(CommitOrAbort::<_, ()>::Commit)
    })
    .unwrap()
    .unwrap_commit()
    .unwrap()
}

#[test]
fn fresh_environment_stores_current_layout_version() {
    let dir = tempdir().unwrap();
    let env = open_env(dir.path()).unwrap();
    let metadata = open_metadata(&env);

    let rtxn = env.read_txn().unwrap();
    let stored = metadata.get(&rtxn, b"layout_version").unwrap().unwrap();

    assert_eq!(stored, LAYOUT_VERSION.to_be_bytes());
}

#[test]
fn matching_layout_version_opens_successfully() {
    let dir = tempdir().unwrap();

    drop(open_env(dir.path()).unwrap());

    assert!(open_env(dir.path()).is_ok());
}

#[test]
fn mismatched_layout_version_returns_typed_error() {
    let dir = tempdir().unwrap();
    let env = open_env(dir.path()).unwrap();
    let metadata = open_metadata(&env);

    let mut wtxn = env.write_txn().unwrap();

    metadata
        .put(&mut wtxn, b"layout_version", &999_u32.to_be_bytes())
        .unwrap();

    wtxn.commit().unwrap();

    drop(env);

    let result = open_env(dir.path());

    assert!(matches!(
        result,
        Err(IndexError::LayoutVersionMismatch {
            expected: LAYOUT_VERSION,
            actual: 999,
        })
    ));
}

#[test]
fn utxo_map_checks_its_layout_version_too() {
    let mismatch = |coins: bool, version: Option<u32>| {
        let dir = tempdir().unwrap();
        let env = index::utxo::open_env(dir.path()).unwrap();

        let wtxn = env.write_txn().unwrap();
        let (utxo, state) = env
            .create_databases_and_commit(wtxn, |opener, wtxn| {
                let utxo = opener.create_database::<Bytes, Bytes>(wtxn, Some("utxo"))?;
                let state = opener.create_database::<Bytes, Bytes>(wtxn, Some("state"))?;

                Ok::<_, heed::Error>(CommitOrAbort::<_, ()>::Commit((utxo, state)))
            })
            .unwrap()
            .unwrap_commit();

        let mut wtxn = env.write_txn().unwrap();
        if coins {
            utxo.put(&mut wtxn, &[1; 36], &[2; 16]).unwrap();
        }
        if let Some(version) = version {
            state
                .put(&mut wtxn, b"layout_version", &version.to_be_bytes())
                .unwrap();
        }
        wtxn.commit().unwrap();

        // Opening twice also checks that a new map accepts its own marker.
        match UtxoDb::open(&env).and_then(|_| UtxoDb::open(&env)) {
            Ok(_) => None,
            Err(IndexError::LayoutVersionMismatch { actual, .. }) => Some(actual),
            Err(error) => panic!("unexpected error: {error}"),
        }
    };

    assert_eq!(mismatch(false, None), None, "a new map");
    assert_eq!(mismatch(true, Some(LAYOUT_VERSION)), None);
    assert_eq!(mismatch(true, None), Some(0), "a map with no marker");
    assert_eq!(mismatch(true, Some(999)), Some(999));
}
