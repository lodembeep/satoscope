//! A fake node to download from.

use std::io::Write;
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use bitcoin::block::Header;
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::p2p::address::Address;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::p2p::message_blockdata::Inventory;
use bitcoin::p2p::message_network::VersionMessage;
use bitcoin::p2p::{Magic, ServiceFlags};
use bitcoin::{Block, BlockHash};

use super::{block, coinbase};

const MAGIC: Magic = Magic::REGTEST;

/// Blocks that link to each other, genesis first.
pub fn linked_chain(len: u32) -> Vec<Block> {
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

/// Sends 20,000 bytes every 100 ms, the rest at once when `released`.
fn send_slowly(stream: &mut TcpStream, message: NetworkMessage, released: &AtomicBool) {
    let mut bytes = Vec::new();
    RawNetworkMessage::new(MAGIC, message)
        .consensus_encode(&mut bytes)
        .unwrap();
    for piece in bytes.chunks(20_000) {
        if !released.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(100));
        }
        if stream.write_all(piece).is_err() {
            return;
        }
    }
}

/// How a fake node treats requests for blocks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    Honest,
    /// Never answers.
    Mute,
    DropsOnGetData,
    SendsWrongBlocks,
    /// Honest, but takes 4 seconds for a request that starts at genesis,
    /// shared over its blocks, and 40 ms per block from height 512 on.
    SlowAtGenesis,
    /// Honest, but takes 30 seconds to answer `getheaders`.
    SlowHeaders,
    /// Honest, but says that it does not have the old blocks.
    Pruned,
    /// Honest, but sends blocks at 200 kB/s.
    Throttled,
    /// Honest, but takes this many milliseconds before each block.
    Paced(u64),
}

/// A node that speaks just enough of the P2P protocol.
#[derive(Clone)]
pub struct FakeNode {
    pub addr: SocketAddr,
    behavior: Behavior,
    /// Number of `getdata` messages received.
    pub requests: Arc<AtomicUsize>,
    /// Number of those that start at genesis.
    pub genesis_requests: Arc<AtomicUsize>,
    /// Number of headers sent.
    pub headers_sent: Arc<AtomicUsize>,
    pub blocks: Arc<Mutex<Vec<Block>>>,
    connections: Arc<Mutex<Vec<TcpStream>>>,
    /// Once set, a throttled node sends at full speed: a test that has
    /// seen what it wanted from the slow sending need not wait for it.
    pub released: Arc<AtomicBool>,
}

impl FakeNode {
    /// A node that is not running.
    pub fn at(addr: SocketAddr) -> Self {
        Self {
            addr,
            behavior: Behavior::Honest,
            requests: Arc::default(),
            genesis_requests: Arc::default(),
            headers_sent: Arc::default(),
            blocks: Arc::default(),
            connections: Arc::default(),
            released: Arc::default(),
        }
    }

    pub fn start(blocks: &[Block]) -> Self {
        Self::start_as(blocks, Behavior::Honest)
    }

    pub fn start_as(blocks: &[Block], behavior: Behavior) -> Self {
        Self::start_sharing(&Arc::new(Mutex::new(blocks.to_vec())), behavior)
    }

    /// Starts a node with the same blocks as others, without a copy.
    pub fn start_sharing(blocks: &Arc<Mutex<Vec<Block>>>, behavior: Behavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let node = Self {
            behavior,
            blocks: Arc::clone(blocks),
            ..Self::at(listener.local_addr().unwrap())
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
                    let services = if self.behavior == Behavior::Pruned {
                        ServiceFlags::NETWORK_LIMITED
                    } else {
                        ServiceFlags::NETWORK
                    };
                    let version =
                        VersionMessage::new(services, 0, addr.clone(), addr, 0, String::new(), 0);
                    send(&mut stream, NetworkMessage::Version(version));
                    send(&mut stream, NetworkMessage::Verack);
                }
                NetworkMessage::Verack => self
                    .connections
                    .lock()
                    .unwrap()
                    .push(stream.try_clone().unwrap()),
                NetworkMessage::GetHeaders(request) => {
                    if self.behavior == Behavior::SlowHeaders {
                        thread::sleep(Duration::from_secs(30));
                    }
                    let blocks = self.blocks.lock().unwrap();
                    // Like Bitcoin Core, starts after the first block of the
                    // locator it has, or after genesis if none.
                    let known = request
                        .locator_hashes
                        .iter()
                        .find_map(|hash| {
                            blocks.iter().position(|block| block.block_hash() == *hash)
                        })
                        .unwrap_or(0);
                    let headers: Vec<Header> = blocks[known + 1..]
                        .iter()
                        .map(|block| block.header)
                        .collect();
                    self.headers_sent
                        .fetch_add(headers.len(), Ordering::Relaxed);
                    send(&mut stream, NetworkMessage::Headers(headers));
                }
                NetworkMessage::GetData(items) => {
                    self.requests.fetch_add(1, Ordering::Relaxed);
                    match self.behavior {
                        Behavior::Mute => continue,
                        Behavior::DropsOnGetData => {
                            let _ = stream.shutdown(Shutdown::Both);
                            return;
                        }
                        Behavior::SendsWrongBlocks => {
                            let wrong = block(vec![coinbase(9999)]);
                            send(&mut stream, NetworkMessage::Block(wrong));
                            continue;
                        }
                        Behavior::Honest
                        | Behavior::Pruned
                        | Behavior::SlowAtGenesis
                        | Behavior::SlowHeaders
                        | Behavior::Throttled
                        | Behavior::Paced(_) => {}
                    }
                    let genesis = self.blocks.lock().unwrap()[0].block_hash();
                    let at_genesis = items[0] == Inventory::WitnessBlock(genesis);
                    if at_genesis {
                        self.genesis_requests.fetch_add(1, Ordering::Relaxed);
                    }
                    let asked = items.len() as u64;
                    for item in items {
                        let Inventory::WitnessBlock(hash) = item else {
                            panic!("unexpected request: {item:?}");
                        };
                        // Not locked while sending, which other nodes may
                        // be doing with the same blocks.
                        let (height, block) = {
                            let blocks = self.blocks.lock().unwrap();
                            let height = blocks
                                .iter()
                                .position(|block| block.block_hash() == hash)
                                .unwrap();
                            (height, blocks[height].clone())
                        };
                        if self.behavior == Behavior::SlowAtGenesis {
                            let millis = match height {
                                _ if at_genesis => 4_000 / asked,
                                512.. => 40,
                                _ => 0,
                            };
                            thread::sleep(Duration::from_millis(millis));
                        }
                        if let Behavior::Paced(millis) = self.behavior {
                            thread::sleep(Duration::from_millis(millis));
                        }
                        let message = NetworkMessage::Block(block);
                        if self.behavior == Behavior::Throttled {
                            send_slowly(&mut stream, message, &self.released);
                        } else {
                            send(&mut stream, message);
                        }
                    }
                }
                other => panic!("unexpected message: {}", other.cmd()),
            }
        }
    }

    /// Replaces the chain and announces its tip to everyone connected.
    pub fn set_chain(&self, blocks: &[Block]) {
        *self.blocks.lock().unwrap() = blocks.to_vec();
        self.announce(blocks.last().unwrap().block_hash());
    }

    fn announce(&self, hash: BlockHash) {
        for stream in self.connections.lock().unwrap().iter_mut() {
            send(stream, NetworkMessage::Inv(vec![Inventory::Block(hash)]));
        }
    }

    pub fn drop_connections(&self) {
        for stream in self.connections.lock().unwrap().drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }
}
