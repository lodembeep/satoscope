//! P2P impl of [`BlockSource`]: pipelined `getdata` block fetch.

use std::collections::VecDeque;

use bitcoin::consensus::encode::{self, CheckedData};
use bitcoin::consensus::{Decodable, Encodable};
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

    /// A message could not be decoded.
    #[error("could not decode message: {0}")]
    Decode(#[from] encode::Error),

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
}

/// Reads messages until a `block` one arrives, skipping everything else
/// by its raw header and payload bytes.
///
/// Real peers send other unsolicited messages (`ping`, `inv`, ...)
/// interleaved with the blocks we asked for, and this version of
/// rust-bitcoin does not always decode every message type cleanly. Since
/// we only care about `block` here, anything else is skipped unparsed.
fn recv_block<R: io::Read>(reader: &mut R) -> Result<Block, FetchError> {
    loop {
        let _magic = Magic::consensus_decode(reader)?;
        let command = CommandString::consensus_decode(reader)?;
        let payload = CheckedData::consensus_decode(reader)?.into_data();

        if command.as_ref() != "block" {
            continue;
        }

        return Ok(Block::consensus_decode(&mut payload.as_slice())?);
    }
}

impl<S: io::Read + io::Write> BlockSource for P2pBlockSource<'_, S> {
    type Error = FetchError;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        self.fill_window()?;

        let Some(expected) = self.in_flight.pop_front() else {
            return Ok(None);
        };

        let block = recv_block(self.stream)?;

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
