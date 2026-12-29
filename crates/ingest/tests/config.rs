//! The config file a command makes when there is none. Every test gives its
//! own home folder: the real one is never touched.

use std::path::Path;

use ingest::command::{QueryLimits, Typed, engine_args};
use ingest::config::{self, Created, Settings};

/// The settings `sync` cannot do without and has no default for.
fn needed() -> Typed {
    Typed {
        folder: Some("index".to_owned()),
        memory: Some("2".to_owned()),
        last_height: Some("10".to_owned()),
        ..Typed::default()
    }
}

fn text(home: &Path) -> String {
    std::fs::read_to_string(config::path(home)).unwrap()
}

#[test]
fn a_new_file_sets_the_defaults_and_nothing_else() {
    let home = tempfile::tempdir().unwrap();
    let without = engine_args(needed(), Some(home.path())).unwrap().0;

    let created = config::create(Some(home.path())).unwrap();
    assert_eq!(created, Created::Made(config::path(home.path())));
    assert!(
        created
            .to_string()
            .contains(&config::path(home.path()).display().to_string())
    );

    let want = Settings {
        addr: Some(config::DEFAULT_ADDR.to_owned()),
        window: Some(config::DEFAULT_WINDOW),
        peers: Some(ingest::multi_fetch::DEFAULT_PEERS),
        query: QueryLimits {
            hops: Some(config::DEFAULT_QUERY_HOPS),
            fan_out: Some(config::DEFAULT_QUERY_FAN_OUT),
            txs: Some(config::DEFAULT_QUERY_TXS),
            nodes: Some(config::DEFAULT_QUERY_NODES),
            dust: Some(config::DEFAULT_QUERY_DUST),
            rows: Some(config::DEFAULT_QUERY_ROWS),
        },
        ..Settings::default()
    };
    assert_eq!(config::read(home.path()).unwrap(), want);
    // A sync does the same with it as without.
    let with = engine_args(needed(), Some(home.path())).unwrap().0;
    assert_eq!(with, without);
}

#[test]
fn every_unset_example_of_a_new_file_can_be_set() {
    let home = tempfile::tempdir().unwrap();
    assert!(config::create(Some(home.path())).is_some());

    let new = text(home.path());
    let lines: Vec<&str> = new
        .lines()
        .map(|line| match line.strip_prefix("# ") {
            Some(setting) if setting.split_once(" = ").is_some_and(is_setting) => setting,
            _ => line,
        })
        .collect();
    let all = lines.join("\n");
    std::fs::write(config::path(home.path()), all).unwrap();

    let settings = config::read(home.path()).unwrap();
    assert_eq!(settings.folder, Some(home.path().join("satoscope-index")));
    assert_eq!(settings.network, Some(config::DEFAULT_NETWORK));
    assert_eq!(
        settings.coinjoin_min,
        Some(codec::coinjoin::DEFAULT_COINJOIN_MIN)
    );
    assert!(settings.memory_gb.is_some() && settings.last_height.is_some());
    assert!(settings.batch_txs.is_some());
}

/// Whether what is left of ` = ` is a setting's name.
fn is_setting((name, _): (&str, &str)) -> bool {
    name.bytes()
        .all(|byte| byte == b'_' || byte.is_ascii_lowercase())
}

#[test]
fn a_file_that_is_there_is_left_as_it_is() {
    let home = tempfile::tempdir().unwrap();
    let path = config::path(home.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for mine in ["window = 4\n", "not toml", ""] {
        std::fs::write(&path, mine).unwrap();
        assert_eq!(config::create(Some(home.path())), None);
        assert_eq!(text(home.path()), mine);
    }
}

#[test]
fn a_file_that_cannot_be_made_is_said() {
    let home = tempfile::tempdir().unwrap();
    // A file where the folder would be.
    std::fs::write(home.path().join(".config"), "").unwrap();

    let created = config::create(Some(home.path())).unwrap();
    assert!(matches!(created, Created::Failed { .. }), "{created:?}");
    // The run goes on with the defaults.
    assert_eq!(config::read(home.path()).unwrap(), Settings::default());
    assert!(engine_args(needed(), Some(home.path())).is_ok());

    // No home folder, or no full one: there is no place to make it.
    assert_eq!(config::create(None), None);
    assert_eq!(config::create(Some(Path::new("relative"))), None);
    assert!(!Path::new("relative").exists());
}
