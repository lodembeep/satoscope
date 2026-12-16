//! Errors produced by binary encoding and decoding.

/// Represents an error encountered while decoding binary data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// The input has an unexpected length.
    InvalidLength {
        /// Expected number of bytes.
        expected: usize,
        /// Actual number of bytes.
        actual: usize,
    },

    /// A field contains an invalid value.
    InvalidValue {
        /// Name of the invalid field.
        field: &'static str,
        /// Invalid byte value.
        value: u8,
    },
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidLength { expected, actual } => {
                write!(f, "invalid length: expected {expected}, got {actual}")
            }
            Self::InvalidValue { field, value } => {
                write!(f, "invalid value for {field}: {value}")
            }
        }
    }
}

impl std::error::Error for CodecError {}
