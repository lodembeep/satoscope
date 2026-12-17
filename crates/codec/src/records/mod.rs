//! Database record definitions.

/// Block database records.
pub mod blocks;

/// Transaction database records.
pub mod tx;

/// Address dictionary database records.
pub mod addr_dict;

/// Reverse address dictionary database records.
pub mod addr_rev;

/// Address output database records.
pub mod addr_out;

/// Transaction edge database records.
pub mod tx_edges;

/// UTXO map records: outpoint to (addr_id, height, tx_index).
pub mod utxo;
