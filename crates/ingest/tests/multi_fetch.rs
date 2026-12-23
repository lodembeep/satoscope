//! Downloads from several fake nodes at once, some of them bad.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin::OutPoint;
use bitcoin::p2p::Magic;
use bitcoin::{Block, BlockHash};
use common::node::{Behavior, FakeNode, linked_chain};
use common::{script, tx};
use ingest::block_source::BlockSource;
use ingest::fetch::FetchError;
use ingest::memory::CEILING;
use ingest::multi_fetch::{DEFAULT_PEERS, MultiPeerSource, Replaced, peers_that_fit};

fn source(peers: &[&FakeNode], blocks: &[Block]) -> MultiPeerSource {
    let peers: Vec<SocketAddr> = peers.iter().map(|node| node.addr).collect();
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
    MultiPeerSource::new(peers, Magic::REGTEST, &hashes)
}

fn read_all(source: &mut MultiPeerSource) -> Vec<Block> {
    std::iter::from_fn(|| source.next_block().unwrap()).collect()
}

#[test]
fn blocks_come_in_order_and_every_peer_helps() {
    // More than are handed out ahead, and not a whole number of chunks.
    let blocks = linked_chain(1005);
    let nodes = [(); 4].map(|()| FakeNode::start(&blocks));

    let mut source = source(&nodes.each_ref(), &blocks);
    assert_eq!(read_all(&mut source), blocks);
    assert!(source.next_block().unwrap().is_none(), "stays at the end");

    let requests = nodes.map(|node| node.requests.load(Ordering::Relaxed));
    assert!(requests.iter().all(|&count| count > 0), "{requests:?}");
}

#[test]
fn bad_peers_are_replaced() {
    let blocks = linked_chain(200);
    let honest = FakeNode::start(&blocks);
    let drops = FakeNode::start_as(&blocks, Behavior::DropsOnGetData);
    let wrong = FakeNode::start_as(&blocks, Behavior::SendsWrongBlocks);
    let pruned = FakeNode::start_as(&blocks, Behavior::Pruned);

    let mut source = source(&[&drops, &wrong, &pruned, &honest], &blocks);
    let handle = source.handle();
    assert_eq!(handle.wanted(), 4);
    assert_eq!(read_all(&mut source), blocks);

    let replaced = handle.take_replaced();
    let was_replaced = |node: &FakeNode| replaced.iter().any(|gone| gone.peer == node.addr);
    assert!(was_replaced(&drops) && was_replaced(&wrong), "{replaced:?}");
    assert!(
        !was_replaced(&honest) && !was_replaced(&pruned),
        "{replaced:?}"
    );
    assert!(handle.take_replaced().is_empty(), "each one is told once");
    assert_eq!(pruned.requests.load(Ordering::Relaxed), 0);
}

#[test]
fn a_mute_peer_does_not_hold_up_the_others() {
    let blocks = linked_chain(100);
    let mute = FakeNode::start_as(&blocks, Behavior::Mute);
    let honest = FakeNode::start(&blocks);

    let start = Instant::now();
    let mut source = source(&[&mute, &honest], &blocks);
    assert_eq!(read_all(&mut source), blocks);

    // Before the 30 seconds after which a silent connection fails.
    assert!(start.elapsed() < Duration::from_secs(25));
}

#[test]
fn a_slow_chunk_gets_one_helper_which_keeps_its_peer() {
    // The workers run out of work at the window ahead, while the first chunk
    // takes 4 seconds. The helper joins after 3, is just as slow, and loses.
    // The work left after that is enough for a new peer to get some.
    let blocks = linked_chain(1100);
    let slow = [(); 50].map(|()| FakeNode::start_as(&blocks, Behavior::SlowAtGenesis));
    let spare = FakeNode::start(&blocks);

    let mut peers: Vec<&FakeNode> = slow.iter().collect();
    peers.push(&spare);
    let addrs: Vec<SocketAddr> = peers.iter().map(|node| node.addr).collect();
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
    let mut source = MultiPeerSource::within(addrs, Magic::REGTEST, &hashes, CEILING.ahead, 16);
    assert_eq!(read_all(&mut source), blocks);

    let on_first_chunk: usize = slow
        .iter()
        .map(|node| node.genesis_requests.load(Ordering::Relaxed))
        .sum();
    assert_eq!(on_first_chunk, 2, "the first worker and one helper");
    assert_eq!(
        spare.requests.load(Ordering::Relaxed),
        0,
        "no peer was replaced"
    );
}

/// Blocks of about 1.1 MB, big enough to count toward a peer's speed.
fn big_chain(len: u32) -> Vec<Block> {
    let mut blocks = linked_chain(len);
    for block in &mut blocks {
        // The header, and so the hash, stays the same.
        block
            .txdata
            .push(tx(&[OutPoint::null()], vec![script(&[0; 1_100_000])]));
    }
    blocks
}

