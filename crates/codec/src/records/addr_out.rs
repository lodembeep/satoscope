//! Address output database key and value definitions.

use crate::error::CodecError;
use crate::primitives::{AddrId, Height, TxIndex};
use crate::traits::{Decode, Encode};

const FLAG_COINBASE: u8 = 0b01;
const FLAG_SPENT: u8 = 0b10;

/// Identifies an output associated with an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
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

/// Locates the input that spent an output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpentAt {
    /// Height of the block containing the spending transaction.
    pub height: Height,

    /// Position of the spending transaction within its block.
    pub tx_index: TxIndex,

    /// Input position within the spending transaction.
    pub vin: u32,
}

/// Stores additional output metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddrOutValue {
    /// Whether the output belongs to a coinbase transaction.
    pub coinbase: bool,

    /// Where the output was spent, or `None` while it is unspent.
    pub spent_at: Option<SpentAt>,
}

impl Encode for AddrOutKey {
    type Bytes = [u8; 20];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 20];

        bytes[0..8].copy_from_slice(&self.addr_id.encode());
        bytes[8..12].copy_from_slice(&self.height.encode());
        bytes[12..16].copy_from_slice(&self.tx_index.encode());
        bytes[16..20].copy_from_slice(&self.vout.to_be_bytes());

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

impl Encode for SpentAt {
    type Bytes = [u8; 12];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 12];

        bytes[0..4].copy_from_slice(&self.height.encode());
        bytes[4..8].copy_from_slice(&self.tx_index.encode());
        bytes[8..12].copy_from_slice(&self.vin.to_be_bytes());

        bytes
    }
}

impl Decode for SpentAt {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 12 {
            return Err(CodecError::InvalidLength {
                expected: 12,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            height: Height::decode(&bytes[0..4])?,
            tx_index: TxIndex::decode(&bytes[4..8])?,
            vin: u32::from_be_bytes(bytes[8..12].try_into().unwrap()),
        })
    }
}

impl Encode for AddrOutValue {
    type Bytes = [u8; 13];

    fn encode(&self) -> Self::Bytes {
        let mut flags = 0;

        if self.coinbase {
            flags |= FLAG_COINBASE;
        }

        if self.spent_at.is_some() {
            flags |= FLAG_SPENT;
        }

        let mut bytes = [0; 13];

        bytes[0] = flags;

        // Unspent outputs are zero-padded so that marking one spent keeps the size.
        if let Some(spent_at) = self.spent_at {
            bytes[1..13].copy_from_slice(&spent_at.encode());
        }

        bytes
    }
}

impl Decode for AddrOutValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 13 {
            return Err(CodecError::InvalidLength {
                expected: 13,
                actual: bytes.len(),
            });
        }

        let flags = bytes[0];

        if flags & !(FLAG_COINBASE | FLAG_SPENT) != 0 {
            return Err(CodecError::InvalidValue {
                field: "flags",
                value: flags,
            });
        }

        let spent_at = if flags & FLAG_SPENT != 0 {
            Some(SpentAt::decode(&bytes[1..])?)
        } else if let Some(&value) = bytes[1..].iter().find(|&&byte| byte != 0) {
            return Err(CodecError::InvalidValue {
                field: "spent_at",
                value,
            });
        } else {
            None
        };

        Ok(Self {
            coinbase: flags & FLAG_COINBASE != 0,
            spent_at,
        })
    }
}
