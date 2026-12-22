//! UTXO map key definition. The value is the coin's `AddrId`.
//!
//! This is working state the ingest path uses to resolve an input to the
//! address of the coin it spends. It is not part of the index, and lives
//! in its own LMDB environment.

use crate::error::CodecError;
use crate::traits::{Decode, Encode};

/// Identifies an output by the outpoint that creates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UtxoKey {
    /// Transaction ID of the output.
    pub txid: [u8; 32],

    /// Output position within that transaction.
    pub vout: u32,
}

impl Encode for UtxoKey {
    type Bytes = [u8; 36];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 36];

        bytes[0..32].copy_from_slice(&self.txid);
        bytes[32..36].copy_from_slice(&self.vout.to_be_bytes());

        bytes
    }
}

impl Decode for UtxoKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 36 {
            return Err(CodecError::InvalidLength {
                expected: 36,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            txid: bytes[0..32].try_into().unwrap(),
            vout: u32::from_be_bytes(bytes[32..36].try_into().unwrap()),
        })
    }
}
