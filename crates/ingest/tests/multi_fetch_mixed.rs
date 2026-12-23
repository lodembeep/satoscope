//! Downloads from fake peers of very different speeds, as public peers are:
//! most of them slow, a few fast, some that stop sending.

mod common;

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin::OutPoint;
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::p2p::address::Address;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::p2p::message_blockdata::Inventory;
use bitcoin::p2p::message_network::VersionMessage;
use bitcoin::p2p::{Magic, ServiceFlags};
use bitcoin::{Block, BlockHash};
use common::node::linked_chain;
use common::{Random, script, tx};
use ingest::block_source::BlockSource;
use ingest::memory::CEILING;
use ingest::multi_fetch::MultiPeerSource;

const MAGIC: Magic = Magic::REGTEST;

/// Times each block was sent whole, by all the peers of a download.
type Sends = Arc<Mutex<HashMap<BlockHash, u32>>>;

/// What a fake peer is like.
#[derive(Clone, Copy, Debug)]
struct Peer {
    /// Bytes a second it sends.
    rate: u64,
    /// Milliseconds before it answers a `getdata`: the round trip.
    latency: u64,
    /// Blocks it sends before it stops answering, if it does.
    stalls_after: Option<usize>,
}

impl Peer {
    /// Whether it is one of the slowest kind, under 50 kB/s.
    fn is_slow(&self) -> bool {
        self.rate <= 50_000
    }
}

/// A fake peer at work, and what it did.
struct Running {
    addr: SocketAddr,
    /// Bytes of blocks it sent.
    sent: Arc<AtomicU64>,
    /// The most blocks it was asked for at once.
    most_asked: Arc<AtomicUsize>,
    /// When it was connected to.
    connections: Arc<Mutex<Vec<Instant>>>,
}

fn send(stream: &mut TcpStream, message: NetworkMessage) -> bool {
    RawNetworkMessage::new(MAGIC, message)
        .consensus_encode(stream)
        .is_ok()
}

/// Answers each `getdata` after the peer's latency, sending its blocks at
/// its rate, in ten pieces a second.
#[expect(clippy::too_many_arguments, reason = "a fake peer's counters")]
fn serve(
    mut stream: TcpStream,
    addr: SocketAddr,
    blocks: &[Block],
    index: &HashMap<BlockHash, usize>,
    peer: Peer,
    sent: &AtomicU64,
    most_asked: &AtomicUsize,
    sends: &Sends,
) {
    let mut given = 0;
    while let Ok(message) = RawNetworkMessage::consensus_decode(&mut stream) {
        match message.into_payload() {
            NetworkMessage::Version(_) => {
                let me = Address::new(&addr, ServiceFlags::NONE);
                let version = VersionMessage::new(
                    ServiceFlags::NETWORK,
                    0,
                    me.clone(),
                    me,
                    0,
                    String::new(),
                    0,
                );
                send(&mut stream, NetworkMessage::Version(version));
                send(&mut stream, NetworkMessage::Verack);
            }
            NetworkMessage::GetData(items) => {
                most_asked.fetch_max(items.len(), Ordering::Relaxed);
                thread::sleep(Duration::from_millis(peer.latency));
                for item in items {
                    let Inventory::WitnessBlock(hash) = item else {
                        continue;
                    };
                    if peer.stalls_after.is_some_and(|after| given >= after) {
                        thread::sleep(Duration::from_secs(3600));
                    }
                    let mut bytes = Vec::new();
                    let block = blocks[index[&hash]].clone();
                    RawNetworkMessage::new(MAGIC, NetworkMessage::Block(block))
                        .consensus_encode(&mut bytes)
                        .unwrap();
                    let piece = usize::try_from(peer.rate / 10).unwrap().max(1);
                    for part in bytes.chunks(piece) {
                        let next = Instant::now() + Duration::from_millis(100);
                        if stream.write_all(part).is_err() {
                            return;
                        }
                        sent.fetch_add(part.len() as u64, Ordering::Relaxed);
                        if let Some(left) = next.checked_duration_since(Instant::now()) {
                            thread::sleep(left);
                        }
                    }
                    given += 1;
                    *sends.lock().unwrap().entry(hash).or_insert(0) += 1;
                }
            }
            _ => {}
        }
    }
}

