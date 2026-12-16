//! Binary encoding and decoding traits.

use crate::error::CodecError;

/// Converts a value into its binary representation.
pub trait Encode {
    /// Encodes the value into bytes.
    fn encode(&self) -> Vec<u8>;
}

/// Reconstructs a value from its binary representation.
pub trait Decode: Sized {
    /// Decodes a value from bytes.
    ///
    /// # Errors
    ///
    /// Returns [`CodecError`] if the input cannot be decoded.
    fn decode(bytes: &[u8]) -> Result<Self, CodecError>;
}
