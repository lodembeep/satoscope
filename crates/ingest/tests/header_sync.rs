use std::os::unix::net::UnixStream;
use std::thread;
use std::time::Duration;

use bitcoin::block::{Header, Version};
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::hashes::Hash;
use bitcoin::p2p::Magic;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::pow::CompactTarget;
use bitcoin::{BlockHash, TxMerkleNode};
use ingest::header_sync::{HeaderSyncError, sync_headers};

fn header(prev_blockhash: BlockHash, time: u32) -> Header {
    Header {
        version: Version::ONE,
        prev_blockhash,
        merkle_root: TxMerkleNode::all_zeros(),
        time,
        bits: CompactTarget::from_consensus(0x207f_ffff),
        nonce: 0,
    }
}

/// Plays a peer that serves `headers`, then reports no more on the next
/// `getheaders`, checking that each request starts from the last header.
fn play_peer(mut stream: UnixStream, magic: Magic, genesis: BlockHash, headers: Vec<Header>) {
    let tip = headers.last().unwrap().block_hash();

    for (locator, reply) in [(genesis, headers), (tip, Vec::new())] {
        let message = RawNetworkMessage::consensus_decode(&mut stream).unwrap();
        let NetworkMessage::GetHeaders(request) = message.payload() else {
            panic!("expected getheaders, got {}", message.cmd());
        };
        assert_eq!(request.locator_hashes[0], locator);

        RawNetworkMessage::new(magic, NetworkMessage::Headers(reply))
            .consensus_encode(&mut stream)
            .unwrap();
    }
}

#[test]
fn sync_headers_returns_every_hash_in_chain_order() {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).block_hash();

    let mut expected = vec![genesis];
    let mut headers = Vec::new();
    for time in [100, 101, 102] {
        let header = header(*expected.last().unwrap(), time);
        expected.push(header.block_hash());
        headers.push(header);
    }

    let peer = thread::spawn(move || play_peer(theirs, magic, genesis, headers));

    let mut progress = Vec::new();
    let mut hashes = vec![genesis];
    sync_headers(&mut ours, magic, &mut hashes, None, |_, count| {
        progress.push(count);
    })
    .unwrap();
    assert_eq!(progress.last(), Some(&hashes.len()));
    peer.join().unwrap();

    assert_eq!(hashes, expected);
}

#[test]
fn a_slow_reply_fails_but_keeps_the_headers() {
    let (mut ours, mut theirs) = UnixStream::pair().unwrap();
    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).block_hash();
    let first = header(genesis, 100);
    let second = header(first.block_hash(), 101);

    let peer = thread::spawn(move || {
        for (delay, reply) in [(0, first), (300, second)] {
            RawNetworkMessage::consensus_decode(&mut theirs).unwrap();
            thread::sleep(Duration::from_millis(delay));
            RawNetworkMessage::new(magic, NetworkMessage::Headers(vec![reply]))
                .consensus_encode(&mut theirs)
                .unwrap();
        }
    });

    let mut hashes = vec![genesis];
    let limit = Some(Duration::from_millis(100));
    let result = sync_headers(&mut ours, magic, &mut hashes, limit, |_, _| {});
    assert!(
        matches!(result, Err(HeaderSyncError::TooSlow)),
        "{result:?}"
    );
    assert_eq!(hashes, [genesis, first.block_hash(), second.block_hash()]);
    peer.join().unwrap();
}

#[test]
fn a_chain_that_leaves_ours_is_a_fork() {
    let (mut ours, mut theirs) = UnixStream::pair().unwrap();
    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).block_hash();
    let first = header(genesis, 100);
    let ours_second = header(first.block_hash(), 101);
    let theirs_second = header(first.block_hash(), 102);
    let theirs_third = header(theirs_second.block_hash(), 103);

    let peer = thread::spawn(move || {
        let message = RawNetworkMessage::consensus_decode(&mut theirs).unwrap();
        let NetworkMessage::GetHeaders(request) = message.payload() else {
            panic!("expected getheaders");
        };
        assert_eq!(
            request.locator_hashes,
            [ours_second.block_hash(), first.block_hash(), genesis]
        );
        let reply = vec![theirs_second, theirs_third];
        RawNetworkMessage::new(magic, NetworkMessage::Headers(reply))
            .consensus_encode(&mut theirs)
            .unwrap();
    });

    let mut hashes = vec![genesis, first.block_hash(), ours_second.block_hash()];
    let before = hashes.clone();
    let result = sync_headers(&mut ours, magic, &mut hashes, None, |_, _| {});
    peer.join().unwrap();

    let Err(HeaderSyncError::Fork { at, headers }) = result else {
        panic!("expected a fork, got {result:?}");
    };
    assert_eq!((at, headers), (1, vec![theirs_second, theirs_third]));
    assert_eq!(hashes, before);
}

#[test]
#[ignore = "needs the regtest fixture peer on 127.0.0.1:18444"]
fn sync_headers_matches_the_node_on_regtest() {
    // Run with: cargo test -p ingest --test header_sync -- --ignored
    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).block_hash();

    let (mut stream, version) =
        ingest::handshake::connect("127.0.0.1:18444".parse().unwrap(), magic).unwrap();

    let mut hashes = vec![genesis];
    sync_headers(&mut stream, magic, &mut hashes, None, |_, _| {}).unwrap();

    // The peer reported its own best height during the handshake; if we
    // synced everything, we should land on exactly that height.
    assert_eq!(
        hashes.len(),
        usize::try_from(version.start_height).unwrap() + 1
    );
}
