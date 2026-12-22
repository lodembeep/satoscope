//! Thread database key and value definitions.
//!
//! One row per address per transaction it appears in, on either side. The
//! value is the address's balance after that transaction.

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

/// The balance of an address after a transaction, in satoshis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadsValue {
    /// Balance after the transaction, in satoshis.
    pub balance: u64,
}

impl Encode for ThreadsValue {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        self.balance.to_be_bytes()
    }
}

impl Decode for ThreadsValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let bytes: [u8; 8] = bytes.try_into().map_err(|_| CodecError::InvalidLength {
            expected: 8,
            actual: bytes.len(),
        })?;

        Ok(Self {
            balance: u64::from_be_bytes(bytes),
        })
    }
}
