//! The UTXO map: outpoint maps to the `addr_id` of its address and its
//! value.
//!
//! This lives in its own LMDB environment, separate from the main index
//! env. It is working state used to resolve an input to the address of the
//! coin it spends, not part of the index. It carries the same layout version
//! as the index, so that a map from an older layout is rejected.

use std::path::Path;

use codec::error::CodecError;
use codec::primitives::Height;
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, EnvFlags, EnvOpenOptions, RoTxn, RwTxn};

use crate::{IndexError, LAYOUT_VERSION};

const DB_NAME: &str = "utxo";
const STATE_DB: &str = "state";
const HEIGHT_KEY: &[u8] = b"height";
const ROLLBACK_KEY: &[u8] = b"rollback_to";
const LAYOUT_VERSION_KEY: &[u8] = b"layout_version";
const MAP_SIZE: usize = 2 * 1024 * 1024 * 1024 * 1024; // 2 TiB, virtual and sparse.
const MAX_DBS: u32 = 2;

/// Tables of the UTXO environment.
pub const TABLES: u32 = MAX_DBS;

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
            // Reads are random keys: reading ahead of them only loads pages
            // that nobody needs.
            .flags(EnvFlags::NO_READ_AHEAD)
            .open(path)
            .map_err(IndexError::Lmdb)
    }
}

/// Typed handle to the UTXO map and the height it is at.
#[derive(Debug, Clone, Copy)]
pub struct UtxoDb<'env> {
    coins: Database<'env, Bytes, Bytes>,
    state: Database<'env, Bytes, Bytes>,
}

impl<'env> UtxoDb<'env> {
    /// Opens the UTXO database, creating it if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if LMDB operations fail, or if the map was written
    /// with another layout version.
    pub fn open(env: &'env Env) -> Result<Self, IndexError> {
        let wtxn = env.write_txn().map_err(IndexError::Lmdb)?;

        let (coins, state) = env
            .create_databases_and_commit(wtxn, |opener, wtxn| {
                let coins = opener.create_database::<Bytes, Bytes>(wtxn, Some(DB_NAME))?;
                let state = opener.create_database::<Bytes, Bytes>(wtxn, Some(STATE_DB))?;

                Ok(CommitOrAbort::<_, ()>::Commit((coins, state)))
            })
            .map_err(IndexError::Lmdb)?
            .unwrap_commit();

        let db = Self { coins, state };
        db.check_layout_version(env)?;

        Ok(db)
    }

    /// Marks a new map with the current layout version, and rejects any
    /// other. Maps from before the marker existed count as version 0.
    fn check_layout_version(&self, env: &'env Env) -> Result<(), IndexError> {
        let mut wtxn = env.write_txn().map_err(IndexError::Lmdb)?;

        let stored = self
            .state
            .get(&wtxn, LAYOUT_VERSION_KEY)
            .map_err(IndexError::Lmdb)?
            .map_or(Ok(None), |bytes| {
                bytes
                    .try_into()
                    .map(|bytes| Some(u32::from_be_bytes(bytes)))
                    .map_err(|_| {
                        IndexError::Codec(CodecError::InvalidLength {
                            expected: 4,
                            actual: bytes.len(),
                        })
                    })
            })?;

        let actual = match stored {
            Some(version) => version,
            None if self.coins.is_empty(&wtxn).map_err(IndexError::Lmdb)? => {
                self.state
                    .put(&mut wtxn, LAYOUT_VERSION_KEY, &LAYOUT_VERSION.to_be_bytes())
                    .map_err(IndexError::Lmdb)?;
                return wtxn.commit().map_err(IndexError::Lmdb);
            }
            None => 0,
        };

        if actual != LAYOUT_VERSION {
            return Err(IndexError::LayoutVersionMismatch {
                expected: LAYOUT_VERSION,
                actual,
            });
        }

        Ok(())
    }

    /// Reads the height of the last block applied to the map, or `None` if
    /// there is none yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn height(&self, rtxn: &RoTxn<'env>) -> Result<Option<Height>, IndexError> {
        self.state
            .get(rtxn, HEIGHT_KEY)
            .map_err(IndexError::Lmdb)?
            .map(Height::decode)
            .transpose()
            .map_err(IndexError::Codec)
    }

    /// Records the height of the last block applied to the map.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn set_height(&self, wtxn: &mut RwTxn<'env>, height: Height) -> Result<(), IndexError> {
        self.state
            .put(wtxn, HEIGHT_KEY, &height.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads the height a rollback in progress goes back to, or `None` if
    /// there is none.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn rollback_to(&self, rtxn: &RoTxn<'env>) -> Result<Option<Height>, IndexError> {
        self.state
            .get(rtxn, ROLLBACK_KEY)
            .map_err(IndexError::Lmdb)?
            .map(Height::decode)
            .transpose()
            .map_err(IndexError::Codec)
    }

    /// Records a rollback in progress, or with `None`, that it is done.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn set_rollback_to(
        &self,
        wtxn: &mut RwTxn<'env>,
        height: Option<Height>,
    ) -> Result<(), IndexError> {
        match height {
            Some(height) => self.state.put(wtxn, ROLLBACK_KEY, &height.encode()),
            None => self.state.delete(wtxn, ROLLBACK_KEY).map(|_| ()),
        }
        .map_err(IndexError::Lmdb)
    }

    /// Records the address and value of an unspent coin.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        key: &UtxoKey,
        value: &UtxoValue,
    ) -> Result<(), IndexError> {
        self.coins
            .put(wtxn, &key.encode(), &value.encode())
            .map_err(IndexError::Lmdb)
    }

    /// Reads the address and value of an unspent coin, or `None` if the
    /// coin is unknown.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the stored bytes cannot
    /// be decoded.
    pub fn get(&self, rtxn: &RoTxn<'env>, key: &UtxoKey) -> Result<Option<UtxoValue>, IndexError> {
        let Some(bytes) = self
            .coins
            .get(rtxn, &key.encode())
            .map_err(IndexError::Lmdb)?
        else {
            return Ok(None);
        };

        UtxoValue::decode(bytes)
            .map(Some)
            .map_err(IndexError::Codec)
    }

    /// Every unspent coin, in key order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails. Each item is an error if
    /// its bytes cannot be read or decoded.
    pub fn coins<'txn>(
        &self,
        rtxn: &'txn RoTxn<'env>,
    ) -> Result<impl Iterator<Item = Result<(UtxoKey, UtxoValue), IndexError>> + 'txn, IndexError>
    {
        let iter = self.coins.iter(rtxn).map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key, value) = entry.map_err(IndexError::Lmdb)?;

            Ok((
                UtxoKey::decode(key).map_err(IndexError::Codec)?,
                UtxoValue::decode(value).map_err(IndexError::Codec)?,
            ))
        }))
    }

    /// Removes an outpoint once its output has been spent.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn remove(&self, wtxn: &mut RwTxn<'env>, key: &UtxoKey) -> Result<(), IndexError> {
        self.coins
            .delete(wtxn, &key.encode())
            .map(|_| ())
            .map_err(IndexError::Lmdb)
    }
}
