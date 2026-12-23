#![allow(unsafe_code)]

//! LMDB-backed database index.

/// Current on-disk database layout version.
///
/// Increment this whenever an incompatible storage layout change is introduced.
use heed::{EnvFlags, EnvOpenOptions};
use std::path::Path;

pub const LAYOUT_VERSION: u32 = 4;
const METADATA_DB: &str = "metadata";
const LAYOUT_VERSION_KEY: &[u8] = b"layout_version";

/// Errors encountered while opening the database.
#[derive(Debug)]
pub enum IndexError {
    /// The database was created with an incompatible layout version.
    LayoutVersionMismatch {
        /// Version expected by this application.
        expected: u32,
        /// Version stored in the database.
        actual: u32,
    },

    /// LMDB returned an error.
    Lmdb(heed::Error),

    /// A stored record's bytes could not be decoded.
    Codec(codec::error::CodecError),

    /// A count of a week, month or year does not fit in a u32.
    RollupOverflow {
        /// The address.
        addr_id: u32,
    },

    /// A count of a cluster's week, month or year does not fit in a u32.
    ClusterRollupOverflow {
        /// The cluster.
        cluster: u32,
    },

    /// A big transaction of `big_edge_txs` has no `links` row.
    MissingLinks {
        /// Height of its block.
        height: u32,
        /// Its position in the block.
        tx_index: u32,
    },

    /// A count of a link does not fit in a u32.
    EdgeOverflow {
        /// The input address.
        from: u32,
        /// The output address.
        to: u32,
    },
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LayoutVersionMismatch { expected, actual } => {
                write!(
                    f,
                    "this database has layout version {actual}, but this satoscope needs \
                     layout {expected}; it was left unchanged. There is no migration: sync \
                     again from block 0, with new index and UTXO map directories"
                )
            }
            Self::Lmdb(error) => write!(f, "LMDB error: {error}"),
            Self::Codec(error) => write!(f, "could not decode record: {error}"),
            Self::RollupOverflow { addr_id } => write!(
                f,
                "addr_id {addr_id} has more than 2^32 transactions in one bucket"
            ),
            Self::ClusterRollupOverflow { cluster } => write!(
                f,
                "cluster {cluster} has more than 2^32 transactions in one bucket"
            ),
            Self::MissingLinks { height, tx_index } => write!(
                f,
                "big transaction {tx_index} of block {height} has no links row"
            ),
            Self::EdgeOverflow { from, to } => write!(
                f,
                "addr_id {from} links to {to} in more than 2^32 transactions of one bucket"
            ),
        }
    }
}

impl std::error::Error for IndexError {}

/// Maximum size of the memory-mapped database file.
///
/// LMDB reserves this address range up front but only maps pages lazily, so
/// on Linux this stays virtual and sparse rather than consuming disk space.
const MAP_SIZE: usize = 2 * 1024 * 1024 * 1024 * 1024; // 2 TiB

/// Number of named databases the environment holds: the metadata database,
/// one database per record type, the undo records, the day rollups, the
/// address flags, the day edges, the big transactions and the three
/// cluster tables.
const MAX_DBS: u32 = 13;

/// Tables of the main environment once every part of the index has opened
/// its own.
pub const TABLES: u32 = MAX_DBS;

/// Opens an LMDB environment and validates its layout version.
///
/// A new environment receives the current layout version.
/// Existing environments with a different version are rejected.
///
/// # Errors
///
/// Returns an error if LMDB operations fail or the stored version differs.
pub fn open_env(path: impl AsRef<Path>) -> Result<heed::Env, IndexError> {
    let env = unsafe {
        EnvOpenOptions::new()
            .max_dbs(MAX_DBS)
            .map_size(MAP_SIZE)
            // Reads are random keys: reading ahead of them only loads pages
            // that nobody needs.
            .flags(EnvFlags::NO_READ_AHEAD)
            .open(path)
            .map_err(IndexError::Lmdb)?
    };

    let wtxn = env.write_txn().map_err(IndexError::Lmdb)?;

    let metadata = env
        .create_databases_and_commit(wtxn, |opener, wtxn| {
            let db = opener.create_database::<heed::types::Bytes, heed::types::Bytes>(
                wtxn,
                Some(METADATA_DB),
            )?;

            Ok(heed::CommitOrAbort::<_, ()>::Commit(db))
        })
        .map_err(IndexError::Lmdb)?
        .unwrap_commit();

    let mut wtxn = env.write_txn().map_err(IndexError::Lmdb)?;

    match metadata
        .get(&wtxn, LAYOUT_VERSION_KEY)
        .map_err(IndexError::Lmdb)?
    {
        Some(bytes) => {
            let actual = u32::from_be_bytes(bytes.try_into().map_err(|_| {
                IndexError::Lmdb(heed::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "invalid layout version metadata",
                )))
            })?);

            if actual != LAYOUT_VERSION {
                return Err(IndexError::LayoutVersionMismatch {
                    expected: LAYOUT_VERSION,
                    actual,
                });
            }
        }
        None => {
            metadata
                .put(&mut wtxn, LAYOUT_VERSION_KEY, &LAYOUT_VERSION.to_be_bytes())
                .map_err(IndexError::Lmdb)?;
        }
    }

    wtxn.commit().map_err(IndexError::Lmdb)?;

    Ok(env)
}

