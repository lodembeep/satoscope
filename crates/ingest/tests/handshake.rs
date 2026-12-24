use std::net::SocketAddr;
use std::os::unix::net::UnixStream;
use std::thread;

use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::p2p::Magic;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use ingest::handshake::{HandshakeError, handshake};

fn fake_addr() -> SocketAddr {
    "127.0.0.1:1".parse().unwrap()
}

/// Plays the peer side of a handshake over `stream`: reads a `version`,
/// replies with `version` then `verack`, and expects a `verack` back.
fn play_good_peer(mut stream: UnixStream, magic: Magic) {
    let message = RawNetworkMessage::consensus_decode(&mut stream).unwrap();
    let NetworkMessage::Version(theirs) = message.payload() else {
        panic!("not a version message: {message:?}");
    };
    // The number is the program's, from the one place it is written.
    let name = format!("/satoscope:{}/", ingest::version::NUMBER);
    assert_eq!(theirs.user_agent, name);

    let our_version = bitcoin::p2p::message_network::VersionMessage::new(
        bitcoin::p2p::ServiceFlags::NONE,
        0,
        bitcoin::p2p::address::Address::new(&fake_addr(), bitcoin::p2p::ServiceFlags::NONE),
        bitcoin::p2p::address::Address::new(&fake_addr(), bitcoin::p2p::ServiceFlags::NONE),
        0,
        "test-peer".to_string(),
        0,
    );

    RawNetworkMessage::new(magic, NetworkMessage::Version(our_version))
        .consensus_encode(&mut stream)
        .unwrap();

    let verack = RawNetworkMessage::consensus_decode(&mut stream).unwrap();
    assert!(matches!(verack.payload(), NetworkMessage::Verack));

    RawNetworkMessage::new(magic, NetworkMessage::Verack)
        .consensus_encode(&mut stream)
        .unwrap();
}

#[test]
fn handshake_succeeds_against_a_well_behaved_peer() {
    let (mut ours, theirs) = UnixStream::pair().unwrap();
    let magic = Magic::REGTEST;

    let peer = thread::spawn(move || play_good_peer(theirs, magic));

    let version = handshake(&mut ours, magic, fake_addr(), fake_addr()).unwrap();
    assert_eq!(version.user_agent, "test-peer");

    peer.join().unwrap();
}

#[test]
fn wrong_magic_is_a_typed_error() {
    let (mut ours, mut theirs) = UnixStream::pair().unwrap();

    let peer = thread::spawn(move || {
        // Drain our version message, then reply on the wrong network.
        RawNetworkMessage::consensus_decode(&mut theirs).unwrap();

        let their_version = bitcoin::p2p::message_network::VersionMessage::new(
            bitcoin::p2p::ServiceFlags::NONE,
            0,
            bitcoin::p2p::address::Address::new(&fake_addr(), bitcoin::p2p::ServiceFlags::NONE),
            bitcoin::p2p::address::Address::new(&fake_addr(), bitcoin::p2p::ServiceFlags::NONE),
            0,
            "wrong-network".to_string(),
            0,
        );

        RawNetworkMessage::new(Magic::SIGNET, NetworkMessage::Version(their_version))
            .consensus_encode(&mut theirs)
            .unwrap();
    });

    let error = handshake(&mut ours, Magic::REGTEST, fake_addr(), fake_addr()).unwrap_err();
    assert!(matches!(
        error,
        HandshakeError::WrongMagic {
            expected: Magic::REGTEST,
            actual: Magic::SIGNET,
        }
    ));

    peer.join().unwrap();
}

#[test]
#[ignore = "needs the regtest fixture peer on 127.0.0.1:18444"]
fn handshake_succeeds_against_regtest() {
    // A smoke test you run by hand once `docker compose up -d bitcoind` is
    // live: `cargo test -p ingest --test handshake -- --ignored`.
    ingest::handshake::connect("127.0.0.1:18444".parse().unwrap(), Magic::REGTEST).unwrap();
}
