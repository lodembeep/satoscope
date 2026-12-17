use index::{IndexError, Tables, open_env, open_env_with};

#[test]
fn tables_can_be_turned_off_but_not_back_on() {
    let dir = tempfile::tempdir().unwrap();

    let without_edges = Tables {
        tx_edges: false,
        ..Tables::ALL
    };

    drop(open_env(dir.path()).unwrap());
    drop(open_env_with(dir.path(), without_edges).unwrap());

    // Same tables as last time, or fewer, is fine.
    drop(open_env_with(dir.path(), without_edges).unwrap());

    assert!(matches!(
        open_env(dir.path()),
        Err(IndexError::TableNotBuilt("tx_edges"))
    ));

    // The refused open changed nothing.
    drop(open_env_with(dir.path(), without_edges).unwrap());
    drop(open_env_with(dir.path(), Tables::NONE).unwrap());

    assert!(matches!(
        open_env_with(dir.path(), without_edges),
        Err(IndexError::TableNotBuilt("txid"))
    ));
}
