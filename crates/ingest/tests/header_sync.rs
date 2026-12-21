use std::os::unix::net::UnixStream;
use std::thread;

use bitcoin::block::{Header, Version};
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::hashes::Hash;
use bitcoin::p2p::Magic;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::pow::CompactTarget;
use bitcoin::{BlockHash, TxMerkleNode};
use ingest::header_sync::sync_headers;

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
        assert_eq!(request.locator_hashes, [locator]);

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
    let hashes = sync_headers(&mut ours, magic, genesis, |count| progress.push(count)).unwrap();
    assert_eq!(progress.last(), Some(&hashes.len()));
    peer.join().unwrap();

    assert_eq!(hashes, expected);
}

#[test]
#[ignore = "needs the regtest fixture peer on 127.0.0.1:18444"]
fn sync_headers_matches_the_node_on_regtest() {
    // Run with: cargo test -p ingest --test header_sync -- --ignored
    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).block_hash();

    let (mut stream, version) =
        ingest::handshake::connect("127.0.0.1:18444".parse().unwrap(), magic).unwrap();

    let hashes = sync_headers(&mut stream, magic, genesis, |_| {}).unwrap();

    // The peer reported its own best height during the handshake; if we
    // synced everything, we should land on exactly that height.
    assert_eq!(
        hashes.len(),
        usize::try_from(version.start_height).unwrap() + 1
    );
}
