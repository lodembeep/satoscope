//! The two forms of `index_chain`, and the folders each refuses.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bitcoin::Network;
use ingest::command::{CommandError, EngineArgs, engine_args, is_engine, lmdb_folder};
use ingest::multi_fetch::DEFAULT_PEERS;

fn args(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

/// Every file under `dir` with its bytes, or `None` if `dir` is missing.
fn contents(dir: &Path) -> Option<BTreeMap<PathBuf, Vec<u8>>> {
    if !dir.exists() {
        return None;
    }
    let mut found = BTreeMap::new();
    let mut left = vec![dir.to_path_buf()];
    while let Some(next) = left.pop() {
        if next.is_dir() {
            found.insert(next.clone(), Vec::new());
            for entry in std::fs::read_dir(&next).unwrap() {
                left.push(entry.unwrap().path());
            }
        } else {
            found.insert(next.clone(), std::fs::read(&next).unwrap());
        }
    }
    Some(found)
}

#[test]
fn only_the_word_engine_picks_the_engine() {
    assert_eq!(is_engine(Some("engine")), Ok(true));
    // Today's command: no argument, `seeds` or an address.
    for first in [None, Some("seeds"), Some("127.0.0.1:18444")] {
        assert_eq!(is_engine(first), Ok(false), "{first:?}");
    }
    for typo in ["Engine", "ENGINE", "engines", "Engines"] {
        let refused = is_engine(Some(typo)).unwrap_err();
        assert_eq!(refused, CommandError::LooksLikeEngine(typo.to_owned()));
        assert!(refused.to_string().contains("did you mean `engine`?"));
        assert!(refused.to_string().contains("index_chain engine <addr>"));
    }
}

#[test]
fn the_engine_form_takes_the_arguments_of_engine_sync() {
    let read = engine_args(args("seeds 16 /data/engine bitcoin 100000 24 500000 120")).unwrap();
    assert_eq!(
        read,
        EngineArgs {
            addr: "seeds".to_owned(),
            window: 16,
            folder: PathBuf::from("/data/engine"),
            network: Network::Bitcoin,
            last_height: Some(100_000),
            memory_gb: 24,
            batch_txs: Some(500_000),
            peers: 120,
        }
    );

    // `tip` follows the chain; the batch and the peers may be left out.
    let read = engine_args(args("127.0.0.1:18444 4 e regtest tip 2")).unwrap();
    assert_eq!(read.last_height, None);
    assert_eq!(read.network, Network::Regtest);
    assert_eq!((read.batch_txs, read.peers), (None, DEFAULT_PEERS));

    assert!(matches!(
        engine_args(args("seeds 16 e bitcoin 10 24 1 2 3")),
        Err(CommandError::TooMany(extra)) if extra == "3"
    ));
    assert!(matches!(
        engine_args(args("seeds 16 e bitcoin ten 24")),
        Err(CommandError::Invalid {
            what: "last height",
            ..
        })
    ));
}

#[test]
fn each_missing_engine_argument_is_named() {
    let whole = args("seeds 16 e bitcoin 10 24");
    let names = [
        "peer address",
        "window",
        "folder",
        "network",
        "last height",
        "memory in GB",
    ];
    for (given, name) in names.iter().enumerate() {
        let refused = engine_args(whole[..given].to_vec()).unwrap_err();
        assert_eq!(refused, CommandError::Missing(name), "{given} given");
        assert!(refused.to_string().contains("usage:"));
    }
}

#[test]
fn an_lmdb_folder_is_opened_made_or_refused_untouched() {
    let root = tempfile::tempdir().unwrap();
    let dir = |name: &str| root.path().join(name);
    let write = |path: PathBuf, bytes: &[u8]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    };

    // Opened as always: an index, with or without other files beside it.
    write(dir("index").join("data.mdb"), b"lmdb");
    write(dir("index").join("lock.mdb"), b"lock");
    write(dir("index_and_more").join("data.mdb"), b"lmdb");
    write(dir("index_and_more").join("notes.txt"), b"mine");
    // Made as always.
    std::fs::create_dir(dir("empty")).unwrap();
    write(dir("lock_only").join("lock.mdb"), b"lock");
    // Refused.
    write(dir("engine").join("logs").join("0"), b"blocks");
    write(dir("engine").join("tables"), b"rows");
    write(dir("other").join("photo.jpg"), b"jpg");
    write(dir("a_file"), b"not a folder");

    let opened = ["index", "index_and_more", "missing", "empty", "lock_only"];
    let refused = ["engine", "other", "a_file"];
    let before: Vec<_> = opened
        .iter()
        .chain(&refused)
        .map(|name| contents(&dir(name)))
        .collect();

    for name in opened {
        assert_eq!(lmdb_folder(&dir(name)), Ok(()), "{name}");
    }
    for name in refused {
        let error = lmdb_folder(&dir(name)).unwrap_err();
        assert_eq!(error, CommandError::NotLmdbFolder(dir(name)), "{name}");
        assert!(error.to_string().contains("left as it is"));
    }

    // Nothing was made, changed or removed, the missing folder included.
    let after: Vec<_> = opened
        .iter()
        .chain(&refused)
        .map(|name| contents(&dir(name)))
        .collect();
    assert_eq!(before, after);
    assert!(!dir("missing").exists());
}
