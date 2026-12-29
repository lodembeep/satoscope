//! What `satoscope query` prints, and what it refuses. Every test gives its
//! own home folder: the real one is never read.

#[path = "../../query/tests/common/mod.rs"]
mod common;

use std::path::Path;
use std::process::{Command, Output, Stdio};

use bitcoin::hashes::Hash;
use bitcoin::{Address, Block, Network, PubkeyHash, ScriptBuf};
use common::{coinbase, index, outpoint, tx};
use testkit::chain::Expected;

fn person(n: u8) -> ScriptBuf {
    ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([n; 20]))
}

fn address(n: u8) -> String {
    let address = Address::from_script(&person(n), Network::Bitcoin);
    address.unwrap().to_string()
}

/// 1 is paid 50 BTC by a coinbase in each of 25 blocks, then pays 30 to 2
/// with the first.
fn small_chain() -> Vec<Block> {
    let sats = 100_000_000;
    let mut blocks: Vec<_> = (0..25)
        .map(|height| vec![coinbase(height, vec![(person(1), 50 * sats)])])
        .collect();
    let paid = tx(
        &[outpoint(&blocks[0][0], 0)],
        vec![(person(2), 30 * sats), (person(1), 20 * sats)],
    );
    blocks.push(vec![coinbase(25, Vec::new()), paid]);
    common::chain(blocks)
}

/// Runs `satoscope query` with `home` as the home folder.
fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_satoscope"))
        .arg("query")
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn the_command_answers_an_address_or_its_id() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("index");
    index(&dir, &Expected::of(&small_chain()));
    let dir = dir.to_str().unwrap();
    let at = ["--folder", dir, "--memory", "1"];
    let asked = |address: &str| run(home.path(), &[&[address], &at[..]].concat());

    let by_address = asked(&address(2));
    assert!(by_address.status.success(), "{by_address:?}");
    let by_id = asked("1");
    assert_eq!(by_address.stdout, by_id.stdout);
    let text = String::from_utf8(by_id.stdout).unwrap();
    assert!(
        text.contains("Balance 30.00000000 BTC at block 25"),
        "{text}"
    );

    let refused = |run: Output, why: &str| {
        let said = String::from_utf8(run.stderr).unwrap();
        assert!(!run.status.success() && said.contains(why), "{said}");
    };
    refused(
        asked(&address(3)),
        "not in the index, which ends at block 25",
    );
    refused(asked("2"), "the index has no address 2");
    refused(asked("hello"), "is not a Bitcoin address");
    refused(run(home.path(), &[&address(2)]), "--folder");
    refused(run(home.path(), &[]), "<ADDRESS|ID>");
}

#[test]
fn the_command_takes_its_limits_from_the_file() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("index");
    index(&dir, &Expected::of(&small_chain()));
    let file = ingest::config::path(home.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let said = |settings: &str, args: &[&str]| {
        std::fs::write(&file, settings).unwrap();
        let mut all = vec!["0", "--folder", dir.to_str().unwrap(), "--memory", "1"];
        all.extend(args);
        let run = run(home.path(), &all);
        assert!(run.status.success(), "{run:?}");
        (
            String::from_utf8(run.stdout).unwrap(),
            String::from_utf8(run.stderr).unwrap(),
        )
    };

    // Two rows at each end of the lifeline, and a walk of no hops.
    let (text, told) = said("query_rows = 2\nquery_hops = 0\n", &[]);
    assert!(text.contains("... 22 more (--all prints them)"), "{text}");
    assert!(text.contains("may have fed: 0 within 0 hops"), "{text}");
    assert!(told.contains("query_hops, query_rows"), "{told}");

    // `--all` prints every row, whatever the file says.
    let (text, _) = said("query_rows = 2\n", &["--all"]);
    assert!(!text.contains("more"), "{text}");

    // Each of the walk's limits reaches the walk: what was paid to 2 is
    // under this dust.
    let (text, _) = said("query_dust = 4000000000\n", &[]);
    assert!(text.contains("may have fed: 0 within 3 hops"), "{text}");
}
