//! The `satoscope` program as it is typed: its help, what it refuses, and a
//! sync from a fake peer that is then resumed, queried and regrouped. Every
//! test gives its own home folder: the real one is never read. A sync is
//! only ever pointed at this machine, so that no test can reach a real peer.

#[path = "../../ingest/tests/common/mod.rs"]
mod common;

use std::fs::File;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin::hashes::Hash;
use bitcoin::{Address, Block, Network, OutPoint, PubkeyHash, ScriptBuf};
use common::node::FakeNode;
use common::{block, script, tx_paying};

/// A port nothing listens on, for a command that must be refused.
const NOWHERE: &str = "127.0.0.1:1";

/// How long a run may take before it counts as stuck.
const DEADLINE: Duration = Duration::from_secs(120);

struct Run {
    status: ExitStatus,
    out: String,
    err: String,
}

/// Runs the program with `home` as the home folder. A run that does not end
/// is killed, so that a failing test ends.
fn run(home: &Path, args: &[&str]) -> Run {
    let printed = tempfile::tempdir().unwrap();
    let (out, err) = (printed.path().join("out"), printed.path().join("err"));
    let mut child = Command::new(env!("CARGO_BIN_EXE_satoscope"))
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::null())
        .stdout(File::create(&out).unwrap())
        .stderr(File::create(&err).unwrap())
        .spawn()
        .unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() > DEADLINE {
            child.kill().unwrap();
            child.wait().unwrap();
            let said = std::fs::read_to_string(&err).unwrap();
            panic!("{args:?} did not end: {said}");
        }
        thread::sleep(Duration::from_millis(20));
    };

    Run {
        status,
        out: std::fs::read_to_string(&out).unwrap(),
        err: std::fs::read_to_string(&err).unwrap(),
    }
}

/// Runs a command that has to work.
fn done(home: &Path, args: &[&str]) -> Run {
    let run = run(home, args);
    assert!(run.status.success(), "{args:?}: {}", run.err);
    run
}

fn person() -> ScriptBuf {
    ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([1; 20]))
}

fn address() -> String {
    let address = Address::from_script(&person(), Network::Regtest);
    address.unwrap().to_string()
}

/// The regtest genesis block and `len` blocks on it, each paying the same
/// person 50 BTC.
fn regtest_chain(len: u32) -> Vec<Block> {
    let mut chain = vec![bitcoin::constants::genesis_block(Network::Regtest)];
    for height in 1..=len {
        let previous = chain.last().unwrap().header;
        let paid = vec![(person(), 5_000_000_000)];
        let mut coinbase = tx_paying(&[OutPoint::null()], paid);
        coinbase.input[0].script_sig = script(&height.to_be_bytes());
        let mut next = block(vec![coinbase]);
        next.header.prev_blockhash = previous.block_hash();
        next.header.time = previous.time + 600;
        chain.push(next);
    }
    chain
}

/// What `query` prints for the person in the index at `args`.
fn balance(home: &Path, args: &[&str]) -> String {
    let address = address();
    done(home, &[&["query", address.as_str()], args].concat()).out
}

#[test]
fn the_program_alone_lists_its_commands() {
    let home = tempfile::tempdir().unwrap();
    for args in [&[][..], &["--help"]] {
        let text = done(home.path(), args).out;
        for name in ["sync", "regroup", "query", "--version"] {
            assert!(text.contains(name), "{name}: {text}");
        }
    }
}

#[test]
fn each_command_has_its_own_help() {
    let home = tempfile::tempdir().unwrap();
    let help = |command: &str| done(home.path(), &[command, "--help"]).out;
    let has = |text: &str, options: &[&str]| {
        for option in options {
            assert!(text.contains(option), "{option}: {text}");
        }
    };

    has(
        &help("sync"),
        &[
            "--folder",
            "--memory",
            "--network",
            "--last-height",
            "--addr",
            "--window",
            "--peers",
            "--batch-txs",
        ],
    );
    let regroup = help("regroup");
    has(&regroup, &["--folder", "--memory"]);
    assert!(!regroup.contains("--last-height"), "{regroup}");
    has(
        &help("query"),
        &["ADDRESS|ID", "--folder", "--memory", "--all", "--details"],
    );
}

#[test]
fn the_version_names_the_commit() {
    let home = tempfile::tempdir().unwrap();
    let text = done(home.path(), &["--version"]).out;
    assert_eq!(text.trim_end(), ingest::version::LINE);
}

