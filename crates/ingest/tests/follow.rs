//! Follows a small fake node.

mod common;

use std::net::{SocketAddr, TcpListener};
use std::time::{Duration, Instant};

use bitcoin::hashes::Hash;
use bitcoin::p2p::Magic;
use bitcoin::{Block, BlockHash};
use common::node::{Behavior, FakeNode, linked_chain as chain};
use common::{block, coinbase};
use index::blocks::BlocksDb;
use ingest::follow::{Config, Event, FollowError, follow};
use ingest::header_sync::HeaderSyncError;
use tokio::sync::{mpsc, oneshot};

const MAGIC: Magic = Magic::REGTEST;

struct Running {
    up_to_date: mpsc::UnboundedReceiver<usize>,
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), FollowError>>,
    main: heed::Env,
    _dirs: [tempfile::TempDir; 2],
}

impl Running {
    fn start(node: &FakeNode, genesis: BlockHash) -> Self {
        Self::start_until(node, genesis, None)
    }

    fn start_until(node: &FakeNode, genesis: BlockHash, last_height: Option<usize>) -> Self {
        Self::start_with(vec![node.addr], genesis, last_height)
    }

    fn start_with(peers: Vec<SocketAddr>, genesis: BlockHash, last_height: Option<usize>) -> Self {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let main = index::open_env(dirs[0].path()).unwrap();
        let utxo = index::utxo::open_env(dirs[1].path()).unwrap();
        let (events, up_to_date) = mpsc::unbounded_channel();
        let (shutdown, stopped) = oneshot::channel();

        let config = Config {
            peers,
            magic: MAGIC,
            genesis,
            window: 4,
            batch_txs: 5,
            last_height,
        };
        let task = tokio::spawn(follow(
            config,
            main.clone(),
            utxo,
            async move {
                let _ = stopped.await;
            },
            move |event| {
                if let Event::UpToDate { height } = event {
                    let _ = events.send(height);
                }
            },
        ));

        Self {
            up_to_date,
            shutdown,
            task,
            main,
            _dirs: dirs,
        }
    }

    /// Waits until the index is at `height`, and returns how long it took.
    async fn wait_for(&mut self, height: usize) -> Duration {
        let start = Instant::now();
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.up_to_date.recv().await.expect("still following") != height {}
        })
        .await
        .expect("the index catches up");
        start.elapsed()
    }

    fn hashes(&self) -> Vec<BlockHash> {
        let blocks = BlocksDb::open(&self.main).unwrap();
        let rtxn = self.main.read_txn().unwrap();
        blocks
            .entries(&rtxn)
            .unwrap()
            .map(|entry| BlockHash::from_byte_array(entry.unwrap().1.hash))
            .collect()
    }
}

fn hashes(blocks: &[Block]) -> Vec<BlockHash> {
    blocks.iter().map(Block::block_hash).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn new_blocks_are_indexed_within_a_second() {
    let blocks = chain(30);
    let node = FakeNode::start(&blocks[..20]);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(19).await;

    for len in 21..=25 {
        node.set_chain(&blocks[..len]);
        assert!(running.wait_for(len - 1).await < Duration::from_secs(1));
    }

    // One announcement for several blocks.
    node.set_chain(&blocks);
    running.wait_for(29).await;
    assert_eq!(running.hashes(), hashes(&blocks));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_is_made_again() {
    let blocks = chain(12);
    let node = FakeNode::start(&blocks[..10]);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(9).await;

    // Nobody hears about this block.
    node.drop_connections();
    *node.blocks.lock().unwrap() = blocks[..11].to_vec();
    running.wait_for(10).await;

    node.set_chain(&blocks);
    running.wait_for(11).await;
    assert_eq!(running.hashes(), hashes(&blocks));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reorg_stops_with_an_error_and_changes_nothing() {
    let blocks = chain(10);
    let node = FakeNode::start(&blocks);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(9).await;

    let mut other = blocks[..9].to_vec();
    for nonce in 0..2 {
        let mut block = block(vec![coinbase(100 + nonce)]);
        block.header.prev_blockhash = other.last().unwrap().block_hash();
        other.push(block);
    }
    node.set_chain(&other);

    let result = tokio::time::timeout(Duration::from_secs(10), running.task).await;
    assert!(matches!(
        result.expect("stops").unwrap(),
        Err(FollowError::Headers(HeaderSyncError::NotOnChain { .. }))
    ));
    let blocks_db = BlocksDb::open(&running.main).unwrap();
    let rtxn = running.main.read_txn().unwrap();
    assert_eq!(blocks_db.entries(&rtxn).unwrap().count(), 10);
}

#[tokio::test(flavor = "multi_thread")]
async fn several_peers_are_followed_past_the_bad_ones() {
    let blocks = chain(100);
    let unused = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let node = FakeNode::start(&blocks[..90]);
    let drops = FakeNode::start_as(&blocks[..90], Behavior::DropsOnGetData);
    let genesis = blocks[0].block_hash();
    let mut running = Running::start_with(vec![unused, drops.addr, node.addr], genesis, None);
    running.wait_for(89).await;

    drops.set_chain(&blocks);
    node.set_chain(&blocks);
    running.wait_for(99).await;
    assert_eq!(running.hashes(), hashes(&blocks));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_header_peer_is_left_for_another() {
    let blocks = chain(30);
    let slow = FakeNode::start_as(&blocks, Behavior::SlowHeaders);
    let node = FakeNode::start(&blocks);
    let genesis = blocks[0].block_hash();
    let mut running = Running::start_with(vec![slow.addr, node.addr], genesis, None);

    let took = running.wait_for(29).await;
    assert!(took < Duration::from_secs(8), "{took:?}");
    assert_eq!(running.hashes(), hashes(&blocks));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_last_height_ends_the_run() {
    let blocks = chain(12);
    let node = FakeNode::start(&blocks);

    for (last_height, indexed) in [(7, 8), (11, 12), (50, 12)] {
        let running = Running::start_until(&node, blocks[0].block_hash(), Some(last_height));
        let main = running.main.clone();
        let result = tokio::time::timeout(Duration::from_secs(10), running.task).await;
        result.expect("stops").unwrap().unwrap();

        let blocks_db = BlocksDb::open(&main).unwrap();
        let rtxn = main.read_txn().unwrap();
        assert_eq!(blocks_db.entries(&rtxn).unwrap().count(), indexed);
    }
}

#[tokio::test]
async fn the_first_connection_must_succeed() {
    let unused = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let node = FakeNode::at(unused);
    let running = Running::start(&node, BlockHash::all_zeros());
    assert!(matches!(
        running.task.await.unwrap(),
        Err(FollowError::Connect(_))
    ));
}
