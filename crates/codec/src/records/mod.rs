//! Database record definitions.

/// Block database records.
pub mod blocks;

/// Address dictionary database records.
pub mod addr_dict;

/// Link database records: the addresses on each side of a transaction,
/// with their amounts.
pub mod links;

/// Source records: the coins each transaction spends, by where each was made.
pub mod sources;

/// Spend records: where a coin was spent.
pub mod spends;

/// Thread database records: the transactions an address appears in, and
/// its balance after each.
pub mod threads;

/// UTXO map records: outpoint to `addr_id` and amount.
pub mod utxo;

/// Undo records: what rolling a block back needs.
pub mod undo;

/// Day rollup records: what each address did on each day.
pub mod rollups;

/// Address flags records: the miner tag.
pub mod flags;

/// The links between addresses that a transaction makes.
pub mod edges;

/// Cluster records: addresses spent together.
pub mod clusters;
