//! Block ingestion.

/// Abstraction over where blocks come from, and a fixture-backed impl of it.
pub mod block_source;

/// `version` / `verack` handshake with a Bitcoin P2P peer.
pub mod handshake;
