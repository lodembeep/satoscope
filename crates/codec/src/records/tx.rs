//! Transaction database value definitions.
//!
//! One row per transaction, keyed by its [`TxPos`], listing who is on each
//! side of it. Amounts, scripts and full addresses are not stored: the key
//! says which block to fetch to read them.

use crate::error::CodecError;
use crate::primitives::{AddrHash, Hash32, TxPos};
use crate::traits::{Decode, Encode};

const TXID_SIZE: usize = 32;
const COUNT_SIZE: usize = 4;
const HEAD_SIZE: usize = TXID_SIZE + COUNT_SIZE;
const INPUT_SIZE: usize = 18;
const OUTPUT_SIZE: usize = 10;

/// An address spending in a transaction, and where its coin came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxInput {
    /// Address that owned the spent coin.
    pub addr: AddrHash,

    /// Transaction that created the spent coin.
    pub from: TxPos,
}

/// Stores a transaction's hash and the addresses on both sides of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxValue {
    /// Transaction hash.
    pub txid: Hash32,

    /// Spending addresses. Empty for a coinbase transaction.
    pub inputs: Vec<TxInput>,

    /// Receiving addresses. `OP_RETURN` outputs are left out.
    pub outputs: Vec<AddrHash>,
}

impl Encode for TxInput {
    type Bytes = [u8; INPUT_SIZE];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; INPUT_SIZE];

        bytes[..10].copy_from_slice(&self.addr.encode());
        bytes[10..].copy_from_slice(&self.from.encode());

        bytes
    }
}

impl Decode for TxInput {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        if bytes.len() != INPUT_SIZE {
            return Err(CodecError::InvalidLength {
                expected: INPUT_SIZE,
                actual: bytes.len(),
            });
        }

        Ok(Self {
            addr: AddrHash::decode(&bytes[..10])?,
            from: TxPos::decode(&bytes[10..])?,
        })
    }
}

impl Encode for TxValue {
    type Bytes = Vec<u8>;

    fn encode(&self) -> Self::Bytes {
        let input_count = u32::try_from(self.inputs.len()).expect("input count fits in u32");

        let mut bytes = Vec::with_capacity(
            HEAD_SIZE + self.inputs.len() * INPUT_SIZE + self.outputs.len() * OUTPUT_SIZE,
        );

        bytes.extend_from_slice(&self.txid.encode());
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

impl Decode for TxValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let invalid_length = |expected| CodecError::InvalidLength {
            expected,
            actual: bytes.len(),
        };

        let (head, rest) = bytes
            .split_at_checked(HEAD_SIZE)
            .ok_or_else(|| invalid_length(HEAD_SIZE))?;

        let (txid, count) = head.split_at(TXID_SIZE);
        let count = u32::from_be_bytes(count.try_into().unwrap());

        let inputs_size = usize::try_from(count)
            .unwrap_or(usize::MAX)
            .saturating_mul(INPUT_SIZE);

        let (inputs, outputs) = rest
            .split_at_checked(inputs_size)
            .ok_or_else(|| invalid_length(inputs_size.saturating_add(HEAD_SIZE)))?;

        // The output count is implied by the length, so only whole entries are valid.
        if !outputs.len().is_multiple_of(OUTPUT_SIZE) {
            let whole = outputs.len().next_multiple_of(OUTPUT_SIZE);

            return Err(invalid_length(HEAD_SIZE + inputs_size + whole));
        }

        Ok(Self {
            txid: Hash32::decode(txid)?,
            inputs: inputs
                .chunks_exact(INPUT_SIZE)
                .map(TxInput::decode)
                .collect::<Result<_, _>>()?,
            outputs: outputs
                .chunks_exact(OUTPUT_SIZE)
                .map(AddrHash::decode)
                .collect::<Result<_, _>>()?,
        })
    }
}
