//! UTXO map key and value definitions: outpoint to (addr_id, height, tx_index).
//!
//! This is working state the ingest path uses to resolve an input to the
//! output it spends. It is not part of the frozen on-disk record schema
//! in `docs/database-schema.md`, and lives in its own LMDB environment.

use crate::error::CodecError;
use crate::primitives::{AddrId, Height, TxIndex};
use crate::traits::{Decode, Encode};

/// Identifies an output by the outpoint that creates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UtxoKey {
    /// Transaction ID of the output.
    pub txid: [u8; 32],

    /// Output position within that transaction.
    pub vout: u32,
}

/// Locates an unspent output's `addr_out` row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtxoValue {
    /// Internal address identifier of the output.
    pub addr_id: AddrId,

    /// Height of the block containing the output.
    pub height: Height,

    /// Transaction position within that block.
    pub tx_index: TxIndex,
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

impl Encode for UtxoValue {
    type Bytes = [u8; 16];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 16];

        bytes[0..8].copy_from_slice(&self.addr_id.encode());
        bytes[8..12].copy_from_slice(&self.height.encode());
        bytes[12..16].copy_from_slice(&self.tx_index.encode());

        bytes
    }
}

impl Decode for UtxoValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 16 {
            return Err(CodecError::InvalidLength {
                expected: 16,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            addr_id: AddrId::decode(&bytes[0..8])?,
            height: Height::decode(&bytes[8..12])?,
            tx_index: TxIndex::decode(&bytes[12..16])?,
        })
    }
}
