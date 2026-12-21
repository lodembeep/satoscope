//! Primitive types shared by database record definitions.

use crate::error::CodecError;
use crate::traits::{Decode, Encode};

/// Represents a Bitcoin block height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Height(pub u32);

/// Represents a transaction index within a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TxIndex(pub u32);

/// Represents an internal script identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AddrId(pub u32);

/// Represents a raw 32-byte hash digest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Hash32(pub [u8; 32]);

impl Encode for Height {
    type Bytes = [u8; 4];

    fn encode(&self) -> Self::Bytes {
        self.0.to_be_bytes()
    }
}

impl Decode for Height {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let bytes: [u8; 4] = bytes.try_into().map_err(|_| CodecError::InvalidLength {
            expected: 4,
            actual: bytes.len(),
        })?;

        Ok(Self(u32::from_be_bytes(bytes)))
    }
}

impl Encode for TxIndex {
    type Bytes = [u8; 4];

    fn encode(&self) -> Self::Bytes {
        self.0.to_be_bytes()
    }
}

impl Decode for TxIndex {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let bytes: [u8; 4] = bytes.try_into().map_err(|_| CodecError::InvalidLength {
            expected: 4,
            actual: bytes.len(),
        })?;

        Ok(Self(u32::from_be_bytes(bytes)))
    }
}

impl Encode for AddrId {
    type Bytes = [u8; 4];

    fn encode(&self) -> Self::Bytes {
        self.0.to_be_bytes()
    }
}

impl Decode for AddrId {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let bytes: [u8; 4] = bytes.try_into().map_err(|_| CodecError::InvalidLength {
            expected: 4,
            actual: bytes.len(),
        })?;

        Ok(Self(u32::from_be_bytes(bytes)))
    }
}

impl Encode for Hash32 {
    type Bytes = [u8; 32];

    fn encode(&self) -> Self::Bytes {
        self.0
    }
}

impl Decode for Hash32 {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let bytes: [u8; 32] = bytes.try_into().map_err(|_| CodecError::InvalidLength {
            expected: 32,
            actual: bytes.len(),
        })?;

        Ok(Self(bytes))
    }
}
