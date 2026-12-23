//! Downloads from fake peers of very different speeds, as public peers are:
//! most of them slow, a few fast, some that stop sending.

mod common;

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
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
fn serve(
    mut stream: TcpStream,
    addr: SocketAddr,
    blocks: &[Block],
    index: &HashMap<BlockHash, usize>,
    peer: Peer,
    sent: &AtomicU64,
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
                }
            }
            _ => {}
        }
    }
}

fn start(blocks: &Arc<Vec<Block>>, index: &Arc<HashMap<BlockHash, usize>>, peer: Peer) -> Running {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let sent = Arc::new(AtomicU64::new(0));
    let connections = Arc::new(Mutex::new(Vec::new()));
    let running = Running {
        addr,
        sent: Arc::clone(&sent),
        connections: Arc::clone(&connections),
    };
    let (blocks, index) = (Arc::clone(blocks), Arc::clone(index));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            stream.set_nodelay(true).unwrap();
            connections.lock().unwrap().push(Instant::now());
            let (blocks, index, sent) =
                (Arc::clone(&blocks), Arc::clone(&index), Arc::clone(&sent));
            thread::spawn(move || serve(stream, addr, &blocks, &index, peer, &sent));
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

/// What a download did.
#[derive(Debug)]
struct Run {
    /// Bytes a second read after the first [`SETTLED`] blocks, 0 if there
    /// were fewer.
    settled_rate: f64,
    /// Bytes a second read over the whole run.
    rate: f64,
    /// Bytes read, and bytes the peers sent, copies included.
    read: u64,
    sent: u64,
    /// The longest the reader waited for a block after the first one.
    longest_wait: Duration,
    replaced: usize,
    most_held: u64,
    /// Connections a second after the first [`SETTLE`].
    settled_connections: f64,
}

/// Blocks read before the download counts as settled: the first round of
/// chunks goes to peers whose speed is not known yet.
const SETTLED: usize = 1000;

/// Time after which the connections count as settled.
const SETTLE: Duration = Duration::from_secs(20);

/// Downloads `blocks` from `peers` for at most `seconds`, with `budget`
/// bytes for the blocks ahead.
fn download(blocks: &Arc<Vec<Block>>, peers: &[Peer], budget: u64, seconds: u64) -> Run {
    let index: Arc<HashMap<BlockHash, usize>> = Arc::new(
        blocks
            .iter()
            .enumerate()
            .map(|(at, block)| (block.block_hash(), at))
            .collect(),
    );
    let running: Vec<Running> = peers
        .iter()
        .map(|&peer| start(blocks, &index, peer))
        .collect();
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
    let addrs = running.iter().map(|peer| peer.addr).collect();
    let mut source = MultiPeerSource::within(addrs, MAGIC, &hashes, budget, 100);
    let handle = source.handle();

    let start = Instant::now();
    let (mut got, mut read, mut longest_wait) = (0, 0, Duration::ZERO);
    let mut settled = None;
    let mut last = None;
    while start.elapsed() < Duration::from_secs(seconds) {
        let Some(block) = source.next_block().unwrap() else {
            break;
        };
        assert_eq!(block.block_hash(), hashes[got], "in order");
        let now = Instant::now();
        if let Some(last) = last {
            longest_wait = longest_wait.max(now - last);
        }
        last = Some(now);
        got += 1;
        read += block.total_size() as u64;
        if got == SETTLED {
            settled = Some((now, read));
        }
    }
    let took = start.elapsed().as_secs_f64();
    #[expect(clippy::cast_precision_loss, reason = "a test needs no precision")]
    let settled_rate = settled.map_or(0.0, |(since, before)| {
        (read - before) as f64 / since.elapsed().as_secs_f64()
    });
    let connections = running
        .iter()
        .flat_map(|peer| peer.connections.lock().unwrap().clone())
        .filter(|&at| at >= start + SETTLE)
        .count();
    #[expect(clippy::cast_precision_loss, reason = "a test needs no precision")]
    let run = Run {
        settled_rate,
        rate: read as f64 / took,
        read,
        sent: running
            .iter()
            .map(|peer| peer.sent.load(Ordering::Relaxed))
            .sum(),
        longest_wait,
        replaced: handle.take_replaced().len(),
        most_held: handle.most_held_bytes(),
        settled_connections: connections as f64 / (took - SETTLE.as_secs_f64()).max(1.0),
    };
    handle.close();
    eprintln!("{} peers: {run:?}", peers.len());
    run
}

/// Bytes a second the peers that are neither of the slowest kind nor
/// stalling can send.
fn capacity(peers: &[Peer], slow: bool) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "a test needs no precision")]
    let sum = peers
        .iter()
        .filter(|peer| peer.stalls_after.is_none() && peer.is_slow() == slow)
        .map(|peer| peer.rate)
        .sum::<u64>() as f64;
    sum
}

