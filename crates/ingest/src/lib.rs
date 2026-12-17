//! Block ingestion.

/// Abstraction over where blocks come from, and a fixture-backed impl of it.
pub mod block_source;

/// P2P impl of `BlockSource`: pipelined `getdata` block fetch.
pub mod fetch;

/// `version` / `verack` handshake with a Bitcoin P2P peer.
pub mod handshake;

/// `getheaders` sync of the `blocks` database up to the peer's tip.
pub mod header_sync;

/// Output path: interning scripts, `addr_out`, the UTXO map, and the
/// outputs half of `tx_edges`.
pub mod outputs;
