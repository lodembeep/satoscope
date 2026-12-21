//! The UTXO map: outpoint maps to the `addr_id` of its address.
//!
//! This lives in its own LMDB environment, separate from the main index
//! env. It is working state used to resolve an input to the address of the
//! coin it spends, not part of the index, so it has no layout version of
//! its own.

use std::path::Path;

use codec::primitives::AddrId;
use codec::records::utxo::UtxoKey;
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, EnvOpenOptions, RoTxn, RwTxn};

use crate::IndexError;

const DB_NAME: &str = "utxo";
const MAP_SIZE: usize = 2 * 1024 * 1024 * 1024 * 1024; // 2 TiB, virtual and sparse.
const MAX_DBS: u32 = 1;

/// Opens the UTXO map's own LMDB environment.
///
/// # Errors
///
/// Returns an error if LMDB operations fail.
pub fn open_env(path: impl AsRef<Path>) -> Result<Env, IndexError> {
    unsafe {
        EnvOpenOptions::new()
            .max_dbs(MAX_DBS)
            .map_size(MAP_SIZE)
            .open(path)
            .map_err(IndexError::Lmdb)
    }
}

/// Typed handle to the UTXO map.
#[derive(Debug, Clone, Copy)]
pub struct UtxoDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> UtxoDb<'env> {
    /// Opens the UTXO database, creating it if it does not exist.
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

    /// Records the address of an unspent coin.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &UtxoKey,
        value: &AddrId,
    ) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads the address of an unspent coin, or `None` if the coin is
    /// unknown.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(&self, rtxn: &RoTxn<'env>, key: &UtxoKey) -> Result<Option<AddrId>, IndexError> {
        let Some(bytes) = self.0.get(rtxn, &key.encode()).map_err(IndexError::Lmdb)? else {
            return Ok(None);
        };

        AddrId::decode(bytes).map(Some).map_err(IndexError::Codec)
    }

    /// Removes an outpoint once its output has been spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn remove(&self, wtxn: &mut RwTxn<'env>, key: &UtxoKey) -> Result<(), IndexError> {
        self.0
            .delete(wtxn, &key.encode())
            .map(|_| ())
            .map_err(IndexError::Lmdb)
    }
}
