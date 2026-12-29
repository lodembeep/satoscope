//! Where a coin was spent.
//!
//! The key is the coin as the index knows it: its address, the transaction
//! that made it and its output position there. The value is the
//! transaction that spent it, a [`LinksKey`]. A coin with no row is not
//! spent. So walking forward from a transaction goes to the transactions
//! that spent its coins.

use crate::error::CodecError;
use crate::primitives::AddrId;
use crate::records::links::LinksKey;
use crate::traits::{Decode, Encode};

/// A coin that was spent. The keys of the coins one transaction made for
/// one address follow each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SpendsKey {
    /// The coin's address.
    pub addr_id: AddrId,

    /// The transaction that made the coin.
    pub made: LinksKey,

    /// The coin's output position in that transaction.
    pub vout: u32,
}

impl Encode for SpendsKey {
    type Bytes = [u8; 16];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 16];

        bytes[..4].copy_from_slice(&self.addr_id.encode());
        bytes[4..12].copy_from_slice(&self.made.encode());
        bytes[12..].copy_from_slice(&self.vout.to_be_bytes());

        bytes
    }
}

impl Decode for SpendsKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 16 {
            return Err(CodecError::InvalidLength {
                expected: 16,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            addr_id: AddrId::decode(&bytes[..4])?,
            made: LinksKey::decode(&bytes[4..12])?,
            vout: u32::from_be_bytes(bytes[12..].try_into().expect("4 bytes")),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives::{Height, TxIndex};

    #[test]
    fn keys_sort_as_their_bytes_do() {
        let key = |addr_id, height, tx_index, vout| SpendsKey {
            addr_id: AddrId(addr_id),
            made: LinksKey {
                height: Height(height),
                tx_index: TxIndex(tx_index),
            },
            vout,
        };
        let keys = [
            key(1, 2, 3, 4),
            key(1, 2, 3, 256),
            key(1, 2, 4, 0),
            key(1, 300, 0, 0),
            key(2, 0, 0, 0),
        ];

        assert!(keys.is_sorted());
        assert!(keys.is_sorted_by_key(Encode::encode));
        for key in keys {
            assert_eq!(SpendsKey::decode(&key.encode()), Ok(key));
        }
    }
}
