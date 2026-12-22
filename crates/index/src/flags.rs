//! The `addr_flags` database: a byte of flags per tagged address, keyed by
//! its `addr_id`. An address with no row has no flags.
//!
//! The only bit is [`AddrFlags::MINER`], set for every address that a
//! coinbase pays. It is written with the day rollups, so it follows their
//! mark. A put replaces the byte: once a second bit exists, a write must
//! read the old byte and add its bit to it.

use codec::primitives::AddrId;
use codec::records::flags::AddrFlags;
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;
use crate::rollups::{MARK_KEY, METADATA_DB};

pub const DB_NAME: &str = "addr_flags";

/// Whether the index has day rollups but no miner tags, so it was made
/// before the tags existed. Only reads: it changes nothing.
///
/// # Errors
///
/// Returns an error if an LMDB read fails.
pub fn missing(env: &Env) -> Result<bool, IndexError> {
    let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;

    // Nothing is opened for later: the answer comes back as the abort.
    let answer = env
        .open_databases_and_commit(rtxn, |opener, rtxn| {
            let Some(metadata) = opener.open_database::<Bytes, Bytes>(rtxn, Some(METADATA_DB))?
            else {
                return Ok(CommitOrAbort::<(), _>::Abort(false));
            };
            if metadata.get(rtxn, MARK_KEY)?.is_none() {
                return Ok(CommitOrAbort::Abort(false));
            }
            let missing = match opener.open_database::<Bytes, Bytes>(rtxn, Some(DB_NAME))? {
                Some(flags) => flags.is_empty(rtxn)?,
                None => true,
            };

            Ok::<_, heed::Error>(CommitOrAbort::Abort(missing))
        })
        .map_err(IndexError::Lmdb)?;

    Ok(match answer {
        CommitOrAbort::Abort(missing) => missing,
        CommitOrAbort::Commit(()) => false,
    })
}

/// Typed handle to the address flags.
#[derive(Debug, Clone, Copy)]
pub struct FlagsDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> FlagsDb<'env> {
    /// Opens the database, creating it if it does not exist.
    ///
    /// # Errors
    ///
    /// Returns an error if an LMDB operation fails.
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

    /// Sets the flags of an address, replacing the ones it had.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(
        &self,
        wtxn: &mut RwTxn<'env>,
        addr_id: AddrId,
        flags: AddrFlags,
    ) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &addr_id.encode(), &flags.encode())
            .map_err(IndexError::Lmdb)
    }

    /// The flags of an address, empty if it has none.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the row cannot be
    /// decoded.
    pub fn get(&self, txn: &RoTxn<'env>, addr_id: AddrId) -> Result<AddrFlags, IndexError> {
        self.0
            .get(txn, &addr_id.encode())
            .map_err(IndexError::Lmdb)?
            .map_or(Ok(AddrFlags::default()), AddrFlags::decode)
            .map_err(IndexError::Codec)
    }

    /// Whether a coinbase paid the address.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or the row cannot be
    /// decoded.
    pub fn is_miner(&self, txn: &RoTxn<'env>, addr_id: AddrId) -> Result<bool, IndexError> {
        Ok(self.get(txn, addr_id)?.contains(AddrFlags::MINER))
    }

    /// Whether no address has flags.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails.
    pub fn is_empty(&self, txn: &RoTxn<'env>) -> Result<bool, IndexError> {
        self.0.is_empty(txn).map_err(IndexError::Lmdb)
    }

    /// Every address with flags, in `addr_id` order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails. Each item is an error if
    /// its row cannot be read or decoded.
    pub fn entries<'txn>(
        &self,
        rtxn: &'txn RoTxn<'env>,
    ) -> Result<impl Iterator<Item = Result<(AddrId, AddrFlags), IndexError>> + 'txn, IndexError>
    {
        let iter = self.0.iter(rtxn).map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key, value) = entry.map_err(IndexError::Lmdb)?;

            Ok((
                AddrId::decode(key).map_err(IndexError::Codec)?,
                AddrFlags::decode(value).map_err(IndexError::Codec)?,
            ))
        }))
    }
}