#[test]
#[ignore = "about two minutes: 4,000 blocks of 100 to 300 kB from 150 and 200 peers of mixed speeds"]
fn mixed_peers_give_most_of_what_the_fast_ones_can_send() {
    let blocks = Arc::new(chain(4000));
    let mut settled = Vec::new();
    for count in [150, 200] {
        let peers = mixed(count);
        let run = download(&blocks, &peers, CEILING.ahead, 120);
        let fast = capacity(&peers, false);
        assert!(
            run.settled_rate >= 0.5 * fast,
            "{count} peers: {:.1} of {:.1} MB/s",
            run.settled_rate / 1e6,
            fast / 1e6
        );
        #[expect(clippy::cast_precision_loss, reason = "a test needs no precision")]
        let copies = run.sent as f64 / run.read as f64;
        assert!(
            copies <= 1.05,
            "{count} peers: {copies:.3} bytes sent a byte read"
        );
        assert!(run.most_held <= CEILING.ahead, "{run:?}");
        assert!(run.settled_connections <= 10.0, "{run:?}");
        settled.push(run.settled_rate);
    }
    // More of them are slow: they take part of the work, and a chunk the
    // reader waits for is late more often.
    assert!(settled[1] >= 0.7 * settled[0], "{settled:?}");
}

#[test]
#[ignore = "a minute and a half: 89 peers, all at 10 to 50 kB/s"]
fn slow_peers_alone_give_most_of_what_they_can_and_stay() {
    let blocks = Arc::new(chain(4000));
    let peers: Vec<Peer> = mixed(150)
        .into_iter()
        .filter(|peer| peer.is_slow() && peer.stalls_after.is_none())
        .collect();
    let run = download(&blocks, &peers, CEILING.ahead, 90);
    let slow = capacity(&peers, true);
    assert!(
        run.rate >= 0.7 * slow,
        "{:.2} of {:.2} MB/s",
        run.rate / 1e6,
        slow / 1e6
    );
    assert!(run.replaced <= 10, "{run:?}");
}

#[test]
#[ignore = "a minute: 150 peers of mixed speeds within 1 GB"]
fn the_smallest_memory_limit_keeps_the_peers_at_work() {
    let budget = ingest::memory::split(ingest::memory::MIN_GB * 1_000_000_000, None)
        .unwrap()
        .queues
        .ahead;
    let blocks = Arc::new(chain(4000));
    let peers = mixed(150);
    let run = download(&blocks, &peers, budget, 60);
    // Besides the chunk the reader needs next, which always fits: here one
    // block of at most 300 kB.
    let next = 300_000 * (ingest::memory::DECODED + 1);
    assert!(run.most_held <= budget + next, "{budget} bytes: {run:?}");
    // Each peer at work counts as a block of the recent size, and a slow one
    // holds it for seconds: here the limit, not the peers, sets the pace.
    // The rules before these got about 1 MB/s.
    assert!(
        run.rate >= 0.75e6,
        "{:.2} MB/s within {budget} bytes",
        run.rate / 1e6
    );
}

#[test]
fn a_peer_that_stops_sending_never_holds_the_next_block_long() {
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
    let run = download(&blocks, &peers, CEILING.ahead, 120);
    assert!(run.longest_wait < Duration::from_secs(10), "{run:?}");
}
