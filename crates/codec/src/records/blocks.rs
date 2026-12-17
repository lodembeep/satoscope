//! Block database key and value definitions.

use crate::error::CodecError;
use crate::primitives::Height;
use crate::traits::{Decode, Encode};

/// Identifies a block by its height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockKey {
    /// Block height.
    pub height: Height,
}

/// Stores block metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockValue {
    /// Raw 32-byte block hash.
    pub hash: [u8; 32],

    /// Unix timestamp from the block header.
    pub header_time: u32,
}

impl Encode for BlockKey {
    type Bytes = [u8; 4];

    fn encode(&self) -> Self::Bytes {
        self.height.encode()
    }
}

impl Decode for BlockKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        Ok(Self {
            height: Height::decode(bytes)?,
        })
    }
}

impl Encode for BlockValue {
    type Bytes = [u8; 36];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 36];

        bytes[..32].copy_from_slice(&self.hash);
        bytes[32..36].copy_from_slice(&self.header_time.to_be_bytes());

        bytes
    }
}

impl Decode for BlockValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 36 {
            return Err(CodecError::InvalidLength {
                expected: 36,
                actual: bytes.len(),
            });
        }

        let hash = bytes[..32].try_into().unwrap();

        let header_time = u32::from_be_bytes(bytes[32..36].try_into().unwrap());

        Ok(Self { hash, header_time })
    }
}
