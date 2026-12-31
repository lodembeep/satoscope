//! What the commands of `satoscope` take from their options and from the
//! config file, and what they refuse. Every test gives its own home folder: the real one
//! is never read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bitcoin::Network;
use ingest::command::{
    CommandError, EngineArgs, FromFile, QueryArgs, QueryLimits, Typed, engine_args, query_args,
    regroup_args, view_args,
};
use ingest::config::{self, ConfigError};
use ingest::multi_fetch::DEFAULT_PEERS;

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

/// What is typed in `line`, options with their values.
fn options(line: &str) -> Typed {
    let mut typed = Typed::default();
    let mut words = line.split_whitespace();
    while let Some(option) = words.next() {
        let value = Some(words.next().unwrap().to_owned());
        let place = match option {
            "--addr" => &mut typed.addr,
            "--window" => &mut typed.window,
            "--folder" => &mut typed.folder,
            "--network" => &mut typed.network,
            "--last-height" => &mut typed.last_height,
            "--memory" => &mut typed.memory,
            "--batch-txs" => &mut typed.batch_txs,
            "--peers" => &mut typed.peers,
            _ => panic!("no such option: {option}"),
        };
        *place = value;
    }
    typed
}

/// `sync` with what is typed in `line`, and no config file.
fn typed(line: &str) -> Result<EngineArgs, CommandError> {
    engine_args(options(line), None).map(|(engine, from_file)| {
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
fn sync_takes_its_options() {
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
    let line = "--addr seeds --window 16 --folder /data/engine --network bitcoin \
                --last-height 100000 --memory 24 --batch-txs 500000 --peers 120";
    assert_eq!(typed(line), Ok(want));

    // Only the folder, the last height and the memory have no default.
    let read = typed("--folder e --last-height tip --memory 2").unwrap();
    assert_eq!(read.last_height, None);
    assert_eq!((read.addr.as_str(), read.window), ("seeds", 16));
    assert_eq!(read.network, Network::Bitcoin);
    assert_eq!((read.batch_txs, read.peers), (None, DEFAULT_PEERS));

    for (option, arg) in [
        ("--window", "four"),
        ("--network", "main"),
        ("--last-height", "ten"),
        ("--memory", "-1"),
        ("--batch-txs", "some"),
        ("--peers", "many"),
    ] {
        let whole = "--folder e --last-height 10 --memory 2";
        let refused = typed(&format!("{whole} {option} {arg}")).unwrap_err();
        assert_eq!(
            refused,
            CommandError::Invalid {
                option,
                arg: arg.to_owned()
            }
        );
    }
}

#[test]
fn each_setting_missing_from_both_is_named_with_the_file() {
    let home = tempfile::tempdir().unwrap();
    let file = config::path(home.path()).display().to_string();
    let cases = [
        ("", "folder", "--folder", "folder"),
        ("--folder e", "last height", "--last-height", "last_height"),
        (
            "--folder e --last-height 10",
            "memory in GB",
            "--memory",
            "memory_gb",
        ),
    ];
    for (given, what, option, key) in cases {
        let refused = engine_args(options(given), Some(home.path())).unwrap_err();
        assert_eq!(
            refused,
            CommandError::Missing {
                what,
                option,
                key,
                path: file.clone()
            },
            "{given}"
        );
        let text = refused.to_string();
        for part in [&file, option, key] {
            assert!(text.contains(part), "{text}");
        }
    }
    // Looked at, never made.
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);

    // With no home folder, the message still says where the file goes.
    let text = typed("").unwrap_err().to_string();
    assert!(text.contains(config::SHOWN_PATH), "{text}");
}

#[test]
fn a_file_alone_gives_what_typing_it_all_gives() {
    let home = home_with(WHOLE);
    let folder = home.path().join("index");
    let line = "--addr 127.0.0.1:18444 --window 4 --network regtest --last-height 100000 \
                --memory 2 --batch-txs 500 --peers 7";
    let mut all = options(line);
    all.folder = Some(folder.display().to_string());
    let (read, from_file) = engine_args(Typed::default(), Some(home.path())).unwrap();

    let want = EngineArgs {
        coinjoin_min: Some(8),
        ..engine_args(all, None).unwrap().0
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
    let line = "--folder ~/index --last-height 10 --memory 1";
    let (read, _) = engine_args(options(line), Some(home.path())).unwrap();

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
    let line = "--addr seeds --window 9 --folder /data/other --network bitcoin \
                --last-height tip";
    let (read, from_file) = engine_args(options(line), Some(home.path())).unwrap();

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
    let line = "--folder /data/engine --last-height 5 --memory 1";
    let (read, from_file) = engine_args(options(line), Some(home.path())).unwrap();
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
        let mut line = options("--network bitcoin --last-height 10 --memory 4");
        line.folder = Some(folder.display().to_string());
        let refused = engine_args(line, Some(home.path())).unwrap_err();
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
    let refused = engine_args(Typed::default(), Some(home.path())).unwrap_err();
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
    let folder = |name: &str| Typed {
        folder: Some(dir(name).display().to_string()),
        ..Typed::default()
    };
    for name in ["missing", "empty", "other"] {
        let before = contents(&dir(name));
        assert_eq!(
            regroup_args(folder(name), Some(home.path())),
            Err(CommandError::NoEngineFolder(dir(name))),
            "{name}"
        );
        assert_eq!(contents(&dir(name)), before);
    }
    assert!(matches!(
        regroup_args(Typed::default(), Some(home.path())),
        Err(CommandError::Missing { key: "folder", .. })
    ));
}

#[test]
fn query_takes_what_is_typed_and_the_rest_from_the_file() {
    let home = home_with(WHOLE);
    let folder = home.path().join("index");
    drop(engine::Engine::open(&folder, 1 << 30).unwrap());
    let before = contents(home.path());
    let asked = |typed: Typed, all, details| {
        query_args("1abc".to_string(), typed, all, details, Some(home.path()))
    };

    let (got, from_file) = asked(Typed::default(), true, false).unwrap();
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
    let mut line = options("--memory 3");
    line.folder = Some(folder.display().to_string());
    let (got, from_file) = query_args("17".to_string(), line, false, true, None).unwrap();
    assert_eq!(
        (got.address.as_str(), got.memory_gb, got.network),
        ("17", 3, None)
    );
    assert!(got.details && !got.all);
    assert_eq!(from_file, None);

    let refused =
        |typed: Typed| query_args("17".to_string(), typed, false, false, None).unwrap_err();
    assert!(matches!(
        refused(Typed::default()),
        CommandError::Missing { key: "folder", .. }
    ));
    let nothing = home.path().join("nothing");
    let mut line = options("--memory 1");
    line.folder = Some(nothing.display().to_string());
    assert_eq!(refused(line), CommandError::NoEngineFolder(nothing));
    assert_eq!(contents(home.path()), before);
}

#[test]
fn the_query_limits_come_from_the_file() {
    let home = home_with(
        "folder = \"~/none\"\nmemory_gb = 2\nquery_hops = 0\nquery_fan_out = 1\n\
         query_txs = 2\nquery_nodes = 3\nquery_dust = 0\nquery_rows = 4\n",
    );
    let folder = home.path().join("engine");
    drop(engine::Engine::open(&folder, 1 << 30).unwrap());
    let line = Typed {
        folder: Some(folder.display().to_string()),
        ..Typed::default()
    };
    let (got, from_file) =
        query_args("17".to_string(), line, false, false, Some(home.path())).unwrap();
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
        let refused = engine_args(Typed::default(), Some(home.path())).unwrap_err();
        let said = refused.to_string();
        assert!(
            said.contains(&format!("{name} must be at least 1")),
            "{said}"
        );
    }
}

#[test]
fn the_window_takes_what_is_typed_before_the_file() {
    let home = home_with("folder = \"~/none\"\nmemory_gb = 2\n");

    let (folder, memory_gb, from_file) =
        view_args(options("--memory 3"), Some(home.path())).unwrap();

    assert_eq!((memory_gb, folder.ends_with("none")), (3, true));
    assert_eq!(from_file.unwrap().names, ["folder"]);
    assert!(matches!(
        view_args(options("--memory 3"), None),
        Err(CommandError::Missing { what: "folder", .. })
    ));
}
