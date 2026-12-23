//! Rolls the index and the UTXO map back to an earlier block, after a reorg.
//!
//! Each of the last [`UNDO_BLOCKS`] blocks has an undo record next to the
//! index, written in the same transaction as its index rows. It names the
//! coins the block created and spent, the spent ones with their address and
//! value, and the addresses it saw first. A rollback undoes the blocks from
//! the last one down:
//!
//! 1. The UTXO map gets back the coins the blocks spent and loses the ones
//!    they created. In the same transaction it lowers its height and marks
//!    the rollback as started.
//! 2. The index loses the blocks' rows, their new addresses and their undo
//!    records, in one transaction.
//! 3. The mark is removed.
//!
//! A crash after step 1 leaves the mark, and [`finish`] does steps 2 and 3
//! when the databases are opened again. Without it, the lower height would
//! look like the UTXO map was behind, and the old blocks would be replayed.
//!
//! The ids of the removed addresses are handed out again by the next
//! blocks, so ids keep following chain order.
//!
//! Balances need nothing more: the balance of an address is its last
//! `threads` row, so once the rows of the removed blocks are gone, every
//! balance is the one it had at the new tip.

use std::collections::BTreeSet;

use bitcoin::pow::{CompactTarget, Target, Work};
use bitcoin::{BlockHash, hashes::Hash};
use codec::primitives::Height;
use codec::records::addr_dict::AddrDictKey;
use codec::records::blocks::BlockKey;
use codec::records::threads::ThreadsKey;
use heed::Env;
use index::IndexError;
use index::addr_dict::AddrDictDb;
use index::blocks::BlocksDb;
use index::clusters::ClustersDb;
use index::links::LinksDb;
use index::rollups::RollupsDb;
use index::threads::ThreadsDb;
use index::undo::{UNDO_BLOCKS, UndoDb};
use index::utxo::UtxoDb;

/// Error produced while rolling back.
#[derive(Debug, thiserror::Error)]
pub enum RollbackError {
    /// A database operation failed.
    #[error("database error: {0}")]
    Db(#[from] IndexError),

    /// A block to roll back has no undo record: the reorg is deeper than
    /// the last [`UNDO_BLOCKS`] blocks.
    #[error("block {height} cannot be rolled back: only the last {UNDO_BLOCKS} blocks can")]
    TooDeep {
        /// Height of the block.
        height: u32,
    },

    /// The rollback would remove blocks that the day rollups already
    /// count, or the block after them, which ended their last day. They
    /// are written only for blocks more than [`UNDO_BLOCKS`] below the tip,
    /// so this means the two limits no longer match.
    #[error(
        "cannot roll back to block {to}: the day rollups count the blocks up to {mark}, \
         and the block after them ended their last day"
    )]
    BelowRollups {
        /// The height the rollback goes to.
        to: u32,
        /// The last block the rollups count.
        mark: u32,
    },

    /// The groups of addresses cover a block the rollback would remove.
    /// The undo records reach one block less deep than the grouping, so
    /// this only fires if the two limits stop matching.
    #[error(
        "cannot roll back to block {to}: the groups of addresses cover the blocks up to {through}"
    )]
    BelowGrouping {
        /// The height the rollback goes to.
        to: u32,
        /// The last block the groups cover.
        through: u32,
    },
}

/// Where the index leaves a chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fork {
    /// Height of the last indexed block that is on the chain.
    pub height: u32,

    /// Number of indexed blocks above it, which the chain does not have.
    pub blocks: u32,

    /// Their work, or at least the work of the ones that still have an undo
    /// record, counted down from the last one.
    pub work: Work,

    /// The highest of them without an undo record, if any. Rolling back to
    /// the fork is then impossible, and `work` falls short.
    pub too_deep: Option<u32>,
}

/// Finds where the index leaves `chain`, which holds every block hash from
/// genesis up. Returns `None` if the last indexed block is on it.
///
/// A fork deeper than the undo records is still found, so that a chain
/// with less work can be told apart from one that cannot be rolled back to.
///
/// # Errors
///
/// Returns an error if a database read fails, or if not even the genesis
/// block is shared.
pub fn fork(env: &Env, chain: &[BlockHash]) -> Result<Option<Fork>, RollbackError> {
    let blocks = BlocksDb::open(env)?;
    let undo = UndoDb::open(env)?;
    let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;

    let Some((tip, _)) = blocks.last(&rtxn)? else {
        return Ok(None);
    };

    let mut work = Work::from_be_bytes([0; 32]);
    let mut too_deep = None;
    for height in (0..=tip.height.0).rev() {
        let row = blocks.get(
            &rtxn,
            &BlockKey {
                height: Height(height),
            },
        )?;
        let on_chain = chain
            .get(usize::try_from(height).unwrap_or(usize::MAX))
            .is_some_and(|hash| Some(hash.to_byte_array()) == row.map(|row| row.hash));

        if on_chain {
            return Ok((height != tip.height.0).then_some(Fork {
                height,
                blocks: tip.height.0 - height,
                work,
                too_deep,
            }));
        }

        // Records exist from the last block down, without gaps.
        if too_deep.is_none() {
            match undo.get(&rtxn, Height(height))? {
                Some(record) => work = work + work_of(record.bits),
                None => too_deep = Some(height),
            }
        }
    }

    // Not even the genesis block is shared.
    Err(RollbackError::TooDeep { height: 0 })
}

