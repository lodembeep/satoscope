//! The `tx` database: who is on each side of a transaction.

use codec::primitives::TxPos;
use codec::records::tx::TxValue;
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding transactions.
pub const DB_NAME: &str = "tx";

/// Typed handle to the `tx` database.
#[derive(Debug, Clone, Copy)]
pub struct TxDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> TxDb<'env> {
    /// Opens the `tx` database, creating it if it does not exist.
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

    /// Writes a transaction.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        pos: TxPos,
        value: &TxValue,
    ) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &pos.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads a transaction, or `None` if unknown.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(&self, rtxn: &RoTxn<'env>, pos: TxPos) -> Result<Option<TxValue>, IndexError> {
        self.0
            .get(rtxn, &pos.encode())
            .map_err(IndexError::Lmdb)?
            .map(|bytes| TxValue::decode(bytes).map_err(IndexError::Codec))
            .transpose()
    }
}
