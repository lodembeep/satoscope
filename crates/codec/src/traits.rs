//! Binary encoding and decoding traits.

use crate::error::CodecError;

/// Converts a value into its binary representation.
pub trait Encode {
    /// Byte representation produced by [`Encode::encode`].
    ///
    /// Most records have a fixed on-disk size, so this is a fixed-size byte
    /// array; variable-length records use `Vec<u8>` instead.
    type Bytes: AsRef<[u8]>;

    /// Encodes the value into bytes.
    fn encode(&self) -> Self::Bytes;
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
