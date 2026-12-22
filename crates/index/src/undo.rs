//! The `undo` database: block height maps to the block's undo record.
//!
//! It lives in the main env, so that a block's undo record commits with its
//! index rows. It is not part of the index: only the last
//! [`UNDO_BLOCKS`] blocks have one.

use codec::primitives::Height;
use codec::records::undo::UndoValue;
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding undo records.
pub const DB_NAME: &str = "undo";

/// Number of blocks, counted back from the last one, that keep an undo
/// record. This is the deepest reorg that can be rolled back.
pub const UNDO_BLOCKS: u32 = 100;

/// Typed handle to the `undo` database.
#[derive(Debug, Clone, Copy)]
pub struct UndoDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> UndoDb<'env> {
    /// Opens the `undo` database, creating it if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if LMDB operations fail.
    pub fn open(env: &'env Env) -> Result<Self, IndexError> {
        let wtxn = env.write_txn().map_err(IndexError::Lmdb)?;

        let db = env
            .create_databases_and_commit(wtxn, |opener, wtxn| {
                let db = opener.create_database::<Bytes, Bytes>(wtxn, Some(DB_NAME))?;

                Ok(CommitOrAbort::<_, ()>::Commit(db))
            })
            .map_err(IndexError::Lmdb)?
            .unwrap_commit();

        Ok(Self(db))
    }

    /// Stores a block's undo record.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        height: Height,
        value: &UndoValue,
    ) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &height.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads a block's undo record, or `None` if it has none.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(&self, rtxn: &RoTxn<'env>, height: Height) -> Result<Option<UndoValue>, IndexError> {
        let Some(bytes) = self
            .0
            .get(rtxn, &height.encode())
            .map_err(IndexError::Lmdb)?
        else {
            return Ok(None);
        };

        UndoValue::decode(bytes)
            .map(Some)
            .map_err(IndexError::Codec)
    }

    /// Removes a block's undo record, if it has one.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn remove(&self, wtxn: &mut RwTxn<'env>, height: Height) -> Result<(), IndexError> {
        self.0
            .delete(wtxn, &height.encode())
            .map(|_| ())
            .map_err(IndexError::Lmdb)
    }
}
