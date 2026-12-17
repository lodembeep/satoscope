//! Database record definitions.

/// Block database records.
pub mod blocks;

/// Transaction database records.
pub mod tx;

/// Address history database records.
pub mod addr;

/// Transaction hash lookup database records (optional table).
pub mod txid;

/// Address dictionary database records (optional table).
pub mod addr_dict;

/// Reverse address dictionary database records (optional table).
pub mod addr_rev;

/// Address output database records (optional table).
pub mod addr_out;

/// Transaction edge database records (optional table).
pub mod tx_edges;
