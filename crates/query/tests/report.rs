//! What the report of an address prints.

mod common;

use std::collections::HashMap;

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
