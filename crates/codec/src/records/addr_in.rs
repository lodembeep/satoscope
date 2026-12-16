//! Address input database key and value definitions.

use crate::error::CodecError;
use crate::primitives::{AddrId, Height, TxIndex};
use crate::traits::{Decode, Encode};

/// Identifies an input associated with an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddrInKey {
    /// Internal address identifier of the spent output.
    pub addr_id: AddrId,

    /// Height of the containing block.
    pub height: Height,

    /// Transaction position within the block.
    pub tx_index: TxIndex,

    /// Input position within the transaction.
    pub vin: u32,
}

/// Identifies the previous output consumed by an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddrInValue {
    /// Transaction ID of the previous output.
    pub prev_txid: [u8; 32],

    /// Output position within the previous transaction.
    pub prev_vout: u32,
}

impl Encode for AddrInKey {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(20);

        bytes.extend_from_slice(&self.addr_id.encode());
        bytes.extend_from_slice(&self.height.encode());
        bytes.extend_from_slice(&self.tx_index.encode());
        bytes.extend_from_slice(&self.vin.to_be_bytes());

        bytes
    }
}

impl Decode for AddrInKey {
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
            vin: u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
        })
    }
}

impl Encode for AddrInValue {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(36);

        bytes.extend_from_slice(&self.prev_txid);
        bytes.extend_from_slice(&self.prev_vout.to_be_bytes());

        bytes
    }
}

impl Decode for AddrInValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 36 {
            return Err(CodecError::InvalidLength {
                expected: 36,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            prev_txid: bytes[0..32].try_into().unwrap(),
            prev_vout: u32::from_be_bytes(bytes[32..36].try_into().unwrap()),
        })
    }
}