fn start(
    blocks: &Arc<Vec<Block>>,
    index: &Arc<HashMap<BlockHash, usize>>,
    peer: Peer,
    sends: &Sends,
) -> Running {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let sent = Arc::new(AtomicU64::new(0));
    let most_asked = Arc::new(AtomicUsize::new(0));
    let connections = Arc::new(Mutex::new(Vec::new()));
    let running = Running {
        addr,
        sent: Arc::clone(&sent),
        most_asked: Arc::clone(&most_asked),
        connections: Arc::clone(&connections),
    };
    let (blocks, index, sends) = (Arc::clone(blocks), Arc::clone(index), Arc::clone(sends));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            stream.set_nodelay(true).unwrap();
            connections.lock().unwrap().push(Instant::now());
            let (blocks, index) = (Arc::clone(&blocks), Arc::clone(&index));
            let (sent, most_asked) = (Arc::clone(&sent), Arc::clone(&most_asked));
            let sends = Arc::clone(&sends);
            thread::spawn(move || {
                serve(
                    stream,
                    addr,
                    &blocks,
                    &index,
                    peer,
                    &sent,
                    &most_asked,
                    &sends,
                );
            });
        }
    });
    running
}

/// `len` blocks of 100 to 300 kB.
fn chain(len: u32) -> Vec<Block> {
    let mut random = Random(3);
    let mut blocks = linked_chain(len);
    for block in &mut blocks {
        let size = 100_000 + random.below(200_000);
        // The header, and so the hash, stays the same.
        block
            .txdata
            .push(tx(&[OutPoint::null()], vec![script(&vec![0; size])]));
    }
    blocks
}

/// `count` peers: 60% at 10 to 50 kB/s, 25% at 100 to 300 kB/s, 10% at 1 to
/// 2 MB/s, and 5% at 50 kB/s that stop after up to 4 blocks, with round
/// trips of 50 to 300 ms.
fn mixed(count: usize) -> Vec<Peer> {
    let mut random = Random(9);
    let mut rate = |from: usize, span: usize| (from + random.below(span)) as u64;
    (0..count)
        .map(|_| {
            let latency = rate(50, 250);
            match rate(0, 100) {
                0..60 => Peer {
                    rate: rate(10_000, 40_000),
                    latency,
                    stalls_after: None,
                },
                60..85 => Peer {
                    rate: rate(100_000, 200_000),
                    latency,
                    stalls_after: None,
                },
                85..95 => Peer {
                    rate: rate(1_000_000, 1_000_000),
                    latency,
                    stalls_after: None,
                },
                _ => Peer {
                    rate: 50_000,
                    latency,
                    stalls_after: Some(usize::try_from(rate(0, 5)).unwrap()),
                },
            }
        })
        .collect()
}

/// What a download did. It checks behavior only: what each peer was asked
/// for and what the memory held, never how fast it went, which depends on
/// the machine. The speeds are printed, for a person to read.
#[derive(Debug)]
struct Run {
    /// Whether every block arrived, in order.
    complete: bool,
    /// Bytes read, and bytes the peers sent, copies included.
    read: u64,
    sent: u64,
    /// The peers asked for more blocks at once than they send in 5 s, as
    /// their rate and the asked count.
    asked_too_much: Vec<(u64, usize)>,
    /// The most times one block was sent whole.
    most_sends: u32,
    replaced: usize,
    most_held: u64,
    /// Connections to addresses connected to before.
    reconnections: usize,
    /// The time the download took, printed only, and for the reconnections.
    took: Duration,
}

/// Downloads `blocks` from `peers` with `budget` bytes for the blocks ahead,
/// giving up after `limit`.
fn download(blocks: &Arc<Vec<Block>>, peers: &[Peer], budget: u64, limit: Duration) -> Run {
    let index: Arc<HashMap<BlockHash, usize>> = Arc::new(
        blocks
            .iter()
            .enumerate()
            .map(|(at, block)| (block.block_hash(), at))
            .collect(),
    );
    let sends = Sends::default();
    let running: Vec<Running> = peers
        .iter()
        .map(|&peer| start(blocks, &index, peer, &sends))
        .collect();
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
    let addrs = running.iter().map(|peer| peer.addr).collect();
    let mut source = MultiPeerSource::within(addrs, MAGIC, &hashes, budget, 100);
    let handle = source.handle();

    let start = Instant::now();
    let (mut got, mut read) = (0, 0);
    while got < hashes.len() && start.elapsed() < limit {
        let Some(block) = source.next_block().unwrap() else {
            break;
        };
        assert_eq!(block.block_hash(), hashes[got], "in order");
        got += 1;
        read += block.total_size() as u64;
    }
    let took = start.elapsed();
    // A chunk is what the peer sends in about 5 s, at least one block, and
    // a peer measures at most its rate: blocks are 100 kB at least.
    let asked_too_much = peers
        .iter()
        .zip(&running)
        .map(|(peer, running)| (peer.rate, running.most_asked.load(Ordering::Relaxed)))
        .filter(|&(rate, asked)| asked > usize::try_from(rate * 5 / 100_000).unwrap().max(1))
        .collect();
    let most_sends = sends.lock().unwrap().values().copied().max().unwrap_or(0);
    let reconnections = running
        .iter()
        .map(|peer| peer.connections.lock().unwrap().len().saturating_sub(1))
        .sum();
    let run = Run {
        complete: got == hashes.len(),
        read,
        sent: running
            .iter()
            .map(|peer| peer.sent.load(Ordering::Relaxed))
            .sum(),
        asked_too_much,
        most_sends,
        replaced: handle.take_replaced().len(),
        most_held: handle.most_held_bytes(),
        reconnections,
        took,
    };
    handle.close();
    #[expect(clippy::cast_precision_loss, reason = "a test needs no precision")]
    let rate = read as f64 / took.as_secs_f64() / 1e6;
    // Printed for a person to read, never checked.
    eprintln!("{} peers, {rate:.1} MB/s: {run:?}", peers.len());
    run
}

