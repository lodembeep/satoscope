//! Transaction database key and value definitions.

use crate::error::CodecError;
use crate::primitives::{Height, TxIndex};
use crate::traits::{Decode, Encode};

/// Identifies a transaction by its transaction ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxKey {
    /// Raw 32-byte transaction ID.
    pub txid: [u8; 32],
}

/// Stores the location of a transaction within a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxValue {
    /// Height of the containing block.
    pub height: Height,

    /// Transaction position within the block.
    pub tx_index: TxIndex,
}

impl Encode for TxKey {
    fn encode(&self) -> Vec<u8> {
        self.txid.to_vec()
    }
}

impl Decode for TxKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let txid = bytes.try_into().map_err(|_| {
            CodecError::InvalidLength {
                expected: 32,
                actual: bytes.len(),
            }
        })?;

        Ok(Self { txid })
    }
}

impl Encode for TxValue {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8);

        bytes.extend_from_slice(&self.height.encode());
        bytes.extend_from_slice(&self.tx_index.encode());

        bytes
    }
}

impl Decode for TxValue {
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