//! The coins a transaction spends, each with where it was made.
//!
//! One row per transaction, keyed like its `links` row, with one entry for
//! each coin it spends, in `vin` order. A coinbase spends none. So walking
//! back from a transaction goes to the transactions that made its coins.

use crate::error::CodecError;
use crate::primitives::AddrId;
use crate::records::links::LinksKey;
use crate::records::utxo::UtxoValue;
use crate::traits::{Decode, Encode};

/// Bytes of one entry.
const SOURCE_SIZE: usize = 20;

/// A coin a transaction spends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source {
    /// The transaction that made the coin.
    pub made: LinksKey,

    /// The coin's address.
    pub addr_id: AddrId,

    /// The coin's value, in satoshis.
    pub amount: u64,
}

impl From<UtxoValue> for Source {
    fn from(coin: UtxoValue) -> Self {
        Self {
            made: coin.made,
            addr_id: coin.addr_id,
            amount: coin.amount,
        }
    }
}

/// The row of a transaction: its entries, one after the other.
#[must_use]
pub fn encode_row(sources: &[Source]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(sources.len() * SOURCE_SIZE);
    for source in sources {
        bytes.extend_from_slice(&source.made.encode());
        bytes.extend_from_slice(&source.addr_id.encode());
        bytes.extend_from_slice(&source.amount.to_be_bytes());
    }

    bytes
}

/// Reads a row back.
///
/// # Errors
///
/// Returns [`CodecError::InvalidLength`] if it does not hold whole entries.
pub fn decode_row(bytes: &[u8]) -> Result<Vec<Source>, CodecError> {
    let (entries, rest) = bytes.as_chunks::<SOURCE_SIZE>();
    if !rest.is_empty() {
        return Err(CodecError::InvalidLength {
            expected: bytes.len() - rest.len(),
            actual: bytes.len(),
        });
    }

    entries
        .iter()
        .map(|entry| {
            let mut amount = [0; 8];
            amount.copy_from_slice(&entry[12..]);

            Ok(Source {
                made: LinksKey::decode(&entry[..8])?,
                addr_id: AddrId::decode(&entry[8..12])?,
                amount: u64::from_be_bytes(amount),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives::{Height, TxIndex};

    #[test]
    fn round_trip() {
        let source = |n: u32| Source {
            made: LinksKey {
                height: Height(n),
                tx_index: TxIndex(n + 1),
            },
            addr_id: AddrId(n + 2),
            amount: u64::from(n) + 3,
        };
        let sources = vec![source(1), source(7)];

        let bytes = encode_row(&sources);
        assert_eq!(bytes.len(), 40);
        assert_eq!(decode_row(&bytes), Ok(sources));
        assert_eq!(decode_row(&[]), Ok(Vec::new()));
        assert!(decode_row(&bytes[1..]).is_err());
    }
}
