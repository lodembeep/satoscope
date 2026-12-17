//! Transaction hash lookup key and value definitions.

use crate::error::CodecError;
use crate::primitives::{Height, TxIndex};
use crate::traits::{Decode, Encode};

/// Identifies a transaction by its transaction ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxidKey {
    /// Raw 32-byte transaction ID.
    pub txid: [u8; 32],
}

/// Stores the location of a transaction within a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxidValue {
    /// Height of the containing block.
    pub height: Height,

    /// Transaction position within the block.
    pub tx_index: TxIndex,
}

impl Encode for TxidKey {
    type Bytes = [u8; 32];

    fn encode(&self) -> Self::Bytes {
        self.txid
    }
}

impl Decode for TxidKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let txid = bytes.try_into().map_err(|_| CodecError::InvalidLength {
            expected: 32,
            actual: bytes.len(),
        })?;

        Ok(Self { txid })
    }
}

impl Encode for TxidValue {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 8];

        bytes[..4].copy_from_slice(&self.height.encode());
        bytes[4..8].copy_from_slice(&self.tx_index.encode());

        bytes
    }
}

impl Decode for TxidValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 8 {
            return Err(CodecError::InvalidLength {
                expected: 8,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            height: Height::decode(&bytes[..4])?,
            tx_index: TxIndex::decode(&bytes[4..8])?,
        })
    }
}
