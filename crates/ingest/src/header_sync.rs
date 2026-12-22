//! `getheaders` sync of the block hashes up to the peer's tip.

use std::time::{Duration, Instant};

use bitcoin::BlockHash;
use bitcoin::block::Header;
use bitcoin::consensus::encode::{self, CheckedData, VarInt};
use bitcoin::consensus::{Decodable, Encodable};
use bitcoin::hashes::Hash;
use bitcoin::io;
use bitcoin::p2p::Magic;
use bitcoin::p2p::message::{CommandString, NetworkMessage, RawNetworkMessage};
use bitcoin::p2p::message_blockdata::GetHeadersMessage;

/// Error produced while syncing headers.
#[derive(Debug, thiserror::Error)]
pub enum HeaderSyncError {
    /// Reading or writing the stream failed.
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    /// A message could not be read or decoded.
    #[error("{}", crate::fetch::describe(.0))]
    Decode(#[from] encode::Error),

    /// The peer's headers do not continue the chain from `after`. The peer
    /// does not have that block in its chain, or it sent bad headers.
    #[error("the peer's chain does not continue from block {after}")]
    NotOnChain {
        /// The block they should continue from.
        after: BlockHash,
    },

    /// The peer's chain leaves ours after the block at `at` in the hashes
    /// given, which it has too. A reorg, if its chain has more work.
    #[error("the peer's chain leaves ours after block {at}")]
    Fork {
        /// Position of the last block both chains have.
        at: usize,
        /// The peer's first headers after it, linked to each other.
        headers: Vec<Header>,
    },

    /// A reply took longer than the limit.
    #[error("the peer is too slow")]
    TooSlow,
}

impl HeaderSyncError {
    /// Whether a read timed out.
    fn is_timeout(&self) -> bool {
        let (Self::Io(io) | Self::Decode(encode::Error::Io(io))) = self else {
            return false;
        };
        matches!(
            io.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    }
}

fn send<W: io::Write>(
    writer: &mut W,
    magic: Magic,
    payload: NetworkMessage,
) -> Result<(), HeaderSyncError> {
    RawNetworkMessage::new(magic, payload).consensus_encode(writer)?;
    Ok(())
}

/// Reads messages until a `headers` one arrives, decoding it by hand.
///
/// Real peers send other unsolicited messages right after the handshake
/// (`sendheaders`, `sendcmpct`, `ping`, ...) that this version of
/// rust-bitcoin does not always decode cleanly. Since we only care about
/// `headers` here, every other message is skipped by its raw header and
/// payload bytes, never fully decoded.
fn recv_headers<R: io::Read>(reader: &mut R) -> Result<Vec<Header>, HeaderSyncError> {
    loop {
        let _magic = Magic::consensus_decode(reader)?;
        let command = CommandString::consensus_decode(reader)?;
        let payload = CheckedData::consensus_decode(reader)?.into_data();

        if command.as_ref() != "headers" {
            continue;
        }

        let mut payload = payload.as_slice();
        let count = VarInt::consensus_decode(&mut payload)?.0;

        let mut headers = Vec::with_capacity(usize::try_from(count).unwrap_or(0));

        for _ in 0..count {
            headers.push(Header::consensus_decode(&mut payload)?);

            // Each header is followed by a transaction count that is
            // always 0 in a `headers` message.
            let tx_count = u8::consensus_decode(&mut payload)?;
            if tx_count != 0 {
                return Err(HeaderSyncError::Decode(encode::Error::ParseFailed(
                    "headers message should not contain transactions",
                )));
            }
        }

        return Ok(headers);
    }
}

/// Block locator for `hashes`, like Bitcoin Core's: the last 10 hashes one
/// by one, then further and further back, then the first one.
///
/// A peer answers `getheaders` from the newest of them on its own chain, so
/// after a reorg its reply starts right after the fork.
fn locator(hashes: &[BlockHash]) -> Vec<BlockHash> {
    let mut locator = Vec::new();
    let mut index = hashes.len() - 1;
    let mut step = 1;

    loop {
        locator.push(hashes[index]);
        if index == 0 {
            return locator;
        }
        index = index.saturating_sub(step);
        if locator.len() > 10 {
            step *= 2;
        }
    }
}

/// Appends the hash of every block after the last one of `hashes`, fetched
/// from `stream`, until the peer reports no more.
///
/// `hashes` must not be empty, and stays in chain order. If it starts with
/// the genesis block, a hash's position is its height. Hashes are added after
/// each reply, so they are kept when a later one fails.
///
/// If the peer's chain leaves `hashes` before their end, the sync stops with
/// [`HeaderSyncError::Fork`] and `hashes` is left as it was.
///
/// With a `reply_limit`, a reply that takes longer makes the sync fail with
/// [`HeaderSyncError::TooSlow`], after its hashes are added. A read timeout
/// on the stream counts as such a reply too.
///
/// `on_reply` gets each reply's headers, once their hashes are added, and the
/// number of hashes known so far.
///
/// # Errors
///
/// Returns [`HeaderSyncError`] if the stream fails, a message cannot be
/// decoded, the peer's chain leaves `hashes` or shares none of them, or the
/// peer is too slow.
///
/// # Panics
///
/// Panics if `hashes` is empty.
pub fn sync_headers<S: io::Read + io::Write>(
    stream: &mut S,
    magic: Magic,
    hashes: &mut Vec<BlockHash>,
    reply_limit: Option<Duration>,
    mut on_reply: impl FnMut(&[Header], usize),
) -> Result<(), HeaderSyncError> {
    let mut tip = *hashes.last().expect("hashes start with a known block");

    loop {
        let request = GetHeadersMessage::new(locator(hashes), BlockHash::all_zeros());
        send(stream, magic, NetworkMessage::GetHeaders(request))?;

        let start = Instant::now();
        let headers = match recv_headers(stream) {
            Err(error) if reply_limit.is_some() && error.is_timeout() => {
                return Err(HeaderSyncError::TooSlow);
            }
            result => result?,
        };

        if headers.is_empty() {
            return Ok(());
        }

        let first = headers[0].prev_blockhash;
        if headers
            .windows(2)
            .any(|pair| pair[1].prev_blockhash != pair[0].block_hash())
        {
            return Err(HeaderSyncError::NotOnChain { after: first });
        }

        if first != tip {
            return Err(match hashes.iter().rposition(|&hash| hash == first) {
                Some(at) => HeaderSyncError::Fork { at, headers },
                None => HeaderSyncError::NotOnChain { after: tip },
            });
        }

        hashes.extend(headers.iter().map(Header::block_hash));
        tip = *hashes.last().expect("not empty");
        on_reply(&headers, hashes.len());

        if reply_limit.is_some_and(|limit| start.elapsed() > limit) {
            return Err(HeaderSyncError::TooSlow);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locator_steps_back_further_and_further() {
        let hashes: Vec<BlockHash> = (0..100u8)
            .map(|n| BlockHash::from_byte_array([n; 32]))
            .collect();
        let heights: Vec<u8> = locator(&hashes)
            .iter()
            .map(|hash| hash.to_byte_array()[0])
            .collect();

        assert_eq!(
            heights,
            [
                99, 98, 97, 96, 95, 94, 93, 92, 91, 90, 89, 88, 86, 82, 74, 58, 26, 0
            ]
        );
        assert_eq!(locator(&hashes[..1]), [hashes[0]]);
    }
}
