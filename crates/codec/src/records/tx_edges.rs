//! Transaction edge database key and value definitions.
//!
//! One row per transaction lists the addresses on both of its sides, which
//! makes this table the transfer graph, ordered by time.

use crate::error::CodecError;
use crate::primitives::{AddrId, Height, TxIndex};
use crate::traits::{Decode, Encode};

const COUNT_SIZE: usize = 4;
const INPUT_SIZE: usize = 20;
const OUTPUT_SIZE: usize = 8;

/// Identifies a transaction by its position in the chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxEdgesKey {
    /// Height of the containing block.
    pub height: Height,

    /// Transaction position within the block.
    pub tx_index: TxIndex,
}

/// Identifies the output consumed by an input.
///
/// The four fields together are the `addr_out` key of that output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeInput {
    /// Internal address identifier of the spent output.
    pub addr_id: AddrId,

    /// Height of the block that created the spent output.
    pub prev_height: Height,

    /// Position in that block of the transaction that created the spent output.
    pub prev_tx_index: TxIndex,

    /// Output position within that transaction.
    pub prev_vout: u32,
}

/// Lists the addresses on both sides of a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxEdgesValue {
    /// Spent outputs, in `vin` order. Empty for a coinbase transaction.
    pub inputs: Vec<EdgeInput>,

    /// Receiving addresses, in `vout` order.
    pub outputs: Vec<AddrId>,
}

impl Encode for TxEdgesKey {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 8];

        bytes[..4].copy_from_slice(&self.height.encode());
        bytes[4..8].copy_from_slice(&self.tx_index.encode());

        bytes
    }
}

impl Decode for TxEdgesKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != 8 {
            return Err(CodecError::InvalidLength {
                expected: 8,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            height: Height::decode(&bytes[0..4])?,
            tx_index: TxIndex::decode(&bytes[4..8])?,
        })
    }
}

impl Encode for EdgeInput {
    type Bytes = [u8; INPUT_SIZE];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; INPUT_SIZE];

        bytes[0..8].copy_from_slice(&self.addr_id.encode());
        bytes[8..12].copy_from_slice(&self.prev_height.encode());
        bytes[12..16].copy_from_slice(&self.prev_tx_index.encode());
        bytes[16..20].copy_from_slice(&self.prev_vout.to_be_bytes());

        bytes
    }
}

impl Decode for EdgeInput {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != INPUT_SIZE {
            return Err(CodecError::InvalidLength {
                expected: INPUT_SIZE,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            addr_id: AddrId::decode(&bytes[0..8])?,
            prev_height: Height::decode(&bytes[8..12])?,
            prev_tx_index: TxIndex::decode(&bytes[12..16])?,
            prev_vout: u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
        })
    }
}

impl Encode for TxEdgesValue {
    type Bytes = Vec<u8>;

    fn encode(&self) -> Self::Bytes {
        let input_count = u32::try_from(self.inputs.len()).expect("input count fits in u32");

        let mut bytes = Vec::with_capacity(
            COUNT_SIZE + self.inputs.len() * INPUT_SIZE + self.outputs.len() * OUTPUT_SIZE,
        );

        bytes.extend_from_slice(&input_count.to_be_bytes());

        for input in &self.inputs {
            bytes.extend_from_slice(&input.encode());
        }

        for output in &self.outputs {
            bytes.extend_from_slice(&output.encode());
        }

        bytes
    }
}

impl Decode for TxEdgesValue {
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
            .saturating_mul(INPUT_SIZE);

        let (inputs, outputs) = rest
            .split_at_checked(inputs_size)
            .ok_or_else(|| invalid_length(inputs_size.saturating_add(COUNT_SIZE)))?;

        // The output count is implied by the length, so only whole entries are valid.
        if !outputs.len().is_multiple_of(OUTPUT_SIZE) {
            let whole = outputs.len().next_multiple_of(OUTPUT_SIZE);

            return Err(invalid_length(COUNT_SIZE + inputs_size + whole));
        }

        Ok(Self {
            inputs: inputs
                .as_chunks::<INPUT_SIZE>()
                .0
                .iter()
                .map(|chunk| EdgeInput::decode(chunk))
                .collect::<Result<_, _>>()?,
            outputs: outputs
                .as_chunks::<OUTPUT_SIZE>()
                .0
                .iter()
                .map(|chunk| AddrId::decode(chunk))
                .collect::<Result<_, _>>()?,
        })
    }
}
