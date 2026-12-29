//! Single blocks from fake peers, the bad ones among them.

mod common;

use std::sync::atomic::Ordering;

use bitcoin::p2p::Magic;
use common::node::{Behavior, FakeNode, linked_chain};
use ingest::block_source::BlockAccess;
use ingest::fetch::FetchError;
use ingest::single_fetch::PeerBlocks;

#[test]
fn blocks_come_in_any_order_past_peers_that_fail() {
    let blocks = linked_chain(5);
    let gone = FakeNode::at("127.0.0.1:1".parse().unwrap());
    let bad = [
        Behavior::Pruned,
        Behavior::DropsOnGetData,
        Behavior::SendsWrongBlocks,
    ]
    .map(|behavior| FakeNode::start_as(&blocks, behavior));
    let good = FakeNode::start(&blocks);
    let peers = [&gone, &bad[0], &bad[1], &bad[2], &good].map(|node| node.addr);

    let mut source = PeerBlocks::new(peers.to_vec(), Magic::REGTEST);
    for at in [3, 0, 4, 3] {
        assert_eq!(source.block(blocks[at].block_hash()).unwrap(), blocks[at]);
    }
    let asked = |node: &FakeNode| node.requests.load(Ordering::Relaxed);
    // The connection that worked is kept, and a pruned peer is never asked.
    assert_eq!(bad.each_ref().map(asked), [0, 1, 1]);
    assert_eq!(asked(&good), 4);
}

#[test]
fn a_connection_that_was_closed_is_made_again() {
    let blocks = linked_chain(3);
    let node = FakeNode::start(&blocks);
    let mut source = PeerBlocks::new(vec![node.addr], Magic::REGTEST);
    assert_eq!(source.block(blocks[1].block_hash()).unwrap(), blocks[1]);
    node.drop_connections();
    assert_eq!(source.block(blocks[2].block_hash()).unwrap(), blocks[2]);
}

#[test]
fn it_ends_when_every_peer_failed() {
    let blocks = linked_chain(2);
    let wrong = FakeNode::start_as(&blocks, Behavior::SendsWrongBlocks);
    let mut source = PeerBlocks::new(vec![wrong.addr], Magic::REGTEST);
    let failed = source.block(blocks[1].block_hash());
    assert!(matches!(failed, Err(FetchError::UnexpectedBlock { .. })));

    let mut source = PeerBlocks::new(Vec::new(), Magic::REGTEST);
    let failed = source.block(blocks[1].block_hash());
    assert!(matches!(failed, Err(FetchError::NoPeer)));
}
