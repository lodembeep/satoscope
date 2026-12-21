//! Address dictionary database key and value definitions.

use crate::error::CodecError;
use crate::primitives::AddrId;
use crate::traits::{Decode, Encode};

/// Identifies a script by its SHA256 hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddrDictKey {
    /// SHA256 digest of the scriptPubKey.
    pub script_hash: [u8; 32],
}

/// Stores the internal identifier assigned to a script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddrDictValue {
    /// Internal address identifier.
    pub addr_id: AddrId,
}

impl Encode for AddrDictKey {
    type Bytes = [u8; 32];

    fn encode(&self) -> Self::Bytes {
        self.script_hash
    }
}

impl Decode for AddrDictKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let script_hash = bytes.try_into().map_err(|_| CodecError::InvalidLength {
            expected: 32,
            actual: bytes.len(),
        })?;

        Ok(Self { script_hash })
    }
}

impl Encode for AddrDictValue {
    type Bytes = [u8; 4];

    fn encode(&self) -> Self::Bytes {
        self.addr_id.encode()
    }
}

impl Decode for AddrDictValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        Ok(Self {
            addr_id: AddrId::decode(bytes)?,
        })
    }
}
