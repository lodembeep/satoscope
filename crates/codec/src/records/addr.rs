//! Address history database key definition.
//!
//! One row per (address, transaction, side). The key holds everything, so
//! the stored value is empty. All rows of an address are contiguous and in
//! chain order, which makes its history one prefix scan.

use crate::error::CodecError;
use crate::primitives::{AddrHash, TxPos};
use crate::traits::{Decode, Encode};

const KEY_SIZE: usize = 19;

/// Which side of a transaction an address is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Side {
    /// The address received coins.
    In = 0,

    /// The address spent coins.
    Out = 1,
}

/// Identifies one appearance of an address in a transaction.
///
/// An address on both sides of a transaction has two rows. Appearing
/// several times on the same side gives a single row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AddrKey {
    /// Address hash.
    pub addr: AddrHash,

    /// Transaction the address appears in.
    pub tx: TxPos,

    /// Side of the transaction the address is on.
    pub side: Side,
}

impl Encode for AddrKey {
    type Bytes = [u8; KEY_SIZE];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; KEY_SIZE];

        bytes[..10].copy_from_slice(&self.addr.encode());
        bytes[10..18].copy_from_slice(&self.tx.encode());
        bytes[18] = self.side as u8;

        bytes
    }
}

impl Decode for AddrKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != KEY_SIZE {
            return Err(CodecError::InvalidLength {
                expected: KEY_SIZE,
                actual: bytes.len(),
            });
        }

        let side = match bytes[18] {
            0 => Side::In,
            1 => Side::Out,
            value => {
                return Err(CodecError::InvalidValue {
                    field: "side",
                    value,
                });
            }
        };

        Ok(Self {
            addr: AddrHash::decode(&bytes[..10])?,
            tx: TxPos::decode(&bytes[10..18])?,
            side,
        })
    }
}
