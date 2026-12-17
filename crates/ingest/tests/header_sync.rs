use std::os::unix::net::UnixStream;
use std::thread;

use bitcoin::block::{Header, Version};
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::hashes::Hash;
use bitcoin::p2p::Magic;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::pow::CompactTarget;
use bitcoin::{BlockHash, TxMerkleNode};
use codec::primitives::Height;
use codec::records::blocks::BlockKey;
use index::blocks::BlocksDb;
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

/// Plays a peer that serves three headers past genesis, then reports no
/// more on the next `getheaders`.
fn play_peer(mut stream: UnixStream, magic: Magic, genesis_hash: BlockHash) {
    let drain_getheaders = |stream: &mut UnixStream| {
        let message = RawNetworkMessage::consensus_decode(stream).unwrap();
        assert!(matches!(message.payload(), NetworkMessage::GetHeaders(_)));
    };

    drain_getheaders(&mut stream);

    let mut prev = genesis_hash;
    let mut headers = Vec::new();
    for time in [100, 101, 102] {
        let header = header(prev, time);
        prev = header.block_hash();
        headers.push(header);
    }

    RawNetworkMessage::new(magic, NetworkMessage::Headers(headers))
        .consensus_encode(&mut stream)
        .unwrap();

    drain_getheaders(&mut stream);

    RawNetworkMessage::new(magic, NetworkMessage::Headers(Vec::new()))
        .consensus_encode(&mut stream)
        .unwrap();
}

#[test]
fn sync_headers_writes_the_whole_chain_to_blocks_db() {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest);
    let genesis_hash = genesis.block_hash();

    let peer = thread::spawn(move || play_peer(theirs, magic, genesis_hash));

    let dir = tempfile::tempdir().unwrap();
    let env = index::open_env(dir.path()).unwrap();
    let blocks = BlocksDb::open(&env).unwrap();

    let height = sync_headers(&mut ours, magic, &genesis, &blocks, &env).unwrap();
    assert_eq!(height, 3);

    peer.join().unwrap();

    let rtxn = env.read_txn().unwrap();

    for h in 0..=height {
        let key = BlockKey { height: Height(h) };
        let value = blocks.get(&rtxn, &key).unwrap();
        assert!(value.is_some(), "missing height {h}");
    }

    assert!(
        blocks
            .get(
                &rtxn,
                &BlockKey {
                    height: Height(height + 1)
                }
            )
            .unwrap()
            .is_none()
    );
}

#[test]
#[ignore = "needs a live regtest node on 127.0.0.1:18444"]
fn sync_headers_matches_the_node_on_regtest() {
    // Run with: cargo test -p ingest --test header_sync -- --ignored
    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest);

    let (mut stream, version) =
        ingest::handshake::connect("127.0.0.1:18444".parse().unwrap(), magic).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let env = index::open_env(dir.path()).unwrap();
    let blocks = BlocksDb::open(&env).unwrap();

    let height = sync_headers(&mut stream, magic, &genesis, &blocks, &env).unwrap();

    // The peer reported its own best height during the handshake; if we
    // synced everything, we should land on exactly that height.
    assert_eq!(i32::try_from(height).unwrap(), version.start_height);

    let rtxn = env.read_txn().unwrap();

    let genesis_entry = blocks
        .get(&rtxn, &BlockKey { height: Height(0) })
        .unwrap()
        .expect("missing genesis");
    assert_eq!(genesis_entry.hash, genesis.block_hash().to_byte_array());

    for h in 0..=height {
        assert!(
            blocks
                .get(&rtxn, &BlockKey { height: Height(h) })
                .unwrap()
                .is_some(),
            "missing height {h}"
        );
    }
}
