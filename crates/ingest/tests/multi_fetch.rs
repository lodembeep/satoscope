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
use ingest::multi_fetch::{MultiPeerSource, Replaced};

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
    // The 50 workers run out of work 250 blocks ahead, while the first chunk
    // takes 4 seconds. The helper joins after 3, is just as slow, and loses.
    // The work left after that is enough for a new peer to get some.
    let blocks = linked_chain(1100);
    let slow = [(); 50].map(|()| FakeNode::start_as(&blocks, Behavior::SlowAtGenesis));
    let spare = FakeNode::start(&blocks);

    let mut peers: Vec<&FakeNode> = slow.iter().collect();
    peers.push(&spare);
    assert_eq!(read_all(&mut source(&peers, &blocks)), blocks);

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
    let mut source = MultiPeerSource::new(peers, Magic::REGTEST, &hashes);
    let handle = source.handle();
    assert_eq!(handle.wanted(), 16);

    let mut most = 0;
    for hash in &hashes {
        let block = source.next_block().unwrap().expect("a block");
        assert_eq!(block.block_hash(), *hash, "in order");
        most = most.max(handle.wanted());
    }
    assert!(source.next_block().unwrap().is_none());
    assert!(most > 16, "{most}");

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
        let mut source = MultiPeerSource::within(peers.clone(), Magic::REGTEST, &hashes, budget);
        assert_eq!(read_all(&mut source), blocks, "budget {budget}");
    }
}