/// Checks what every download must do: every block, each sent whole at
/// most three times (the first peer and up to two helpers), no peer asked
/// for more than it sends in about 5 s, the memory held to `budget` beyond
/// the reader's next block, and reconnections no more than 10 a second.
/// With `fast` peers among them, few bytes are copies: then a late block
/// is rare. When all are slow, or the memory is short, it is common, and
/// each costs a block.
fn behaves(run: &Run, budget: u64, fast: bool) {
    assert!(run.complete, "{run:?}");
    assert!(run.most_sends <= 3, "{run:?}");
    assert!(run.asked_too_much.is_empty(), "{run:?}");
    #[expect(clippy::cast_precision_loss, reason = "a test needs no precision")]
    let copies = run.sent as f64 / run.read as f64;
    assert!(
        !fast || copies <= 1.05,
        "{copies:.3} bytes sent a byte read: {run:?}"
    );
    let next = 300_000 * (ingest::memory::DECODED + 1);
    assert!(run.most_held <= budget + next, "{budget} bytes: {run:?}");
    #[expect(clippy::cast_precision_loss, reason = "a test needs no precision")]
    let reconnections = run.reconnections as f64;
    assert!(
        reconnections <= 10.0 * run.took.as_secs_f64() + 1.0,
        "{run:?}"
    );
}

/// Long enough for any machine: a test that needs it has failed anyway.
const LIMIT: Duration = Duration::from_mins(20);

#[test]
#[ignore = "minutes: 2,000 blocks of 100 to 300 kB from 150 and 200 peers of mixed speeds"]
fn mixed_peers_each_get_what_suits_them() {
    let blocks = Arc::new(chain(2000));
    for count in [150, 200] {
        let run = download(&blocks, &mixed(count), CEILING.ahead, LIMIT);
        behaves(&run, CEILING.ahead, true);
    }
}

#[test]
#[ignore = "minutes: 300 blocks from 89 peers, all at 10 to 50 kB/s"]
fn slow_peers_alone_stay() {
    let blocks = Arc::new(chain(300));
    let peers: Vec<Peer> = mixed(150)
        .into_iter()
        .filter(|peer| peer.is_slow() && peer.stalls_after.is_none())
        .collect();
    let run = download(&blocks, &peers, CEILING.ahead, LIMIT);
    behaves(&run, CEILING.ahead, false);
    // All slow: the best of them count as fast, and few are replaced.
    assert!(run.replaced <= 10, "{run:?}");
}

#[test]
#[ignore = "minutes: 300 blocks from 150 peers of mixed speeds within 1 GB"]
fn the_smallest_memory_limit_holds_with_mixed_peers() {
    let budget = ingest::memory::split(ingest::memory::MIN_GB * 1_000_000_000, None)
        .unwrap()
        .queues
        .ahead;
    let blocks = Arc::new(chain(300));
    let run = download(&blocks, &mixed(150), budget, LIMIT);
    behaves(&run, budget, false);
}

#[test]
fn peers_that_stop_sending_hold_up_nothing() {
    // Three peers stop answering for an hour, after none, one and three
    // blocks: every block still arrives, from the others.
    let blocks = Arc::new(chain(300));
    let fast = Peer {
        rate: 2_000_000,
        latency: 50,
        stalls_after: None,
    };
    let stuck = |after| Peer {
        rate: 2_000_000,
        latency: 50,
        stalls_after: Some(after),
    };
    let peers = [fast, stuck(0), fast, stuck(1), fast, stuck(3), fast];
    let run = download(&blocks, &peers, CEILING.ahead, LIMIT);
    behaves(&run, CEILING.ahead, true);
}
