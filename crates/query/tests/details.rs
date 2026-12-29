//! Details of transactions, from blocks that are fetched and kept.

mod common;

use std::collections::HashMap;
use std::sync::Barrier;
use std::thread;

use bitcoin::{Block, BlockHash, ScriptBuf};
use codec::primitives::{Height, TxIndex};
use common::{append, coinbase, index, outpoint, reader, script, tx};
use engine::Engine;
use ingest::block_source::BlockAccess;
use query::QueryError;
use query::details::{BlockCache, Output};
use testkit::chain::Expected;

/// Gives the blocks of a chain, and counts how often it was asked.
struct Source<'a> {
    blocks: HashMap<BlockHash, Block>,
    asked: usize,
    /// Waited for before each block is given.
    together: Option<&'a Barrier>,
}

impl Source<'_> {
    fn new(chain: &[Block]) -> Self {
        Self {
            blocks: chain
                .iter()
                .map(|block| (block.block_hash(), block.clone()))
                .collect(),
            asked: 0,
            together: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("no such block")]
struct Unknown;

impl BlockAccess for Source<'_> {
    type Error = Unknown;

    fn block(&mut self, hash: BlockHash) -> Result<Block, Unknown> {
        self.asked += 1;
        if let Some(together) = self.together {
            together.wait();
        }
        self.blocks.get(&hash).cloned().ok_or(Unknown)
    }
}

/// Three blocks, the last with a transaction that spends two coins and makes
/// an `OP_RETURN` output between two others.
fn small_chain() -> Vec<Block> {
    let first = coinbase(0, vec![(script("a"), 50)]);
    let second = coinbase(1, vec![(script("b"), 50)]);
    let spend = tx(
        &[outpoint(&first, 0), outpoint(&second, 0)],
        vec![
            (script("c"), 60),
            (ScriptBuf::new_op_return(b"satoscope"), 0),
            (script("a"), 30),
        ],
    );
    common::chain(vec![
        vec![first],
        vec![second],
        vec![coinbase(2, vec![(script("a"), 50)]), spend],
    ])
}

#[test]
fn details_come_from_the_block_without_op_return() {
    let chain = small_chain();
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(&chain));
    let reader = reader(dir.path());
    let mut source = Source::new(&chain);
    let cache = BlockCache::new(1 << 20);

    let mut ask = |height, tx_index| {
        cache
            .tx_details(&reader, &mut source, Height(height), TxIndex(tx_index))
            .unwrap()
    };
    let spend = &chain[2].txdata[1];
    let got = ask(2, 1).unwrap();
    assert_eq!(got.txid, spend.compute_txid());
    assert_eq!(
        got.inputs,
        [
            outpoint(&chain[0].txdata[0], 0),
            outpoint(&chain[1].txdata[0], 0)
        ]
    );
    let output = |vout, name, amount| Output {
        vout,
        script: script(name),
        amount,
    };
    assert_eq!(got.outputs, [output(0, "c", 60), output(2, "a", 30)]);
    assert_eq!(ask(2, 0).unwrap().inputs, []);
    assert_eq!(ask(2, 2), None);
    assert_eq!(ask(3, 0), None);
    assert_eq!(cache.hits_and_misses(), (2, 1));
    assert_eq!(source.asked, 1);

    source.blocks.clear();
    let failed = cache.tx_details(&reader, &mut source, Height(0), TxIndex(0));
    assert!(matches!(failed, Err(QueryError::Fetch { height: 0, .. })));
}

#[test]
fn the_block_used_longest_ago_goes_first() {
    let chain = small_chain();
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(&chain));
    let reader = reader(dir.path());

    // The most that holds the first two blocks, found by trying.
    let asked = |most_bytes, heights: &[u32]| {
        let mut source = Source::new(&chain);
        let cache = BlockCache::new(most_bytes);
        for &height in heights {
            cache
                .tx_details(&reader, &mut source, Height(height), TxIndex(0))
                .unwrap()
                .unwrap();
        }
        source.asked
    };
    let two = (0..10_000)
        .find(|&bytes| asked(bytes, &[0, 1, 0, 1]) == 2)
        .unwrap();
    // Neither block is kept in no room, and one alone in less than two need.
    assert_eq!(asked(0, &[0, 0]), 2);
    assert_eq!(asked(two - 1, &[0, 0, 1, 1]), 2);
    assert_eq!(asked(two - 1, &[0, 1, 0]), 3);

    // Two blocks of one size and a third like them: 1 was used last.
    let same: Vec<_> = (0..3)
        .map(|h| vec![coinbase(h, vec![(script("a"), 50)])])
        .collect();
    let chain = common::chain(same);
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(&chain));
    let reader = common::reader(dir.path());
    let mut source = Source::new(&chain);
    let cache = BlockCache::new(two);
    let mut ask = |height| {
        cache
            .tx_details(&reader, &mut source, Height(height), TxIndex(0))
            .unwrap();
        cache.hits_and_misses()
    };
    assert_eq!(
        [ask(1), ask(0), ask(1), ask(2)],
        [(0, 1), (0, 2), (1, 2), (1, 3)]
    );
    // 0 went, 1 stayed.
    assert_eq!([ask(1), ask(0)], [(2, 3), (2, 4)]);
}

#[test]
fn threads_fetch_at_the_same_time() {
    const THREADS: usize = 8;
    let chain = small_chain();
    let dir = tempfile::tempdir().unwrap();
    index(dir.path(), &Expected::of(&chain));
    let reader = reader(dir.path());
    let cache = BlockCache::new(1 << 20);

    // No block is given before every thread waits for one, which only ends
    // if none of them holds the lock.
    let together = Barrier::new(THREADS);
    thread::scope(|scope| {
        for _ in 0..THREADS {
            scope.spawn(|| {
                let mut source = Source {
                    together: Some(&together),
                    ..Source::new(&chain)
                };
                for _ in 0..100 {
                    let found = cache.tx_details(&reader, &mut source, Height(2), TxIndex(1));
                    assert!(found.unwrap().is_some());
                }
                assert_eq!(source.asked, 1);
            });
        }
    });
    let threads = THREADS as u64;
    assert_eq!(cache.hits_and_misses(), (99 * threads, threads));
}

#[test]
fn a_reorg_does_not_give_the_old_block() {
    let chain = small_chain();
    let mut other = chain.clone();
    other[2] = common::chain(vec![vec![coinbase(9, vec![(script("z"), 50)])]]).remove(0);
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
    append(&mut engine, &Expected::of(&chain));
    let mut reader = reader(dir.path());
    let mut source = Source::new(&[chain.clone(), other.clone()].concat());
    let cache = BlockCache::new(1 << 20);
    let mut txid = |reader: &_| {
        let found = cache.tx_details(reader, &mut source, Height(2), TxIndex(0));
        found.map(|found| found.unwrap().txid)
    };
    assert_eq!(txid(&reader).unwrap(), chain[2].txdata[0].compute_txid());

    engine.cut_to(Height(1)).unwrap();
    append(&mut engine, &Expected::of(&other));
    assert!(matches!(txid(&reader), Err(QueryError::Index(_))));
    reader.refresh().unwrap();
    assert_eq!(txid(&reader).unwrap(), other[2].txdata[0].compute_txid());
}
