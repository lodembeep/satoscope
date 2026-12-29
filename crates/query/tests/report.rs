//! What the command `query` prints, and what it refuses.

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Output};

use bitcoin::hashes::Hash;
use bitcoin::{Address, Block, BlockHash, Network, PubkeyHash, ScriptBuf};
use codec::primitives::AddrId;
use common::{coinbase, index, outpoint, reader, tx};
use ingest::block_source::BlockAccess;
use query::details::BlockCache;
use query::report::{Fetch, Shown, print};
use testkit::chain::Expected;

struct Source(HashMap<BlockHash, Block>);

#[derive(Debug, thiserror::Error)]
#[error("no such block")]
struct Unknown;

impl BlockAccess for Source {
    type Error = Unknown;

    fn block(&mut self, hash: BlockHash) -> Result<Block, Unknown> {
        self.0.get(&hash).cloned().ok_or(Unknown)
    }
}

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

#[test]
fn a_report_has_the_life_and_the_walks() {
    let chain = small_chain();
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(&chain));
    let reader = reader(dir.path());
    let text = |id, all, fetch: Option<Fetch<'_, Source>>| {
        let mut out = Vec::new();
        let shown = Shown {
            all,
            ..Shown::default()
        };
        print(&mut out, &reader, AddrId(id), &shown, fetch).unwrap();
        String::from_utf8(out).unwrap()
    };

    let short = text(0, false, None);
    let want = "\
Address id 0
Balance 1220.00000000 BTC at block 25

Transactions, oldest first
    block:tx                 sent             received              balance
         0:0                    -          50.00000000          50.00000000
";
    assert!(short.starts_with(want), "{short}");
    let want = "         ... 6 more (--all prints them)
        16:0                    -          50.00000000         850.00000000
";
    assert!(short.contains(want), "{short}");
    let want = "        25:1          50.00000000          20.00000000        1220.00000000
26 in all

Ancestors, who may have fed it: 0 within 3 hops

Inheritors, whom it may have fed: 1 within 3 hops
       hop 1 id 1
";
    assert!(short.ends_with(want), "{short}");
    let whole = text(0, true, None);
    assert!(!whole.contains("more"), "{whole}");
    assert_eq!(whole.lines().count(), short.lines().count() + 5);

    // With the blocks, ids get their text and transactions their txid.
    let blocks = chain
        .iter()
        .map(|block| (block.block_hash(), block.clone()));
    let mut source = Source(blocks.collect());
    let cache = BlockCache::new(1 << 20);
    let fetch = Fetch {
        cache: &cache,
        source: &mut source,
        network: Network::Bitcoin,
    };
    let told = text(1, false, Some(fetch));
    assert!(told.starts_with(&format!("Address {} (id 1)\n", address(2))));
    let txid = chain[25].txdata[1].compute_txid().to_string();
    assert!(told.contains(&txid), "{told}");
    assert!(
        told.contains(&format!("hop 1 {} (id 0)\n", address(1))),
        "{told}"
    );
    // Block 25 for the address and again for its transaction, and block 0.
    let end = "\nBlocks: 2 fetched, 1 found in memory (33%)\n";
    assert!(told.ends_with(end), "{told}");
}

/// Runs the command with a home folder that has no config file.
fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_query"))
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .output()
        .unwrap()
}

#[test]
fn the_command_answers_an_address_or_its_id() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("index");
    index(&dir, &Expected::of(&small_chain()));
    let dir = dir.to_str().unwrap();

    let by_address = run(home.path(), &[&address(2), dir, "1"]);
    assert!(by_address.status.success(), "{by_address:?}");
    let by_id = run(home.path(), &["1", dir, "1"]);
    assert_eq!(by_address.stdout, by_id.stdout);
    let text = String::from_utf8(by_id.stdout).unwrap();
    assert!(
        text.contains("Balance 30.00000000 BTC at block 25"),
        "{text}"
    );

    let refused = |args: &[&str], why: &str| {
        let run = run(home.path(), args);
        let said = String::from_utf8(run.stderr).unwrap();
        assert!(!run.status.success() && said.contains(why), "{said}");
    };
    refused(
        &[&address(3), dir, "1"],
        "not in the index, which ends at block 25",
    );
    refused(&["2", dir, "1"], "the index has no address 2");
    refused(&["hello", dir, "1"], "is not a Bitcoin address");
    refused(&[&address(2)], "the folder is missing");
    refused(&[], "the address is missing");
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
        let mut all = vec!["0", dir.to_str().unwrap(), "1"];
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
