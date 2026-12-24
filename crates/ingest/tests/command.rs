//! The forms of `index_chain`, what it takes from the config file, and the
//! folders each refuses. Every test gives its own home folder: the real one
//! is never read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bitcoin::Network;
use ingest::command::{
    Command, CommandError, EngineArgs, FromFile, engine_args, is_engine, lmdb_folder, read,
};
use ingest::config::{self, ConfigError};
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
        assert!(refused.to_string().contains("usage:"));
    }
}

/// The engine form of `line`, with no config file.
fn typed(line: &str) -> Result<EngineArgs, CommandError> {
    engine_args(args(line), None).map(|(engine, from_file)| {
        assert_eq!(from_file, None);
        engine
    })
}

/// A home folder whose config file holds `text`.
fn home_with(text: &str) -> tempfile::TempDir {
    let home = tempfile::tempdir().unwrap();
    let path = config::path(home.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    home
}

/// A whole config file.
const WHOLE: &str = r#"
# Every setting.
addr = "127.0.0.1:18444"
window = 4
folder = "~/index"
network = "regtest"
last_height = 100000
memory_gb = 2
batch_txs = 500
peers = 7
coinjoin_min = 8
"#;

#[test]
fn the_engine_form_takes_its_arguments_with_or_without_the_word() {
    let want = EngineArgs {
        addr: "seeds".to_owned(),
        window: 16,
        folder: PathBuf::from("/data/engine"),
        network: Network::Bitcoin,
        last_height: Some(100_000),
        memory_gb: 24,
        batch_txs: Some(500_000),
        peers: 120,
        coinjoin_min: None,
    };
    let line = "seeds 16 /data/engine bitcoin 100000 24 500000 120";
    for line in [line.to_owned(), format!("engine {line}")] {
        assert_eq!(
            read(args(&line), None),
            Ok(Command::Engine(want.clone(), None))
        );
    }

    // `tip` follows the chain; the batch and the peers may be left out.
    let read = typed("127.0.0.1:18444 4 e regtest tip 2").unwrap();
    assert_eq!(read.last_height, None);
    assert_eq!(read.network, Network::Regtest);
    assert_eq!((read.batch_txs, read.peers), (None, DEFAULT_PEERS));

    assert!(matches!(
        typed("seeds 16 e bitcoin 10 24 1 2 3"),
        Err(CommandError::TooMany(extra)) if extra == "3"
    ));
    assert!(matches!(
        typed("seeds 16 e bitcoin ten 24"),
        Err(CommandError::Invalid {
            what: "last height",
            ..
        })
    ));
}

#[test]
fn each_setting_missing_from_both_is_named_with_the_file() {
    let home = tempfile::tempdir().unwrap();
    let file = config::path(home.path()).display().to_string();
    let whole = args("seeds 16 e bitcoin 10 24");
    // The address and the window have defaults.
    let names = [
        ("folder", "folder"),
        ("folder", "folder"),
        ("folder", "folder"),
        ("network", "network"),
        ("last height", "last_height"),
        ("memory in GB", "memory_gb"),
    ];
    for (given, (name, key)) in names.iter().enumerate() {
        let refused = engine_args(whole[..given].to_vec(), Some(home.path())).unwrap_err();
        assert_eq!(
            refused,
            CommandError::Missing {
                what: name,
                key,
                path: file.clone()
            },
            "{given} given"
        );
        let text = refused.to_string();
        assert!(text.contains(&file) && text.contains("usage:"), "{text}");
    }
    // Looked at, never made.
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);

    // With no home folder, the message still says where the file goes.
    let text = typed("seeds").unwrap_err().to_string();
    assert!(text.contains(config::SHOWN_PATH), "{text}");
}

#[test]
fn a_file_alone_gives_what_typing_it_all_gives() {
    let home = home_with(WHOLE);
    let folder = home.path().join("index");
    let line = format!(
        "127.0.0.1:18444 4 {} regtest 100000 2 500 7",
        folder.display()
    );
    let (read, from_file) = engine_args(Vec::new(), Some(home.path())).unwrap();

    let want = EngineArgs {
        coinjoin_min: Some(8),
        ..typed(&line).unwrap()
    };
    assert_eq!(read, want);
    let from_file = from_file.unwrap();
    assert_eq!(
        from_file,
        FromFile {
            path: config::path(home.path()),
            names: vec![
                "addr",
                "window",
                "folder",
                "network",
                "last_height",
                "memory_gb",
                "batch_txs",
                "peers",
                "coinjoin_min",
            ],
        }
    );
    assert!(from_file.to_string().starts_with("From "));
}

#[test]
fn what_is_typed_wins_over_the_file() {
    let home = home_with(WHOLE);
    let line = "seeds 9 /data/other bitcoin tip";
    let (read, from_file) = engine_args(args(line), Some(home.path())).unwrap();

    assert_eq!((read.addr.as_str(), read.window), ("seeds", 9));
    assert_eq!(read.folder, PathBuf::from("/data/other"));
    assert_eq!(read.network, Network::Bitcoin);
    assert_eq!(read.last_height, None);
    assert_eq!((read.memory_gb, read.peers), (2, 7));
    assert_eq!(
        from_file.unwrap().names,
        ["memory_gb", "batch_txs", "peers", "coinjoin_min"]
    );

    // And a typed height wins over `tip` in the file.
    let home = home_with("last_height = \"tip\"\n");
    let line = "seeds 16 /data/engine bitcoin 5 1";
    let (read, from_file) = engine_args(args(line), Some(home.path())).unwrap();
    assert_eq!((read.last_height, from_file), (Some(5), None));
}

