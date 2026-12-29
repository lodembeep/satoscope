//! UTXO map key and value definitions. The value is the coin's `AddrId`,
//! its amount and the transaction that made it.
//!
//! This is working state the ingest path uses to resolve an input to the
//! address of the coin it spends. It is not part of the index.

use crate::error::CodecError;
use crate::primitives::AddrId;
use crate::records::links::LinksKey;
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

/// A coin: its address, its value and where it was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UtxoValue {
    /// The coin's address.
    pub addr_id: AddrId,

    /// The coin's value, in satoshis.
    pub amount: u64,

    /// The transaction that made the coin.
    pub made: LinksKey,
}

impl UtxoValue {
    /// Whether `later` takes the place of this coin under the same name. A
    /// coinbase can repeat the txid of an earlier one whose coins are
    /// unspent: as in Bitcoin Core, the coin is then the later
    /// transaction's, with the same address and amount.
    #[must_use]
    pub fn replaced_by(&self, later: &Self) -> bool {
        self.made.tx_index.0 == 0
            && later.made.tx_index.0 == 0
            && self.made.height.0 < later.made.height.0
            && self.addr_id == later.addr_id
            && self.amount == later.amount
    }
}

impl Encode for UtxoValue {
    type Bytes = [u8; 20];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 20];

        bytes[..4].copy_from_slice(&self.addr_id.encode());
        bytes[4..12].copy_from_slice(&self.amount.to_be_bytes());
        bytes[12..].copy_from_slice(&self.made.encode());

        bytes
    }
}

impl Decode for UtxoValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 20 {
            return Err(CodecError::InvalidLength {
                expected: 20,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            addr_id: AddrId::decode(&bytes[..4])?,
            amount: u64::from_be_bytes(bytes[4..12].try_into().unwrap()),
            made: LinksKey::decode(&bytes[12..])?,
        })
    }
}