#[test]
fn fast_peers_make_room_for_more_and_a_slow_one_is_replaced() {
    let blocks = big_chain(200);
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();
    let shared = Arc::new(Mutex::new(blocks));
    let slow = FakeNode::start_sharing(&shared, Behavior::Throttled);
    let fast: Vec<FakeNode> = (0..24)
        .map(|_| FakeNode::start_sharing(&shared, Behavior::Honest))
        .collect();

    let mut peers = vec![slow.addr];
    peers.extend(fast.iter().map(|node| node.addr));
    // Fewer workers than the 13 chunks of 16 blocks, so that each one gets
    // some of them, the slow one too.
    let mut source = MultiPeerSource::within(peers, Magic::REGTEST, &hashes, CEILING.ahead, 12);
    let handle = source.handle();
    assert_eq!(handle.wanted(), 12);

    let mut most = 0;
    for hash in &hashes {
        let block = source.next_block().unwrap().expect("a block");
        assert_eq!(block.block_hash(), *hash, "in order");
        most = most.max(handle.wanted());
    }
    assert!(source.next_block().unwrap().is_none());
    assert!(most > 12, "{most}");

    // It learns that it lost once its block is done, which no longer
    // waits for the slow sending.
    slow.released.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut replaced = Vec::new();
    while !replaced
        .iter()
        .any(|gone: &Replaced| gone.peer == slow.addr)
    {
        assert!(Instant::now() < deadline, "{replaced:?}");
        thread::sleep(Duration::from_millis(100));
        replaced.extend(handle.take_replaced());
    }
}

#[test]
fn closing_wakes_up_the_reader() {
    let blocks = linked_chain(10);
    let mute = FakeNode::start_as(&blocks, Behavior::Mute);
    let mut source = source(&[&mute], &blocks);

    let handle = source.handle();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        handle.close();
    });

    let start = Instant::now();
    assert!(matches!(source.next_block(), Err(FetchError::NoPeer)));
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn nothing_to_download_is_the_end() {
    let node = FakeNode::start(&linked_chain(1));
    assert!(source(&[&node], &[]).next_block().unwrap().is_none());
}

#[test]
fn a_download_with_room_for_one_block_still_gets_every_block() {
    let blocks = linked_chain(300);
    let nodes = [(); 4].map(|()| FakeNode::start(&blocks));
    let peers: Vec<SocketAddr> = nodes.iter().map(|node| node.addr).collect();
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();

    for budget in [0, 12_000_000, 40_000_000] {
        let mut source = MultiPeerSource::within(
            peers.clone(),
            Magic::REGTEST,
            &hashes,
            budget,
            DEFAULT_PEERS,
        );
        assert_eq!(read_all(&mut source), blocks, "budget {budget}");
    }
}

/// What a download from `peers` peers of different speeds took.
struct Paced {
    took: Duration,
    /// Peers that were asked for blocks.
    asked: usize,
    most_held: u64,
}

fn paced_download(blocks: &[Block], peers: u64, budget: u64) -> Paced {
    let shared = Arc::new(Mutex::new(blocks.to_vec()));
    // Between 100 and 280 ms a block of 20 kB: 70 to 200 kB/s.
    let nodes: Vec<FakeNode> = (0..peers)
        .map(|peer| FakeNode::start_sharing(&shared, Behavior::Paced(100 + 20 * (peer % 10))))
        .collect();
    let addrs: Vec<SocketAddr> = nodes.iter().map(|node| node.addr).collect();
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();

    let start = Instant::now();
    let count = nodes.len();
    let mut source = MultiPeerSource::within(addrs, Magic::REGTEST, &hashes, budget, count);
    let handle = source.handle();
    for hash in &hashes {
        let block = source.next_block().unwrap().expect("a block");
        assert_eq!(block.block_hash(), *hash, "in order");
    }

    Paced {
        took: start.elapsed(),
        asked: nodes
            .iter()
            .filter(|node| node.requests.load(Ordering::Relaxed) > 0)
            .count(),
        most_held: handle.most_held_bytes(),
    }
}

