//! Database record definitions.

/// Block database records.
pub mod blocks;

/// Address dictionary database records.
pub mod addr_dict;

/// Link database records: the addresses on each side of a transaction.
pub mod links;

/// Thread database records: the transactions an address appears in.
pub mod threads;

/// UTXO map records: outpoint to `addr_id`.
pub mod utxo;

/// Undo records: what rolling a block back needs.
pub mod undo;