/// The names in `home`.
fn made(home: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(home).unwrap();
    entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

#[test]
fn an_unknown_command_or_option_is_refused_and_nothing_is_made() {
    let home = tempfile::tempdir().unwrap();
    let cases = [
        (&["index"][..], "index"),
        (&["sync", "seeds", "16"], "seeds"),
        (
            &["sync", "--addr", NOWHERE, "--lastheight", "5"],
            "--lastheight",
        ),
    ];
    for (args, why) in cases {
        let run = run(home.path(), args);
        assert!(!run.status.success(), "{args:?}: {}", run.out);
        assert!(run.err.contains(why), "{args:?}: {}", run.err);
        assert_eq!(made(home.path()), [""; 0], "{args:?}");
    }
}

/// The config file is made as a command starts, so it is there even after a
/// refusal. The index is not.
#[test]
fn a_wrong_or_missing_setting_is_refused_and_no_index_is_made() {
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join("index");
    let folder = folder.to_str().unwrap();
    let base = ["sync", "--addr", NOWHERE, "--network", "regtest"];
    let sync = |rest: &[&'static str]| [&base[..], rest].concat();
    let whole = ["--folder", folder, "--memory", "1"];
    let named = |rest: &[&'static str]| [&["--folder", folder][..], rest].concat();
    let cases = [
        // What has no default.
        ([&sync(&[])[..], &whole].concat(), "--last-height"),
        (sync(&["--memory", "1", "--last-height", "5"]), "--folder"),
        (
            [&sync(&["--last-height", "5"])[..], &named(&[])].concat(),
            "--memory",
        ),
        (vec!["regroup", "--memory", "1"], "--folder"),
        // Values that are not what they should be.
        (
            [&sync(&["--last-height", "ten"])[..], &whole].concat(),
            "--last-height",
        ),
        (
            [&sync(&["--window", "four"])[..], &whole].concat(),
            "--window",
        ),
        (
            [
                &["sync", "--addr", NOWHERE, "--network", "main"][..],
                &whole,
            ]
            .concat(),
            "--network",
        ),
        // A folder with no index to group.
        ([&["regroup"][..], &whole].concat(), "no index"),
    ];
    for (args, why) in cases {
        let run = run(home.path(), &args);
        assert!(!run.status.success(), "{args:?}: {}", run.out);
        assert!(run.err.contains(why), "{args:?}: {}", run.err);
        assert_eq!(made(home.path()), [".config"], "{args:?}");
    }
}

#[test]
fn a_sync_is_resumed_queried_and_regrouped() {
    let chain = regtest_chain(10);
    let node = FakeNode::start(&chain);
    let peer = node.addr.to_string();
    let home = tempfile::tempdir().unwrap();
    let folder = home.path().join("index");
    let folder = folder.to_str().unwrap();
    let at = ["--folder", folder, "--memory", "1"];
    let sync = |last: &str| {
        let line = [
            "sync",
            "--addr",
            &peer,
            "--network",
            "regtest",
            "--peers",
            "1",
            "--last-height",
            last,
        ];
        done(home.path(), &[&line[..], &at[..]].concat())
    };

    // The first run finds no config file and makes one, only that once.
    let file = ingest::config::path(home.path());
    let line = format!("Made {} with the defaults", file.display());
    let first = sync("5");
    assert!(first.err.contains(&line), "{}", first.err);
    let text = balance(home.path(), &at);
    assert!(
        text.contains("Balance 250.00000000 BTC at block 5"),
        "{text}"
    );

    let second = sync("10");
    assert!(!second.err.contains("Made "), "{}", second.err);
    let text = balance(home.path(), &at);
    assert!(
        text.contains("Balance 500.00000000 BTC at block 10"),
        "{text}"
    );

    done(home.path(), &[&["regroup"], &at[..]].concat());
    assert_eq!(balance(home.path(), &at), text);
}

#[test]
fn a_sync_takes_everything_from_the_file() {
    let chain = regtest_chain(5);
    let node = FakeNode::start(&chain);
    let home = tempfile::tempdir().unwrap();
    let file = ingest::config::path(home.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let settings = format!(
        "addr = \"{}\"\nfolder = \"~/from-file\"\nnetwork = \"regtest\"\n\
         last_height = 5\nmemory_gb = 1\npeers = 1\n",
        node.addr
    );
    std::fs::write(&file, settings).unwrap();

    let run = done(home.path(), &["sync"]);
    assert!(run.err.contains("From "), "{}", run.err);
    let text = balance(home.path(), &[]);
    assert!(
        text.contains("Balance 250.00000000 BTC at block 5"),
        "{text}"
    );
}
