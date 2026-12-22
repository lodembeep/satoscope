//! A fake node to download from.

use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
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

/// How a fake node treats requests for blocks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    Honest,
    /// Never answers.
    Mute,
    DropsOnGetData,
    SendsWrongBlocks,
    /// Honest, but takes 250 ms per block for a request that starts at
    /// genesis, and 40 ms from height 512 on.
    SlowAtGenesis,
    /// Honest, but takes 30 seconds to answer `getheaders`.
    SlowHeaders,
    /// Honest, but says that it does not have the old blocks.
    Pruned,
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
        }
    }

    pub fn start(blocks: &[Block]) -> Self {
        Self::start_as(blocks, Behavior::Honest)
    }

    pub fn start_as(blocks: &[Block], behavior: Behavior) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let node = Self {
            behavior,
            blocks: Arc::new(Mutex::new(blocks.to_vec())),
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
                        | Behavior::SlowHeaders => {}
                    }
                    let blocks = self.blocks.lock().unwrap().clone();
                    let at_genesis = items[0] == Inventory::WitnessBlock(blocks[0].block_hash());
                    if at_genesis {
                        self.genesis_requests.fetch_add(1, Ordering::Relaxed);
                    }
                    for item in items {
                        let Inventory::WitnessBlock(hash) = item else {
                            panic!("unexpected request: {item:?}");
                        };
                        let height = blocks
                            .iter()
                            .position(|block| block.block_hash() == hash)
                            .unwrap();
                        if self.behavior == Behavior::SlowAtGenesis {
                            let millis = match height {
                                _ if at_genesis => 250,
                                512.. => 40,
                                _ => 0,
                            };
                            thread::sleep(Duration::from_millis(millis));
                        }
                        send(&mut stream, NetworkMessage::Block(blocks[height].clone()));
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