/// Opens an existing environment of either kind for reading only: it takes
/// no writer lock, so a running sync never waits for it, and changes
/// nothing. A folder with no environment in it is refused, where opening it
/// to write would make an empty one.
///
/// # Errors
///
/// Returns an error if the folder holds no environment or LMDB fails.
pub fn open_env_read_only(path: impl AsRef<Path>) -> Result<heed::Env, IndexError> {
    let path = path.as_ref();
    if !path.join("data.mdb").is_file() {
        return Err(IndexError::Lmdb(heed::Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no index in {}", path.display()),
        ))));
    }
    unsafe {
        EnvOpenOptions::new()
            .max_dbs(MAX_DBS)
            .map_size(MAP_SIZE)
            .flags(EnvFlags::READ_ONLY | EnvFlags::NO_READ_AHEAD)
            .open(path)
            .map_err(IndexError::Lmdb)
    }
}

/// The databases `names` of an environment opened with
/// [`open_env_read_only`], or of any other: it opens, creates and changes
/// nothing else. A missing one is an error.
///
/// # Errors
///
/// Returns an error if a database is missing or an LMDB operation fails.
pub fn existing<'env, const N: usize>(
    env: &'env heed::Env,
    names: [&str; N],
) -> Result<[heed::Database<'env, heed::types::Bytes, heed::types::Bytes>; N], IndexError> {
    let rtxn = env.read_txn().map_err(IndexError::Lmdb)?;
    let found = env
        .open_databases_and_commit(rtxn, |opener, rtxn| {
            let mut dbs = [None; N];
            for (db, name) in dbs.iter_mut().zip(names) {
                *db = opener
                    .open_database::<heed::types::Bytes, heed::types::Bytes>(rtxn, Some(name))?;
            }
            Ok(heed::CommitOrAbort::<_, ()>::Commit(dbs))
        })
        .map_err(IndexError::Lmdb)?
        .unwrap_commit();
    let mut dbs = Vec::with_capacity(N);
    for (db, name) in found.into_iter().zip(names) {
        dbs.push(db.ok_or_else(|| {
            IndexError::Lmdb(heed::Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("no {name} table"),
            )))
        })?);
    }
    Ok(dbs
        .try_into()
        .unwrap_or_else(|_| unreachable!("one per name")))
}

/// The `addr_dict` database: script hash maps to addr_id.
pub mod addr_dict;

/// The `blocks` database: block height to hash, time and first addr_id.
pub mod blocks;

/// A hash of every table of an environment.
pub mod digest;

/// The `addr_flags` database: the miner tag of each address a coinbase
/// pays.
pub mod flags;

/// The `addr_clusters` and `cluster_members` databases: addresses spent
/// together.
pub mod clusters;

/// The `day_edges` and `big_edge_txs` databases: the links between
/// addresses per day.
pub mod edges;

/// The `links` database: the addresses on each side of a transaction.
pub mod links;

/// The `threads` database: the transactions an address appears in.
pub mod threads;

/// The `day_rollups` database: per day and address, the transactions it
/// was an input and an output of.
pub mod rollups;

/// The undo records of the last blocks, kept next to the index.
pub mod undo;

/// The UTXO map, in its own LMDB environment.
pub mod utxo;

/// Write-back cache in front of the UTXO map.
pub mod utxo_cache;
