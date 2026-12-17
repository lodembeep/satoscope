//! Primitive types shared by database record definitions.

use crate::error::CodecError;
use crate::traits::{Decode, Encode};

/// Represents a Bitcoin block height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Height(pub u32);

/// Represents a transaction index within a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TxIndex(pub u32);

/// Locates a transaction in the chain.
///
/// This is how transactions refer to each other. It is also all that is
/// needed to fetch one in full: ask a peer for the block at `height`, then
/// take the transaction at `tx_index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TxPos {
    /// Height of the containing block.
    pub height: Height,

    /// Transaction position within the block.
    pub tx_index: TxIndex,
}

/// Identifies an address: the first 10 bytes of SHA256(scriptPubKey).
///
/// 10 bytes keep records small while making a collision between any two
/// addresses on the chain negligible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AddrHash(pub [u8; 10]);

impl AddrHash {
    /// Shortens a SHA256(scriptPubKey) digest.
    #[must_use]
    pub fn from_digest(digest: [u8; 32]) -> Self {
        let mut bytes = [0; 10];

        bytes.copy_from_slice(&digest[..10]);

        Self(bytes)
    }
}

/// Represents an internal script identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AddrId(pub u64);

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

impl Encode for TxPos {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 8];

        bytes[..4].copy_from_slice(&self.height.encode());
        bytes[4..].copy_from_slice(&self.tx_index.encode());

        bytes
    }
}

impl Decode for TxPos {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 8 {
            return Err(CodecError::InvalidLength {
                expected: 8,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            height: Height::decode(&bytes[..4])?,
            tx_index: TxIndex::decode(&bytes[4..])?,
        })
    }
}

impl Encode for AddrHash {
    type Bytes = [u8; 10];

    fn encode(&self) -> Self::Bytes {
        self.0
    }
}

impl Decode for AddrHash {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let bytes: [u8; 10] = bytes.try_into().map_err(|_| CodecError::InvalidLength {
            expected: 10,
            actual: bytes.len(),
        })?;

        Ok(Self(bytes))
    }
}

impl Encode for AddrId {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        self.0.to_be_bytes()
    }
}

impl Decode for AddrId {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let bytes: [u8; 8] = bytes.try_into().map_err(|_| CodecError::InvalidLength {
            expected: 8,
            actual: bytes.len(),
        })?;

        Ok(Self(u64::from_be_bytes(bytes)))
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
