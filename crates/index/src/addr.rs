//! The `addr` database: every transaction an address appears in.

use codec::primitives::{AddrHash, TxPos};
use codec::records::addr::{AddrKey, Side};
use codec::traits::{Decode, Encode};
use heed::types::Bytes;
use heed::{CommitOrAbort, Database, Env, RoTxn, RwTxn};

use crate::IndexError;

/// Name of the LMDB database holding address histories.
pub const DB_NAME: &str = "addr";

/// Typed handle to the `addr` database.
#[derive(Debug, Clone, Copy)]
pub struct AddrDb<'env>(Database<'env, Bytes, Bytes>);

impl<'env> AddrDb<'env> {
    /// Opens the `addr` database, creating it if it does not exist.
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

    /// Records that an address appears in a transaction.
    ///
    /// Recording the same appearance twice changes nothing.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB write fails.
    pub fn put(&self, wtxn: &mut RwTxn<'env>, key: &AddrKey) -> Result<(), IndexError> {
        self.0
            .put(wtxn, &key.encode(), &[])
            .map_err(IndexError::Lmdb)
    }

    /// Iterates every transaction an address appears in, in chain order.
    ///
    /// # Errors
    ///
    /// Returns an error if the LMDB read fails or a stored key cannot be
    /// decoded.
    pub fn history<'txn>(
        &self,
        rtxn: &'txn RoTxn<'env>,
        addr: AddrHash,
    ) -> Result<impl Iterator<Item = Result<(TxPos, Side), IndexError>> + use<'txn, 'env>, IndexError>
    {
        let iter = self
            .0
            .prefix_iter(rtxn, &addr.encode())
            .map_err(IndexError::Lmdb)?;

        Ok(iter.map(|entry| {
            let (key_bytes, _) = entry.map_err(IndexError::Lmdb)?;
            let key = AddrKey::decode(key_bytes).map_err(IndexError::Codec)?;

            Ok((key.tx, key.side))
        }))
    }
}
