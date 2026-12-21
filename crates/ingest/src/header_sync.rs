//! `getheaders` sync of the block hashes up to the peer's tip.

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

    /// A message could not be decoded.
    #[error("could not decode message: {0}")]
    Decode(#[from] encode::Error),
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

/// Fetches the hash of every block after `genesis` from `stream`, until the
/// peer reports no more.
///
/// Returns the hashes in chain order, `genesis` included, so a hash's
/// position is its height.
///
/// # Errors
///
/// Returns [`HeaderSyncError`] if the stream fails or a message cannot be
/// decoded.
pub fn sync_headers<S: io::Read + io::Write>(
    stream: &mut S,
    magic: Magic,
    genesis: BlockHash,
) -> Result<Vec<BlockHash>, HeaderSyncError> {
    let mut hashes = vec![genesis];
    let mut tip = genesis;

    loop {
        let request = GetHeadersMessage::new(vec![tip], BlockHash::all_zeros());
        send(stream, magic, NetworkMessage::GetHeaders(request))?;

        let headers = recv_headers(stream)?;

        let Some(last) = headers.last() else {
            return Ok(hashes);
        };

        tip = last.block_hash();
        hashes.extend(headers.iter().map(Header::block_hash));
    }
}
