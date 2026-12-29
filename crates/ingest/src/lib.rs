//! Block ingestion.

/// Abstraction over where blocks come from, and a fixture-backed impl of it.
pub mod block_source;

/// Queues between the stages of the sync that hold at most some bytes.
pub mod budget;

/// P2P impl of `BlockSource`: pipelined `getdata` block fetch.
pub mod fetch;

/// Single blocks, by hash, from public peers.
pub mod single_fetch;

/// `version` / `verack` handshake with a Bitcoin P2P peer.
pub mod handshake;

/// `getheaders` sync of the block hashes up to the peer's tip.
pub mod header_sync;

/// The sum of a transaction's coins per address, and why a block is refused.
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

/// How a reorg is weighed.
pub mod rollback;

mod script_cache;

/// What the follower asks of the index it writes to.
mod store;

mod engine_store;

/// The stages ahead of the writer, and what it says it is doing.
pub mod sync;

/// A hash of every table of an engine folder.
pub mod store_digest;

/// What each command of `satoscope` takes, and the folders it accepts.
pub mod command;
pub mod config;

/// The version of the program and the commit it was built from.
pub mod version;
