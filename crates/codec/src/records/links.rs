//! Link database key and value definitions.
//!
//! One row per transaction lists the addresses on each of its sides.

use crate::error::CodecError;
use crate::primitives::{AddrId, Height, TxIndex};
use crate::traits::{Decode, Encode};

const COUNT_SIZE: usize = 4;
const ADDR_ID_SIZE: usize = 4;

/// Identifies a transaction by its position in the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinksKey {
    /// Height of the containing block.
    pub height: Height,

    /// Transaction position within the block.
    pub tx_index: TxIndex,
}

/// Lists the addresses on both sides of a transaction.
///
/// Each side lists an address once, in order of first appearance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinksValue {
    /// Addresses of the spent coins. Empty for a coinbase transaction.
    pub inputs: Vec<AddrId>,

    /// Addresses of the outputs, `OP_RETURN` excluded.
    pub outputs: Vec<AddrId>,
}

impl Encode for LinksKey {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 8];

        bytes[..4].copy_from_slice(&self.height.encode());
        bytes[4..].copy_from_slice(&self.tx_index.encode());

        bytes
    }
}

impl Decode for LinksKey {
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

impl Encode for LinksValue {
    type Bytes = Vec<u8>;

    fn encode(&self) -> Self::Bytes {
        let input_count = u32::try_from(self.inputs.len()).expect("input count fits in u32");

        let mut bytes = Vec::with_capacity(
            COUNT_SIZE + (self.inputs.len() + self.outputs.len()) * ADDR_ID_SIZE,
        );

        bytes.extend_from_slice(&input_count.to_be_bytes());

        for addr_id in self.inputs.iter().chain(&self.outputs) {
            bytes.extend_from_slice(&addr_id.encode());
        }

        bytes
    }
}

impl Decode for LinksValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let invalid_length = |expected| CodecError::InvalidLength {
            expected,
            actual: bytes.len(),
        };

        let (count, rest) = bytes
            .split_first_chunk::<COUNT_SIZE>()
            .ok_or_else(|| invalid_length(COUNT_SIZE))?;

        let inputs_size = usize::try_from(u32::from_be_bytes(*count))
            .unwrap_or(usize::MAX)
            .saturating_mul(ADDR_ID_SIZE);

        let (inputs, outputs) = rest
            .split_at_checked(inputs_size)
            .ok_or_else(|| invalid_length(inputs_size.saturating_add(COUNT_SIZE)))?;

        // The output count is implied by the length, so only whole entries are valid.
        if !outputs.len().is_multiple_of(ADDR_ID_SIZE) {
            let whole = outputs.len().next_multiple_of(ADDR_ID_SIZE);

            return Err(invalid_length(COUNT_SIZE + inputs_size + whole));
        }

        let addr_ids = |side: &[u8]| {
            side.as_chunks::<ADDR_ID_SIZE>()
                .0
                .iter()
                .map(|chunk| AddrId::decode(chunk))
                .collect::<Result<_, _>>()
        };

        Ok(Self {
            inputs: addr_ids(inputs)?,
            outputs: addr_ids(outputs)?,
        })
    }
}
