//! The forms of `index_chain`, what it takes from the config file, and what
//! it refuses. Every test gives its own home folder: the real one
//! is never read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bitcoin::Network;
use ingest::command::{
    Command, CommandError, EngineArgs, FromFile, QueryArgs, QueryLimits, engine_args, query_args,
    read,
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
fn the_engine_form_takes_its_arguments() {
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
    assert_eq!(read(args(line), None), Ok(Command::Engine(want, None)));

    // `tip` follows the chain; the batch and the peers may be left out.
    let read = typed("127.0.0.1:18444 4 e regtest tip 2").unwrap();
    assert_eq!(read.last_height, None);
    assert_eq!(read.network, Network::Regtest);
    assert_eq!((read.batch_txs, read.peers), (None, DEFAULT_PEERS));

    assert!(matches!(
        typed("seeds 16 e bitcoin 10 24 1 2 3"),
        Err(CommandError::TooMany(extra)) if extra == "3"
    ));
    // A command of the removed index, with two folders, stops at its network.
    assert!(matches!(
        typed("seeds 128 ./main ./utxo bitcoin 100000"),
        Err(CommandError::Invalid {
            what: "network",
            ..
        })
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

/// No Windows shell does it, and a Linux one already has.
#[test]
fn a_typed_home_folder_is_opened_on_windows_only() {
    let home = tempfile::tempdir().unwrap();
    let line = "seeds 16 ~/index bitcoin 10 1";
    let (read, _) = engine_args(args(line), Some(home.path())).unwrap();

    let want = if cfg!(windows) {
        home.path().join("index")
    } else {
        PathBuf::from("~/index")
    };
    assert_eq!(read.folder, want);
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
fn query_takes_its_options_anywhere_and_the_rest_from_the_file() {
    let home = home_with(WHOLE);
    let folder = home.path().join("index");
    drop(engine::Engine::open(&folder, 1 << 30).unwrap());
    let before = contents(home.path());

    let (got, from_file) = query_args(args("--all 1abc"), Some(home.path())).unwrap();
    let want = QueryArgs {
        address: "1abc".to_string(),
        folder: folder.clone(),
        memory_gb: 2,
        network: Some(Network::Regtest),
        all: true,
        details: false,
        limits: QueryLimits::default(),
    };
    assert_eq!(got, want);
    let names = from_file.unwrap().names;
    assert_eq!(names, ["folder", "memory_gb", "network"]);

    // What is typed wins, and no file is needed.
    let typed = |line: &str| {
        let mut args = args(line);
        args.insert(1, folder.display().to_string());
        query_args(args, None)
    };
    let (got, from_file) = typed("17 3 --details").unwrap();
    assert_eq!(
        (got.address.as_str(), got.memory_gb, got.network),
        ("17", 3, None)
    );
    assert!(got.details && !got.all);
    assert_eq!(from_file, None);

    let refused = |line: &str| query_args(args(line), None).unwrap_err();
    assert_eq!(refused("--all"), CommandError::NoAddress);
    let unknown = CommandError::UnknownOption("--al".to_string());
    assert_eq!(refused("17 --al"), unknown);
    assert!(matches!(refused("17"), CommandError::Missing { .. }));
    let too_many = CommandError::TooMany("4".to_string());
    assert_eq!(typed("17 3 4").unwrap_err(), too_many);
    let nothing = home.path().join("nothing");
    let folder = nothing.display().to_string();
    assert_eq!(
        query_args(["17".to_string(), folder, "1".to_string()], None).unwrap_err(),
        CommandError::NoEngineFolder(nothing)
    );
    assert_eq!(contents(home.path()), before);
}

#[test]
fn the_query_limits_come_from_the_file() {
    let home = home_with(
        "folder = \"/data/none\"\nmemory_gb = 2\nquery_hops = 0\nquery_fan_out = 1\n\
         query_txs = 2\nquery_nodes = 3\nquery_dust = 0\nquery_rows = 4\n",
    );
    let folder = home.path().join("engine");
    drop(engine::Engine::open(&folder, 1 << 30).unwrap());
    let line = ["17".to_string(), folder.display().to_string()];
    let (got, from_file) = query_args(line, Some(home.path())).unwrap();
    assert_eq!(
        got.limits,
        QueryLimits {
            hops: Some(0),
            fan_out: Some(1),
            txs: Some(2),
            nodes: Some(3),
            dust: Some(0),
            rows: Some(4),
        }
    );
    assert_eq!(
        from_file.unwrap().names,
        [
            "memory_gb",
            "query_hops",
            "query_fan_out",
            "query_txs",
            "query_nodes",
            "query_dust",
            "query_rows"
        ]
    );

    for name in ["query_fan_out", "query_txs", "query_nodes", "query_rows"] {
        let home = home_with(&format!("{name} = 0\n"));
        let refused = engine_args(Vec::new(), Some(home.path())).unwrap_err();
        let said = refused.to_string();
        assert!(
            said.contains(&format!("{name} must be at least 1")),
            "{said}"
        );
    }
}
