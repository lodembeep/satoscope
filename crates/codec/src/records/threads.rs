//! Thread database key definition.
//!
//! One row per address per transaction it appears in, on either side. The
//! value is empty.

use crate::error::CodecError;
use crate::primitives::{AddrId, Height, TxIndex};
use crate::traits::{Decode, Encode};

/// Places an address in a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ThreadsKey {
    /// Internal address identifier.
    pub addr_id: AddrId,

    /// Height of the block containing the transaction.
    pub height: Height,

    /// Transaction position within that block.
    pub tx_index: TxIndex,
}

impl Encode for ThreadsKey {
    type Bytes = [u8; 12];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 12];

        bytes[..4].copy_from_slice(&self.addr_id.encode());
        bytes[4..8].copy_from_slice(&self.height.encode());
        bytes[8..].copy_from_slice(&self.tx_index.encode());

        bytes
    }
}

impl Decode for ThreadsKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 12 {
            return Err(CodecError::InvalidLength {
                expected: 12,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            addr_id: AddrId::decode(&bytes[..4])?,
            height: Height::decode(&bytes[4..8])?,
            tx_index: TxIndex::decode(&bytes[8..])?,
        })
    }
}
