//! P2P impl of [`BlockSource`]: pipelined `getdata` block fetch.

use std::collections::VecDeque;

use bitcoin::consensus::encode::{self, CheckedData};
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::hashes::{Hash, sha256d};
use bitcoin::io;
use bitcoin::p2p::Magic;
use bitcoin::p2p::message::{CommandString, NetworkMessage, RawNetworkMessage};
use bitcoin::p2p::message_blockdata::Inventory;
use bitcoin::{Block, BlockHash};

use crate::block_source::BlockSource;

/// Error produced while fetching blocks over P2P.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// Reading or writing the stream failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// A message could not be read or decoded.
    #[error("{}", describe(.0))]
    Decode(#[from] encode::Error),

    /// The caller has no room for the block the peer is about to send.
    #[error("no room for the next block")]
    NoRoom,

    /// No peer delivers blocks, or the download was stopped.
    #[error("no peer delivers blocks")]
    NoPeer,

    /// The peer sent a block we did not request, out of the order we
    /// requested it in.
    #[error("unexpected block: expected {expected}, got {actual}")]
    UnexpectedBlock {
        /// Hash we expected next, by request order.
        expected: BlockHash,
        /// Hash the peer actually sent.
        actual: BlockHash,
    },
}

/// Pipelined [`BlockSource`] that fetches a fixed list of blocks, by hash,
/// from an already-handshaken P2P stream.
///
/// Up to `window` `getdata` requests are kept in flight at once: as each
/// block arrives, another request is sent to keep the window full,
/// instead of waiting for a reply before asking for the next block.
pub struct P2pBlockSource<'s, S> {
    stream: &'s mut S,
    magic: Magic,
    pending: VecDeque<BlockHash>,
    in_flight: VecDeque<BlockHash>,
    window: usize,
}

impl<'s, S: io::Read + io::Write> P2pBlockSource<'s, S> {
    /// Creates a source that will fetch `hashes`, in order, over `stream`,
    /// keeping up to `window` requests in flight at once.
    pub fn new(
        stream: &'s mut S,
        magic: Magic,
        hashes: impl IntoIterator<Item = BlockHash>,
        window: usize,
    ) -> Self {
        Self {
            stream,
            magic,
            pending: hashes.into_iter().collect(),
            in_flight: VecDeque::new(),
            window: window.max(1),
        }
    }

    fn fill_window(&mut self) -> Result<(), FetchError> {
        let mut batch = Vec::new();

        while self.in_flight.len() < self.window {
            let Some(hash) = self.pending.pop_front() else {
                break;
            };

            batch.push(Inventory::WitnessBlock(hash));
            self.in_flight.push_back(hash);
        }

        if !batch.is_empty() {
            RawNetworkMessage::new(self.magic, NetworkMessage::GetData(batch))
                .consensus_encode(self.stream)?;
        }

        Ok(())
    }

    /// [`BlockSource::next_block`], which asks `room` before it takes in a
    /// block, with the block's size in bytes. On `false` it reads no more
    /// and returns [`FetchError::NoRoom`]: the stream is then in the middle
    /// of a message and of no further use.
    ///
    /// # Errors
    ///
    /// As [`BlockSource::next_block`], and [`FetchError::NoRoom`].
    pub fn next_block_within(
        &mut self,
        room: impl FnOnce(usize) -> bool,
    ) -> Result<Option<Block>, FetchError> {
        self.fill_window()?;

        let Some(expected) = self.in_flight.pop_front() else {
            return Ok(None);
        };

        let block = recv_block(self.stream, self.magic, room)?;

        if block.block_hash() != expected {
            return Err(FetchError::UnexpectedBlock {
                expected,
                actual: block.block_hash(),
            });
        }

        self.fill_window()?;

        Ok(Some(block))
    }
}

/// Says what went wrong while reading a message. A failed read only says
/// "IO error" by itself.
pub(crate) fn describe(error: &encode::Error) -> String {
    let encode::Error::Io(io) = error else {
        return format!("could not decode message: {error}");
    };
    match io.kind() {
        io::ErrorKind::UnexpectedEof => "the peer closed the connection".to_string(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            "the peer stopped sending".to_string()
        }
        kind => format!("reading from the peer failed: {kind:?}"),
    }
}

/// Reads messages until a `block` one arrives, answering `ping` and
/// skipping everything else by its raw header and payload bytes.
///
/// Real peers send other unsolicited messages (`ping`, `inv`, ...)
/// interleaved with the blocks we asked for, and this version of
/// rust-bitcoin does not always decode every message type cleanly. Since
/// we only care about `block` here, anything else is skipped unparsed.
/// A `ping` gets its `pong`, since a peer drops a connection that leaves
/// pings unanswered for 20 minutes. `room` is asked once the size of the
/// block is known, before any of it is taken in.
fn recv_block<S: io::Read + io::Write>(
    stream: &mut S,
    magic: Magic,
    room: impl FnOnce(usize) -> bool,
) -> Result<Block, FetchError> {
    loop {
        let _magic = Magic::consensus_decode(stream)?;
        let command = CommandString::consensus_decode(stream)?;

        if command.as_ref() == "block" {
            let length = u32::consensus_decode(stream)? as usize;
            let checksum = <[u8; 4]>::consensus_decode(stream)?;
            if length > encode::MAX_VEC_SIZE {
                return Err(encode::Error::OversizedVectorAllocation {
                    requested: length,
                    max: encode::MAX_VEC_SIZE,
                }
                .into());
            }
            if !room(length) {
                return Err(FetchError::NoRoom);
            }
            let mut payload = vec![0; length];
            stream.read_exact(&mut payload)?;
            let hash = sha256d::Hash::hash(&payload).to_byte_array();
            let actual = [hash[0], hash[1], hash[2], hash[3]];
            if actual != checksum {
                return Err(encode::Error::InvalidChecksum {
                    expected: checksum,
                    actual,
                }
                .into());
            }
            return Ok(Block::consensus_decode(&mut payload.as_slice())?);
        }

        let payload = CheckedData::consensus_decode(stream)?.into_data();
        if command.as_ref() == "ping" {
            let nonce = u64::consensus_decode(&mut payload.as_slice())?;
            RawNetworkMessage::new(magic, NetworkMessage::Pong(nonce)).consensus_encode(stream)?;
        }
    }
}

impl<S: io::Read + io::Write> BlockSource for P2pBlockSource<'_, S> {
    type Error = FetchError;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        self.next_block_within(|_| true)
    }
}
