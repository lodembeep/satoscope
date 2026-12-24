//! Block ingestion.

/// Abstraction over where blocks come from, and a fixture-backed impl of it.
pub mod block_source;

/// Queues between the stages of the sync that hold at most some bytes.
pub mod budget;

/// Groups addresses spent together: a batch job after a sync.
pub mod clusters;

/// P2P impl of `BlockSource`: pipelined `getdata` block fetch.
pub mod fetch;

/// `version` / `verack` handshake with a Bitcoin P2P peer.
pub mod handshake;

/// `getheaders` sync of the block hashes up to the peer's tip.
pub mod header_sync;

/// Turns blocks into index rows: `blocks`, `addr_dict`, `links`,
/// `threads`, and the UTXO map.
pub mod indexer;

/// Follows the chain: catches up, then indexes new blocks as they come.
pub mod follow;

/// How much memory the sync is given, and how it is shared.
pub mod memory;

/// Downloads blocks from several peers at once.
pub mod multi_fetch;

/// Finds public peers.
pub mod peers;

/// Hashes blocks down to what the index needs, without a database.
pub mod prepare;

/// Rolls the index and the UTXO map back after a reorg.
pub mod rollback;

mod script_cache;

/// The index the follower writes to.
mod store;

mod engine_store;

/// Checkpointed, resumable indexing of a block source.
pub mod sync;

/// The same hash for the same data from an LMDB index or an engine folder.
pub mod store_digest;

/// The two forms of `index_chain`, and the folders each accepts.
pub mod command;
pub mod config;

/// The version of the program and the commit it was built from.
pub mod version;
