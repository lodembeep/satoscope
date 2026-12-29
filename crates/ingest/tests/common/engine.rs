//! Reads an engine folder, and checks what it answers against the answers
//! worked out from the blocks themselves.

// Not every test file uses every reader.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use bitcoin::hashes::Hash;
use bitcoin::p2p::Magic;
use bitcoin::{Block, BlockHash};
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::rollups::{Day, Level};
use codec::records::utxo::UtxoKey;
use engine::Reader;
use ingest::follow::{Config, FollowError, follow_engine};
use ingest::memory::Memory;
use ingest::store_digest::{Cut, TableDigest, engine_state, hash_engine};
use testkit::chain::Expected;

use super::node::FakeNode;

/// Links each block to the one before it, as a peer's chain is.
pub fn linked(mut blocks: Vec<Block>) -> Vec<Block> {
    for at in 1..blocks.len() {
        blocks[at].header.prev_blockhash = blocks[at - 1].block_hash();
    }
    blocks
}

/// Indexes `blocks` into the folder `dir` up to its last one, from a fake
/// node, resuming from whatever is there.
pub async fn sync(dir: &Path, blocks: &[Block]) -> Result<(), FollowError> {
    let node = FakeNode::start(blocks);
    let config = Config {
        peers: vec![node.addr],
        magic: Magic::REGTEST,
        genesis: blocks[0].block_hash(),
        window: 4,
        min_peers: ingest::multi_fetch::DEFAULT_PEERS,
        batch_txs: 3,
        save_every: None,
        last_height: Some(blocks.len() - 1),
        memory: Memory::default(),
    };
    let run = follow_engine(config, dir, None, std::future::pending(), |_| {});
    tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .expect("stops")
        .map(|_| ())
}

pub fn reader(dir: &Path) -> Reader {
    Reader::open(dir, 1 << 30).unwrap()
}

/// The hash of each indexed block, from the first.
pub fn hashes(dir: &Path) -> Vec<BlockHash> {
    let reader = reader(dir);
    let tip = reader.tip().unwrap();
    tip.map_or_else(Vec::new, |tip| {
        (0..=tip.0)
            .map(|height| {
                let block = reader.block(Height(height)).unwrap().unwrap();
                BlockHash::from_byte_array(block.hash)
            })
            .collect()
    })
}

/// The hash of each table of the folder: equal for two folders that hold the
/// same data.
pub fn tables(dir: &Path) -> Vec<TableDigest> {
    let mut reader = reader(dir);
    let cut = Cut::of(&engine_state(&reader).unwrap());
    hash_engine(&mut reader, &cut).unwrap()
}

/// Panics unless the folder answers as `chain` says: its blocks and
/// transactions, addresses, histories, balances and coins, and the miners,
/// counts and links of the days that have closed.
pub fn assert_answers(dir: &Path, chain: &[Block]) {
    let expected = Expected::of(chain);
    let mut reader = reader(dir);

    let tip = u32::try_from(chain.len() - 1).unwrap();
    assert_eq!(reader.tip().unwrap(), Some(Height(tip)));
    for (height, block) in (0..).zip(&expected.blocks) {
        let got = reader.block(Height(height)).unwrap().unwrap();
        assert_eq!(
            (got.hash, got.header_time, got.first_addr_id.0),
            (block.hash, block.header_time, block.first_addr_id),
            "block {height}"
        );
        for (tx, row) in (0..).zip(&block.links) {
            let got = reader.links(Height(height), TxIndex(tx)).unwrap();
            assert_eq!(got.as_ref(), Some(row), "links {height} {tx}");
        }
        let past = TxIndex(u32::try_from(block.links.len()).unwrap());
        assert_eq!(reader.links(Height(height), past).unwrap(), None);
        let all = reader.links_block(Height(height)).unwrap();
        assert_eq!(all.as_ref(), Some(&block.links), "links of block {height}");
    }

    assert_eq!(reader.links_block(Height(tip + 1)).unwrap(), None);

    let ids = u32::try_from(expected.addresses.len()).unwrap();
    assert_eq!(reader.next_addr_id().unwrap(), AddrId(ids));
    for (id, script_hash) in (0..).zip(&expected.addresses) {
        assert_eq!(reader.addr_id(script_hash).unwrap(), Some(AddrId(id)));
        let want: Vec<(u32, u32, u64)> = expected
            .history
            .range((id, 0, 0)..(id + 1, 0, 0))
            .map(|(&(_, height, tx), &balance)| (height, tx, balance))
            .collect();
        let got: Vec<(u32, u32, u64)> = reader
            .history(AddrId(id))
            .unwrap()
            .iter()
            .map(|(key, value)| (key.height.0, key.tx_index.0, value.balance))
            .collect();
        assert_eq!(got, want, "history {id}");
        let balance = expected.balances.get(&id).copied().unwrap_or_default();
        assert_eq!(reader.balance(AddrId(id)).unwrap(), balance, "balance {id}");
    }

    assert_coins(&reader, &expected);

    if let Some(closed) = expected.closed() {
        assert_days(&mut reader, &expected, closed);
    }
}