/// Work of a block whose header has these `bits`.
#[must_use]
pub fn work_of(bits: u32) -> Work {
    Target::from_compact(CompactTarget::from_consensus(bits)).to_work()
}

/// Rolls the index and the UTXO map back so that the block at `to` is the
/// last one.
///
/// # Errors
///
/// Returns an error if a database operation fails, or if a block above `to`
/// has no undo record. Nothing is changed in that case.
pub fn roll_back(env: &Env, utxo_env: &Env, to: Height) -> Result<(), RollbackError> {
    start(env, utxo_env, to)?;
    finish(env, utxo_env)
}

/// Step 1 of a rollback to `to`. See the module documentation.
///
/// Running it again has no further effect on the UTXO map.
///
/// # Errors
///
/// Returns an error if a database operation fails, or if a block above `to`
/// has no undo record. Nothing is changed in that case.
pub fn start(env: &Env, utxo_env: &Env, to: Height) -> Result<(), RollbackError> {
    let blocks = BlocksDb::open(env)?;
    let undo = UndoDb::open(env)?;
    let utxo = UtxoDb::open(utxo_env)?;
    let rollups = RollupsDb::open(env)?;
    let clusters = ClustersDb::open(env)?;

    let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
    let tip = blocks.last(&rtxn)?.map_or(0, |(key, _)| key.height.0);

    // Every record is checked before anything changes.
    let mut records = Vec::new();
    for height in (to.0 + 1..=tip).rev() {
        let record = undo
            .get(&rtxn, Height(height))?
            .ok_or(RollbackError::TooDeep { height })?;
        records.push((height, record));
    }
    if let Some(state) = clusters.state(&rtxn)?
        && to < state.through
    {
        return Err(RollbackError::BelowGrouping {
            to: to.0,
            through: state.through.0,
        });
    }
    if let Some(mark) = rollups.mark(&rtxn)?
        && to <= mark.height
    {
        return Err(RollbackError::BelowRollups {
            to: to.0,
            mark: mark.height.0,
        });
    }

    let mut wtxn = utxo_env.write_txn().map_err(IndexError::Lmdb)?;
    if let Some(utxo_height) = utxo.height(&wtxn)? {
        // After a crash between the two commits of a batch, the UTXO map
        // does not have the last blocks of the index yet.
        for (_, record) in records
            .iter()
            .filter(|(height, _)| *height <= utxo_height.0)
        {
            // Spent first: a coin created and spent within the blocks rolled
            // back comes back, then goes away with the block that made it.
            for (key, coin) in &record.spent {
                utxo.put(&mut wtxn, key, coin)?;
            }
            for key in &record.created {
                utxo.remove(&mut wtxn, key)?;
            }
        }
        if utxo_height > to {
            utxo.set_height(&mut wtxn, to)?;
        }
    }
    utxo.set_rollback_to(&mut wtxn, Some(to))?;
    wtxn.commit().map_err(IndexError::Lmdb)?;

    Ok(())
}

/// Steps 2 and 3 of a rollback that [`start`] began, if there is one. See
/// the module documentation.
///
/// # Errors
///
/// Returns an error if a database operation fails, or if a block to remove
/// has no undo record.
pub fn finish(env: &Env, utxo_env: &Env) -> Result<(), RollbackError> {
    let utxo = UtxoDb::open(utxo_env)?;
    let to = {
        let rtxn = utxo_env.read_txn().map_err(IndexError::Lmdb)?;
        utxo.rollback_to(&rtxn)?
    };
    let Some(to) = to else {
        return Ok(());
    };

    let blocks = BlocksDb::open(env)?;
    let links = LinksDb::open(env)?;
    let threads = ThreadsDb::open(env)?;
    let addr_dict = AddrDictDb::open(env)?;
    let undo = UndoDb::open(env)?;

    let mut wtxn = env.write_txn().map_err(IndexError::Lmdb)?;
    let tip = blocks.last(&wtxn)?.map_or(0, |(key, _)| key.height.0);

    for height in (to.0 + 1..=tip).rev() {
        let height = Height(height);
        let record = undo
            .get(&wtxn, height)?
            .ok_or(RollbackError::TooDeep { height: height.0 })?;

        for (key, value) in links.block(&wtxn, height)? {
            let addr_ids: BTreeSet<_> = value
                .inputs
                .iter()
                .chain(&value.outputs)
                .map(|entry| entry.addr_id)
                .collect();
            for addr_id in addr_ids {
                threads.remove(
                    &mut wtxn,
                    &ThreadsKey {
                        addr_id,
                        height,
                        tx_index: key.tx_index,
                    },
                )?;
            }
        }
        for script_hash in record.new_addresses {
            addr_dict.remove(&mut wtxn, &AddrDictKey { script_hash })?;
        }
        undo.remove(&mut wtxn, height)?;
    }
    let above = Height(to.0 + 1);
    links.remove_from(&mut wtxn, above)?;
    blocks.remove_from(&mut wtxn, above)?;
    wtxn.commit().map_err(IndexError::Lmdb)?;

    let mut wtxn = utxo_env.write_txn().map_err(IndexError::Lmdb)?;
    utxo.set_rollback_to(&mut wtxn, None)?;
    wtxn.commit().map_err(IndexError::Lmdb)?;

    Ok(())
}
