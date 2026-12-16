//! Address output database key and value definitions.

use crate::error::CodecError;
use crate::primitives::{AddrId, Height, TxIndex};
use crate::traits::{Decode, Encode};

/// Identifies an output associated with an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddrOutKey {
    /// Internal address identifier.
    pub addr_id: AddrId,

    /// Height of the containing block.
    pub height: Height,

    /// Transaction position within the block.
    pub tx_index: TxIndex,

    /// Output position within the transaction.
    pub vout: u32,
}

/// Stores additional output metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddrOutValue {
    /// Whether the output belongs to a coinbase transaction.
    pub coinbase: bool,
}

impl Encode for AddrOutKey {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(20);

        bytes.extend_from_slice(&self.addr_id.encode());
        bytes.extend_from_slice(&self.height.encode());
        bytes.extend_from_slice(&self.tx_index.encode());
        bytes.extend_from_slice(&self.vout.to_be_bytes());

        bytes
    }
}

impl Decode for AddrOutKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 20 {
            return Err(CodecError::InvalidLength {
                expected: 20,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            addr_id: AddrId::decode(&bytes[0..8])?,
            height: Height::decode(&bytes[8..12])?,
            tx_index: TxIndex::decode(&bytes[12..16])?,
            vout: u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
        })
    }
}

impl Encode for AddrOutValue {
    fn encode(&self) -> Vec<u8> {
        vec![u8::from(self.coinbase)]
    }
}

impl Decode for AddrOutValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 1 {
            return Err(CodecError::InvalidLength {
                expected: 1,
                actual: bytes.len(),
            });
        }

        let coinbase = match bytes[0] {
            0 => false,
            1 => true,
            value => {
                return Err(CodecError::InvalidValue {
                    field: "coinbase",
                    value,
                });
            }
        };

        Ok(Self { coinbase })
    }
}
