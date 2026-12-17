//! The `tx_edges` database: one row per transaction, both sides of it.

use codec::records::tx_edges::{TxEdgesKey, TxEdgesValue};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding transaction edges.
pub const DB_NAME: &str = "tx_edges";

/// Typed handle to the `tx_edges` database.
#[derive(Debug, Clone, Copy)]
pub struct TxEdgesDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> TxEdgesDb<'env> {
    /// Opens the `tx_edges` database, creating it if it does not exist.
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

    /// Writes a transaction's edges.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &TxEdgesKey,
        value: &TxEdgesValue,
    ) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads a transaction's edges, or `None` if unknown.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(
        &self,
        rtxn: &RoTxn<'env>,
        key: &TxEdgesKey,
    ) -> Result<Option<TxEdgesValue>, IndexError> {
        let Some(bytes) = self.0.get(rtxn, &key.encode()).map_err(IndexError::Lmdb)? else {
            return Ok(None);
        };

        TxEdgesValue::decode(bytes)
            .map(Some)
            .map_err(IndexError::Codec)
    }

    /// Iterates every stored (key, edges) pair, in `height`/`tx_index`
    /// order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or a stored record cannot
    /// be decoded.
    pub fn entries<'txn>(
        &self,
        rtxn: &'txn RoTxn<'env>,
    ) -> Result<
        impl Iterator<Item = Result<(TxEdgesKey, TxEdgesValue), IndexError>> + 'txn,
        IndexError,
    > {
        let iter = self.0.iter(rtxn).map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key_bytes, value_bytes) = entry.map_err(IndexError::Lmdb)?;
            let key = TxEdgesKey::decode(key_bytes).map_err(IndexError::Codec)?;
            let value = TxEdgesValue::decode(value_bytes).map_err(IndexError::Codec)?;

            Ok((key, value))
        }))
    }
}
