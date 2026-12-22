//! Address flags records: one byte of flags per tagged address, keyed by
//! its `addr_id`.

use crate::error::CodecError;
use crate::traits::{Decode, Encode};

/// The flags of an address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AddrFlags(pub u8);

impl AddrFlags {
    /// The address received the output of a coinbase.
    pub const MINER: AddrFlags = AddrFlags(1);

    /// Whether every bit of `flag` is set.
    #[must_use]
    pub fn contains(self, flag: AddrFlags) -> bool {
        self.0 & flag.0 == flag.0
    }
}

impl Encode for AddrFlags {
    type Bytes = [u8; 1];

    fn encode(&self) -> Self::Bytes {
        [self.0]
    }
}

impl Decode for AddrFlags {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        match bytes {
            [flags] => Ok(Self(*flags)),
            _ => Err(CodecError::InvalidLength {
                expected: 1,
                actual: bytes.len(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_round_trip_in_one_byte() {
        assert_eq!(AddrFlags::MINER.encode(), [1]);
        assert_eq!(AddrFlags::decode(&[1]), Ok(AddrFlags::MINER));
        assert!(AddrFlags::decode(&[]).is_err());
        assert!(AddrFlags::decode(&[1, 0]).is_err());
        assert!(AddrFlags::MINER.contains(AddrFlags::MINER));
        assert!(!AddrFlags::default().contains(AddrFlags::MINER));
    }
}