#[test]
fn a_hundred_peers_all_have_work_and_are_faster_than_25_within_the_budget() {
    // Few enough that the fake nodes look them up quickly.
    let mut blocks = linked_chain(1200);
    for block in &mut blocks {
        block
            .txdata
            .push(tx(&[OutPoint::null()], vec![script(&[0; 20_000])]));
    }
    let budget = 100_000_000;
    assert_eq!(peers_that_fit(600_000_000), 100);

    let few = paced_download(&blocks, 25, budget);
    let many = paced_download(&blocks, 100, budget);
    for (peers, run) in [(25, &few), (100, &many)] {
        println!(
            "{peers} peers: {} asked, {:.1} s, {:.0} blocks/s, at most {} MB held",
            run.asked,
            run.took.as_secs_f64(),
            1200.0 / run.took.as_secs_f64(),
            run.most_held / 1_000_000,
        );
        assert!(run.most_held <= budget, "{} bytes", run.most_held);
    }
    assert_eq!((few.asked, many.asked), (25, 100));
    // Four times the peers: at least half as fast again, on a busy machine.
    assert!(
        many.took * 3 < few.took * 2,
        "{:?} {:?}",
        many.took,
        few.took
    );
}

/// Blocks of about 1.5 MB, like the ones of the chain far from the genesis.
fn huge_chain(len: u32) -> Vec<Block> {
    let mut blocks = linked_chain(len);
    for block in &mut blocks {
        // The header, and so the hash, stays the same.
        block
            .txdata
            .push(tx(&[OutPoint::null()], vec![script(&vec![0; 1_500_000])]));
    }
    blocks
}

/// What a download of big blocks from 100 slow peers took.
struct Resumed {
    took: Duration,
    received: usize,
    failure: Option<String>,
    /// Requests for blocks, all peers together.
    requests: usize,
    /// Peers that were asked for blocks.
    asked: usize,
    replaced: usize,
    most_held: u64,
}

fn resumed_download(blocks: &[Block], budget: u64) -> Resumed {
    let shared = Arc::new(Mutex::new(blocks.to_vec()));
    // 200 kB/s each: a block of 1.5 MB takes 7.5 seconds.
    let nodes: Vec<FakeNode> = (0..100)
        .map(|_| FakeNode::start_sharing(&shared, Behavior::Throttled))
        .collect();
    let addrs: Vec<SocketAddr> = nodes.iter().map(|node| node.addr).collect();
    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();

    let start = Instant::now();
    let mut source = MultiPeerSource::within(addrs, Magic::REGTEST, &hashes, budget, nodes.len());
    let handle = source.handle();
    let mut received = 0;
    let mut failure = None;
    for hash in &hashes {
        match source.next_block() {
            Ok(Some(block)) => {
                assert_eq!(block.block_hash(), *hash, "in order");
                received += 1;
            }
            Ok(None) => {
                failure = Some("the download ended early".to_string());
                break;
            }
            Err(error) => {
                failure = Some(error.to_string());
                break;
            }
        }
    }

    Resumed {
        took: start.elapsed(),
        received,
        failure,
        requests: nodes
            .iter()
            .map(|node| node.requests.load(Ordering::Relaxed))
            .sum(),
        asked: nodes
            .iter()
            .filter(|node| node.requests.load(Ordering::Relaxed) > 0)
            .count(),
        replaced: handle.take_replaced().len(),
        most_held: handle.most_held_bytes(),
    }
}

/// A sync that goes on from a far block asks 100 slow peers for big blocks
/// before it knows how large blocks are. It must not give up, nor ask for the
/// same block again and again when the budget is small.
#[test]
#[ignore = "takes a minute or two: 192 blocks of 1.5 MB from 100 peers at 200 kB/s"]
fn a_far_resume_over_100_slow_peers_finishes_without_asking_again_and_again() {
    let blocks = huge_chain(192);
    for budget in [CEILING.ahead, 500_000_000] {
        let resumed = resumed_download(&blocks, budget);
        eprintln!(
            "PROBE budget {} MB: took {:?}, {}/{} blocks, failure {:?}, requests {}, \
             peers asked {}, replaced {}, most held {} MB",
            budget / 1_000_000,
            resumed.took,
            resumed.received,
            blocks.len(),
            resumed.failure,
            resumed.requests,
            resumed.asked,
            resumed.replaced,
            resumed.most_held / 1_000_000
        );
        assert_eq!(resumed.failure, None, "budget {budget}");
        assert_eq!(resumed.received, blocks.len(), "budget {budget}");
        assert!(
            resumed.took < Duration::from_secs(120),
            "{:?}",
            resumed.took
        );
        // Each block is asked for once, a few twice for a helper. With
        // 500 MB the blocks do not all fit at once: a peer whose block has
        // no room waits with its connection open. At 1795e00 it was dropped
        // and asked again, 1,923 requests for the 192 blocks.
        assert!(
            resumed.requests <= 2 * blocks.len(),
            "budget {budget}: {} requests for {} blocks",
            resumed.requests,
            blocks.len()
        );
        assert_eq!(resumed.replaced, 0, "budget {budget}: nobody dropped");
    }
}
