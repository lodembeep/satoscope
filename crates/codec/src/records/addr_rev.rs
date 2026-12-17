//! Reverse address dictionary database key and value definitions.

use crate::error::CodecError;
use crate::primitives::AddrId;
use crate::traits::{Decode, Encode};

/// Identifies a script by its internal address ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddrRevKey {
    /// Internal address identifier.
    pub addr_id: AddrId,
}

/// Stores the original scriptPubKey.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddrRevValue {
    /// Original Bitcoin scriptPubKey bytes.
    pub script_pub_key: Vec<u8>,
}

impl Encode for AddrRevKey {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        self.addr_id.encode()
    }
}

impl Decode for AddrRevKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        Ok(Self {
            addr_id: AddrId::decode(bytes)?,
        })
    }
}

impl Encode for AddrRevValue {
    type Bytes = Vec<u8>;

    fn encode(&self) -> Self::Bytes {
        self.script_pub_key.clone()
    }
}

impl Decode for AddrRevValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        Ok(Self {
            script_pub_key: bytes.to_vec(),
        })
    }
}
