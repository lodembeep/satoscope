//! What a block's inputs add up to, and what stops it from being indexed.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use bitcoin::OutPoint;
use codec::primitives::Height;
use codec::records::links::LinksEntry;
use codec::records::utxo::UtxoValue;

/// Error produced while indexing a block.
#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    /// An input spends a coin that is not in the UTXO map.
    #[error("block {height} spends unknown coin {outpoint}")]
    MissingCoin {
        /// Height of the block holding the input.
        height: u32,
        /// The coin it tried to spend.
        outpoint: OutPoint,
    },

    /// An amount or a balance does not fit in a u64.
    #[error("block {height} takes an amount of addr_id {addr_id} above 2^64 satoshis")]
    AmountOverflow {
        /// Height of the block holding the transaction.
        height: u32,
        /// The address.
        addr_id: u32,
    },
}

/// Lists each address of `coins` once, in order of first appearance, with
/// the sum of its coins.
pub(crate) fn summed(
    coins: Vec<UtxoValue>,
    height: Height,
) -> Result<Vec<LinksEntry>, IndexerError> {
    let mut entries: Vec<LinksEntry> = Vec::with_capacity(coins.len());
    let mut positions = HashMap::new();

    for coin in coins {
        match positions.entry(coin.addr_id) {
            Entry::Occupied(position) => {
                let entry: &mut LinksEntry = &mut entries[*position.get()];
                entry.amount =
                    entry
                        .amount
                        .checked_add(coin.amount)
                        .ok_or(IndexerError::AmountOverflow {
                            height: height.0,
                            addr_id: coin.addr_id.0,
                        })?;
            }
            Entry::Vacant(position) => {
                position.insert(entries.len());
                entries.push(LinksEntry {
                    addr_id: coin.addr_id,
                    amount: coin.amount,
                });
            }
        }
    }

    Ok(entries)
}