#[test]
fn a_wrong_file_is_refused_with_its_line_and_nothing_is_made() {
    let cases = [
        ("memroy_gb = 2", "memroy_gb"),
        ("window = \"four\"", "window"),
        ("window = 0", "window"),
        ("peers = 0", "peers"),
        ("batch_txs = 0", "batch_txs"),
        ("memory_gb = 0", "memory_gb"),
        ("memory_gb = -1", "integer"),
        ("coinjoin_min = 1", "coinjoin_min"),
        ("addr = \"nope\"", "addr"),
        ("network = \"main\"", "network"),
        ("last_height = \"top\"", "height"),
        ("last_height = -1", "height"),
        ("folder = \"satoscope\"", "full path"),
        ("folder = \"~other/x\"", "full path"),
        ("folder = ", "string"),
    ];
    for (wrong, needle) in cases {
        // On the third line, after a comment and an empty one.
        let home = home_with(&format!("# Mine.\n\n{wrong}\n"));
        let folder = home.path().join("made");
        // Everything is typed: the file is still checked.
        let line = format!("seeds 16 {} bitcoin 10 4", folder.display());
        let refused = engine_args(args(&line), Some(home.path())).unwrap_err();
        let CommandError::Config(ConfigError::Wrong {
            path, line, reason, ..
        }) = &refused
        else {
            panic!("{wrong}: {refused:?}");
        };
        assert_eq!(path, &config::path(home.path()));
        assert_eq!(*line, 3, "{wrong}: {reason}");
        let text = refused.to_string();
        // The message quotes the line, so it names the setting.
        assert!(text.contains(wrong.trim()), "{wrong}: {text}");
        assert!(text.contains(needle), "{wrong}: {text}");
        assert!(!folder.exists());
    }

    // A file that cannot be read.
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(config::path(home.path())).unwrap();
    let refused = engine_args(Vec::new(), Some(home.path())).unwrap_err();
    assert!(
        matches!(
            refused,
            CommandError::Config(ConfigError::Unreadable { .. })
        ),
        "{refused:?}"
    );
}

#[test]
fn an_old_lmdb_command_stops_with_the_hint_and_makes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let dir = |name: &str| root.path().join(name).display().to_string();
    // The README's commands, and the shortest with a second folder.
    for rest in [
        "bitcoin 10000",
        "bitcoin 100000 42",
        "bitcoin 100000 42 400000",
        "regtest",
        "",
    ] {
        let line = format!("seeds 128 {} {} {rest}", dir("main"), dir("utxo"));
        let refused = read(args(&line), None).unwrap_err();
        assert_eq!(
            refused,
            CommandError::FourthNotNetwork(dir("utxo")),
            "{line}"
        );
        assert!(refused.to_string().contains("starts with `lmdb`"));
    }
    assert!(!Path::new(&dir("main")).exists());
    assert!(!Path::new(&dir("utxo")).exists());

    // The shorter ones name the index's own folder.
    std::fs::create_dir(dir("main")).unwrap();
    std::fs::write(Path::new(&dir("main")).join("data.mdb"), b"lmdb").unwrap();
    let before = contents(Path::new(&dir("main")));
    let home = home_with("network = \"bitcoin\"\nlast_height = 5\nmemory_gb = 1\n");
    let refused = read(
        args(&format!("seeds 128 {}", dir("main"))),
        Some(home.path()),
    )
    .unwrap_err();
    assert_eq!(refused, CommandError::LmdbIndex(PathBuf::from(dir("main"))));
    assert!(refused.to_string().contains("starts with `lmdb`"));
    assert_eq!(contents(Path::new(&dir("main"))), before);
}

#[test]
fn after_lmdb_the_arguments_are_left_as_typed_and_no_file_is_read() {
    let home = home_with("this is not a config file");
    let line = "seeds 128 ./main ./utxo bitcoin 100000 42";
    assert_eq!(
        read(args(&format!("lmdb {line}")), Some(home.path())),
        Ok(Command::Lmdb(args(line)))
    );
    assert_eq!(
        read(args("lmdb"), Some(home.path())),
        Ok(Command::Lmdb(Vec::new()))
    );
}

#[test]
fn regroup_takes_a_folder_of_the_engine_and_makes_none() {
    let home = home_with("memory_gb = 1\n");
    let dir = |name: &str| home.path().join(name);
    std::fs::create_dir(dir("other")).unwrap();
    std::fs::write(dir("other").join("photo.jpg"), b"jpg").unwrap();
    std::fs::create_dir(dir("empty")).unwrap();
    for name in ["missing", "empty", "other"] {
        let before = contents(&dir(name));
        let line = format!("regroup {}", dir(name).display());
        assert_eq!(
            read(args(&line), Some(home.path())),
            Err(CommandError::NoEngineFolder(dir(name))),
            "{name}"
        );
        assert_eq!(contents(&dir(name)), before);
    }
    assert!(matches!(
        read(args("regroup"), Some(home.path())),
        Err(CommandError::Missing { key: "folder", .. })
    ));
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
