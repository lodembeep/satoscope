use std::os::unix::net::UnixStream;
use std::thread;

use bitcoin::block::{Header, Version};
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::hashes::Hash;
use bitcoin::p2p::Magic;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::p2p::message_blockdata::Inventory;
use bitcoin::pow::CompactTarget;
use bitcoin::{Block, BlockHash, TxMerkleNode};
use ingest::block_source::BlockSource;
use ingest::fetch::P2pBlockSource;

fn block(prev_blockhash: BlockHash, time: u32) -> Block {
    Block {
        header: Header {
            version: Version::ONE,
            prev_blockhash,
            merkle_root: TxMerkleNode::all_zeros(),
            time,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        },
        txdata: Vec::new(),
    }
}

/// Plays a peer that serves whatever blocks it is asked for over
/// `getdata`, in request order, with an unsolicited `ping` thrown in
/// before each block, which must get its `pong`. Stops once it has
/// served `total` blocks.
fn play_peer(mut stream: UnixStream, magic: Magic, blocks: &[Block]) {
    let mut served = 0;
    let mut pongs = Vec::new();

    while served < blocks.len() || pongs.len() < served {
        let message = RawNetworkMessage::consensus_decode(&mut stream).unwrap();
        let inventory = match message.payload() {
            NetworkMessage::GetData(inventory) => inventory,
            NetworkMessage::Pong(nonce) => {
                pongs.push(*nonce);
                continue;
            }
            _ => panic!("expected getdata or pong, got {}", message.cmd()),
        };

        for item in inventory {
            let Inventory::WitnessBlock(hash) = item else {
                panic!("expected a witness block request");
            };

            let block = blocks
                .iter()
                .find(|block| block.block_hash() == *hash)
                .expect("requested an unknown block");

            // Unsolicited chatter before the actual reply.
            RawNetworkMessage::new(magic, NetworkMessage::Ping(served as u64))
                .consensus_encode(&mut stream)
                .unwrap();

            RawNetworkMessage::new(magic, NetworkMessage::Block(block.clone()))
                .consensus_encode(&mut stream)
                .unwrap();

            served += 1;
        }
    }

    let expected: Vec<u64> = (0..served as u64).collect();
    assert_eq!(pongs, expected, "each ping gets its pong");
}

#[test]
fn fetch_pipelines_getdata_and_skips_other_messages() {
    let genesis_hash = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).block_hash();

    let mut prev = genesis_hash;
    let mut blocks = Vec::new();
    for time in [100, 101, 102, 103, 104] {
        let b = block(prev, time);
        prev = b.block_hash();
        blocks.push(b);
    }

    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let magic = Magic::REGTEST;

    let hashes: Vec<BlockHash> = blocks.iter().map(Block::block_hash).collect();

    let peer = thread::spawn({
        let blocks = blocks.clone();
        move || play_peer(theirs, magic, &blocks)
    });

    let mut source = P2pBlockSource::new(&mut ours, magic, hashes.clone(), 2);

    let mut fetched = Vec::new();
    while let Some(block) = source.next_block().unwrap() {
        fetched.push(block);
    }

    // Exhausted sources keep returning None rather than erroring.
    assert!(source.next_block().unwrap().is_none());

    // Closing makes the peer fail if a pong is missing, instead of waiting.
    drop(source);
    drop(ours);
    peer.join().unwrap();

    assert_eq!(fetched.len(), blocks.len());
    for (fetched, hash) in fetched.iter().zip(&hashes) {
        assert_eq!(fetched.block_hash(), *hash);
    }
}

#[test]
#[ignore = "needs the regtest fixture peer on 127.0.0.1:18444"]
fn fetch_fetches_the_whole_regtest_chain_with_throughput_logged() {
    // Run with: cargo test -p ingest --test fetch -- --ignored --nocapture
    use std::time::Instant;

    use ingest::header_sync::sync_headers;

    let magic = Magic::REGTEST;
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).block_hash();

    let (mut header_stream, _version) =
        ingest::handshake::connect("127.0.0.1:18444".parse().unwrap(), magic).unwrap();

    let mut hashes = vec![genesis];
    sync_headers(&mut header_stream, magic, &mut hashes, None, |_, _| {}).unwrap();
    drop(header_stream);

    let (mut fetch_stream, _version) =
        ingest::handshake::connect("127.0.0.1:18444".parse().unwrap(), magic).unwrap();

    let mut source = P2pBlockSource::new(&mut fetch_stream, magic, hashes.clone(), 16);

    let start = Instant::now();
    let mut fetched = 0usize;
    while let Some(block) = source.next_block().unwrap() {
        assert_eq!(block.block_hash(), hashes[fetched]);
        fetched += 1;
    }
    let elapsed = start.elapsed();

    assert_eq!(fetched, hashes.len());

    // Block counts never come close to f64's 52-bit mantissa limit.
    #[allow(clippy::cast_precision_loss)]
    let throughput = fetched as f64 / elapsed.as_secs_f64().max(f64::EPSILON);

    println!("fetched {fetched} blocks in {elapsed:.2?} ({throughput:.1} blocks/s)");
}
