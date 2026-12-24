#![deny(missing_docs)]

//! Binary encoding and decoding for Satoscope database records.

/// CRC32C, for what the storage engine writes.
pub mod checksum;

/// The likely `CoinJoin` rule, which the clusters leave out.
pub mod coinjoin;

/// Errors produced by the codec.
pub mod error;

/// Primitive types shared by database record definitions.
pub mod primitives;

/// Binary serialization and deserialization traits.
pub mod traits;

/// Database record definitions.
pub mod records;

/// The union-find of the clusters.
pub mod union_find;