/// The coins, where each was made, and where the spent ones went.
fn assert_coins(reader: &Reader, expected: &Expected) {
    // The maker of each coin: the last one, for a coinbase that repeats.
    let mut made = BTreeMap::new();
    for (key, coin) in expected.block_coins.iter().flat_map(|block| &block.created) {
        made.insert((key.txid, key.vout), coin.made);
        let (height, tx) = (coin.made.height, coin.made.tx_index);
        let spends: Vec<(u32, u32, u32)> = reader
            .spends(coin.addr_id, height, tx)
            .unwrap()
            .into_iter()
            .map(|(vout, by)| (vout, by.height.0, by.tx_index.0))
            .collect();
        let of = (coin.addr_id.0, height.0, tx.0);
        let want: Vec<(u32, u32, u32)> = expected
            .spends
            .range((of.0, of.1, of.2, 0)..=(of.0, of.1, of.2, u32::MAX))
            .map(|(&(.., vout), &(height, tx))| (vout, height, tx))
            .collect();
        assert_eq!(spends, want, "spends of {of:?}");
    }
    for (&(txid, vout), &maker) in &made {
        let want = expected.coins.get(&(txid, vout));
        let got = reader.coin(&UtxoKey { txid, vout }).unwrap();
        assert_eq!(
            got.map(|coin| (coin.addr_id.0, coin.amount)),
            want.copied(),
            "coin {vout} of {txid:?}"
        );
        if let Some(coin) = got {
            assert_eq!(coin.made, maker, "maker of coin {vout} of {txid:?}");
        }
    }

    for (height, block) in (0..).zip(&expected.block_coins) {
        let txs = (0..).map(|tx| (Height(height), TxIndex(tx)));
        let got = reader
            .sources_each(txs.take(block.sources.len()), |sources| sources)
            .unwrap();
        let want: Vec<_> = block.sources.iter().cloned().map(Some).collect();
        assert_eq!(got, want, "sources of block {height}");
    }
}

/// The miners, counts and links up to the block `closed`.
fn assert_days(reader: &mut Reader, expected: &Expected, closed: u32) {
    let miners = expected.miners(closed);
    for id in 0..u32::try_from(expected.addresses.len()).unwrap() {
        assert_eq!(
            reader.is_miner(AddrId(id)).unwrap(),
            miners.contains(&id),
            "miner {id}"
        );
    }

    let rows = expected.rollups(closed);
    let edges = expected.edges(closed);
    assert!(
        edges.big.is_empty(),
        "big transactions are checked elsewhere"
    );
    // The day of the block that ended the last one written.
    let horizon = expected.blocks[closed as usize + 1].day;
    let first = expected.blocks[0].day;
    let last = expected.blocks.last().unwrap().day;

    for level in [Level::Day, Level::Week, Level::Month, Level::Year] {
        for day in (first - 2..=last + 2).map(Day) {
            let (start, next) = (level.start(day), level.next(day));
            let complete = next.0 - 1 < horizon;

            let mut want = BTreeMap::<u32, (u32, u32)>::new();
            for (&(_, id), &(as_input, as_output)) in rows.range((start.0, 0)..(next.0, 0)) {
                let sum = want.entry(id).or_default();
                sum.0 += as_input;
                sum.1 += as_output;
            }
            let mut found = reader.bucket(level, day).unwrap();
            let got: BTreeMap<u32, (u32, u32)> = found
                .by_ref()
                .map(|row| {
                    let (id, row) = row.unwrap();
                    (id.0, (row.as_input, row.as_output))
                })
                .collect();
            assert_eq!(
                (found.start, found.next, got, found.complete),
                (start, next, want, complete),
                "counts of {level:?} {}",
                day.0
            );

            drop(found);

            let mut want = BTreeMap::<(u32, u32), u32>::new();
            for (&(_, from, to), &count) in edges.counts.range((start.0, 0, 0)..(next.0, 0, 0)) {
                *want.entry((from, to)).or_default() += count;
            }
            let mut found = reader.edges(level, day).unwrap();
            let got: BTreeMap<(u32, u32), u32> = found
                .by_ref()
                .map(|row| {
                    let ((from, to), count) = row.unwrap();
                    ((from.0, to.0), count)
                })
                .collect();
            assert_eq!(
                (found.start, found.next, got, found.complete),
                (start, next, want, complete),
                "links of {level:?} {}",
                day.0
            );
        }
    }
}
