//! `version` / `verack` handshake with a Bitcoin P2P peer.

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bitcoin::consensus::encode;
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::io;
use bitcoin::p2p::address::Address;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::p2p::message_network::VersionMessage;
use bitcoin::p2p::{Magic, ServiceFlags};

/// What peers are told this program is, in the form of BIP 14.
const USER_AGENT: &str = concat!("/satoscope:", env!("CARGO_PKG_VERSION"), "/");
const START_HEIGHT: i32 = 0;

/// A peer stays silent when asked for a block it does not have, so reads
/// must not wait forever.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Many public peers are unreachable, and the system would wait minutes.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Error produced while performing the version/verack handshake.
#[derive(Debug, thiserror::Error)]
pub enum HandshakeError {
    /// Reading or writing the stream failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// A message could not be decoded.
    #[error("could not decode message: {0}")]
    Decode(#[from] encode::Error),

    /// The peer's magic bytes do not match ours.
    #[error("unexpected magic: expected {expected:?}, got {actual:?}")]
    WrongMagic {
        /// Magic we expect, for our network.
        expected: Magic,
        /// Magic the peer actually sent.
        actual: Magic,
    },

    /// The peer sent something other than the message expected at this
    /// point in the handshake.
    #[error("unexpected message: expected {expected}, got {actual}")]
    UnexpectedMessage {
        /// Command expected ("version" or "verack").
        expected: &'static str,
        /// Command the peer actually sent.
        actual: &'static str,
    },
}

fn send<W: io::Write>(
    writer: &mut W,
    magic: Magic,
    payload: NetworkMessage,
) -> Result<(), HandshakeError> {
    RawNetworkMessage::new(magic, payload).consensus_encode(writer)?;
    Ok(())
}

fn recv<R: io::Read>(reader: &mut R, magic: Magic) -> Result<NetworkMessage, HandshakeError> {
    let message = RawNetworkMessage::consensus_decode(reader)?;

    if *message.magic() != magic {
        return Err(HandshakeError::WrongMagic {
            expected: magic,
            actual: *message.magic(),
        });
    }

    Ok(message.into_payload())
}

/// Performs a version/verack handshake over `stream`, acting as the side
/// that connected to `peer_addr` from `local_addr`.
///
/// Returns the peer's `version` message on success.
///
/// # Errors
///
/// Returns [`HandshakeError`] if the stream fails, a message cannot be
/// decoded, the peer's magic does not match `magic`, or the peer sends
/// anything other than `version` then `verack`.
pub fn handshake<S: io::Read + io::Write>(
    stream: &mut S,
    magic: Magic,
    peer_addr: SocketAddr,
    local_addr: SocketAddr,
) -> Result<VersionMessage, HandshakeError> {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs().cast_signed());

    let our_version = VersionMessage::new(
        ServiceFlags::NONE,
        timestamp,
        Address::new(&peer_addr, ServiceFlags::NONE),
        Address::new(&local_addr, ServiceFlags::NONE),
        0,
        USER_AGENT.to_string(),
        START_HEIGHT,
    );

    send(stream, magic, NetworkMessage::Version(our_version))?;

    let peer_version = match recv(stream, magic)? {
        NetworkMessage::Version(version) => version,
        other => {
            return Err(HandshakeError::UnexpectedMessage {
                expected: "version",
                actual: other.cmd(),
            });
        }
    };

    send(stream, magic, NetworkMessage::Verack)?;

    match recv(stream, magic)? {
        NetworkMessage::Verack => {}
        other => {
            return Err(HandshakeError::UnexpectedMessage {
                expected: "verack",
                actual: other.cmd(),
            });
        }
    }

    Ok(peer_version)
}

/// Connects to `addr` over TCP and performs the handshake.
///
/// Reading from the returned stream fails after 30 seconds of silence.
///
/// # Errors
///
/// Returns [`HandshakeError`] if the connection or handshake fails.
pub fn connect(
    addr: SocketAddr,
    magic: Magic,
) -> Result<(TcpStream, VersionMessage), HandshakeError> {
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).map_err(io::Error::from)?;
    stream
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(io::Error::from)?;
    // Requests are small, and must not wait for more data to send.
    stream.set_nodelay(true).map_err(io::Error::from)?;
    let local_addr = stream.local_addr().map_err(io::Error::from)?;

    let version = handshake(&mut stream, magic, addr, local_addr)?;

    Ok((stream, version))
}
