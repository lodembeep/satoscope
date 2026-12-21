//! Follows a small fake node that speaks just enough of the P2P protocol.

mod common;

use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin::block::Header;
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::hashes::Hash;
use bitcoin::p2p::address::Address;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::p2p::message_blockdata::Inventory;
use bitcoin::p2p::message_network::VersionMessage;
use bitcoin::p2p::{Magic, ServiceFlags};
use bitcoin::{Block, BlockHash};
use common::{block, coinbase};
use index::blocks::BlocksDb;
use ingest::follow::{Config, Event, FollowError, follow};
use ingest::header_sync::HeaderSyncError;
use tokio::sync::{mpsc, oneshot};

const MAGIC: Magic = Magic::REGTEST;

fn chain(len: u32) -> Vec<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    for height in 0..len {
        let mut block = block(vec![coinbase(height)]);
        if let Some(previous) = blocks.last() {
            block.header.prev_blockhash = previous.block_hash();
        }
        blocks.push(block);
    }
    blocks
}

fn send(stream: &mut TcpStream, message: NetworkMessage) {
    // The other side may be gone, which is part of what is tested.
    let _ = RawNetworkMessage::new(MAGIC, message).consensus_encode(stream);
}

#[derive(Clone)]
struct FakeNode {
    addr: SocketAddr,
    blocks: Arc<Mutex<Vec<Block>>>,
    connections: Arc<Mutex<Vec<TcpStream>>>,
}

impl FakeNode {
    fn start(blocks: &[Block]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let node = Self {
            addr: listener.local_addr().unwrap(),
            blocks: Arc::new(Mutex::new(blocks.to_vec())),
            connections: Arc::default(),
        };

        thread::spawn({
            let node = node.clone();
            move || {
                for stream in listener.incoming() {
                    let stream = stream.unwrap();
                    stream.set_nodelay(true).unwrap();
                    let node = node.clone();
                    thread::spawn(move || node.serve(stream));
                }
            }
        });

        node
    }

    fn serve(&self, mut stream: TcpStream) {
        while let Ok(message) = RawNetworkMessage::consensus_decode(&mut stream) {
            match message.into_payload() {
                NetworkMessage::Version(_) => {
                    let addr = Address::new(&self.addr, ServiceFlags::NONE);
                    let version = VersionMessage::new(
                        ServiceFlags::NONE,
                        0,
                        addr.clone(),
                        addr,
                        0,
                        String::new(),
                        0,
                    );
                    send(&mut stream, NetworkMessage::Version(version));
                    send(&mut stream, NetworkMessage::Verack);
                }
                NetworkMessage::Verack => self
                    .connections
                    .lock()
                    .unwrap()
                    .push(stream.try_clone().unwrap()),
                NetworkMessage::GetHeaders(request) => {
                    let blocks = self.blocks.lock().unwrap();
                    // Like Bitcoin Core, starts after genesis if it does not
                    // know the block.
                    let known = blocks
                        .iter()
                        .position(|block| block.block_hash() == request.locator_hashes[0])
                        .unwrap_or(0);
                    let headers: Vec<Header> = blocks[known + 1..]
                        .iter()
                        .map(|block| block.header)
                        .collect();
                    send(&mut stream, NetworkMessage::Headers(headers));
                }
                NetworkMessage::GetData(items) => {
                    let blocks = self.blocks.lock().unwrap();
                    for item in items {
                        let Inventory::WitnessBlock(hash) = item else {
                            panic!("unexpected request: {item:?}");
                        };
                        let block = blocks.iter().find(|block| block.block_hash() == hash);
                        send(&mut stream, NetworkMessage::Block(block.unwrap().clone()));
                    }
                }
                other => panic!("unexpected message: {}", other.cmd()),
            }
        }
    }

    /// Replaces the chain and announces its tip to everyone connected.
    fn set_chain(&self, blocks: &[Block]) {
        *self.blocks.lock().unwrap() = blocks.to_vec();
        self.announce(blocks.last().unwrap().block_hash());
    }

    fn announce(&self, hash: BlockHash) {
        for stream in self.connections.lock().unwrap().iter_mut() {
            send(stream, NetworkMessage::Inv(vec![Inventory::Block(hash)]));
        }
    }

    fn drop_connections(&self) {
        for stream in self.connections.lock().unwrap().drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}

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
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let main = index::open_env(dirs[0].path()).unwrap();
        let utxo = index::utxo::open_env(dirs[1].path()).unwrap();
        let (events, up_to_date) = mpsc::unbounded_channel();
        let (shutdown, stopped) = oneshot::channel();

        let config = Config {
            addr: node.addr,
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
    let node = FakeNode {
        addr: unused,
        blocks: Arc::default(),
        connections: Arc::default(),
    };
    let running = Running::start(&node, BlockHash::all_zeros());
    assert!(matches!(
        running.task.await.unwrap(),
        Err(FollowError::Connect(_))
    ));
}
