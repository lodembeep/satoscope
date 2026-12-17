#![allow(unsafe_code)]

//! LMDB-backed database index.

/// Current on-disk database layout version.
///
/// Increment this whenever an incompatible storage layout change is introduced.
use heed::EnvOpenOptions;
use std::path::Path;

pub const LAYOUT_VERSION: u32 = 3;
const METADATA_DB: &str = "metadata";
const LAYOUT_VERSION_KEY: &[u8] = b"layout_version";
const TABLES_KEY: &[u8] = b"tables";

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

    /// An optional table was turned on, but the environment was built, or
    /// last opened, without it.
    TableNotBuilt(&'static str),
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LayoutVersionMismatch { expected, actual } => {
                write!(
                    f,
                    "database layout version mismatch: expected {expected}, found {actual}; rebuild required"
                )
            }
            Self::Lmdb(error) => write!(f, "LMDB error: {error}"),
            Self::Codec(error) => write!(f, "could not decode record: {error}"),
            Self::TableNotBuilt(table) => {
                write!(
                    f,
                    "table {table} was turned off earlier; rebuild to turn it on"
                )
            }
        }
    }
}

impl std::error::Error for IndexError {}

/// Maximum size of the memory-mapped database file.
///
/// LMDB reserves this address range up front but only maps pages lazily, so
/// on Linux this stays virtual and sparse rather than consuming disk space.
const MAP_SIZE: usize = 2 * 1024 * 1024 * 1024 * 1024; // 2 TiB

/// Number of named databases the environment holds: the metadata database
/// plus one database per record type.
const MAX_DBS: u32 = 9;

/// Which optional tables are on.
///
/// `blocks`, `tx` and `addr` are always on: they are the index. The others
/// only add to it. Turning one off saves its disk space and its share of the
/// sync. Turning it back on means rebuilding.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tables {
    /// `txid`: transaction hash to position, to search by transaction hash.
    pub txid: bool,

    /// `addr_dict` and `addr_rev`: full scripts, and a number for each.
    pub addr_ids: bool,

    /// `addr_out`: every coin of an address and where it was spent.
    pub addr_out: bool,

    /// `tx_edges`: inputs and outputs of a transaction, by `addr_id`.
    pub tx_edges: bool,
}

impl Tables {
    /// Every optional table on.
    pub const ALL: Self = Self {
        txid: true,
        addr_ids: true,
        addr_out: true,
        tx_edges: true,
    };

    /// Every optional table off.
    pub const NONE: Self = Self {
        txid: false,
        addr_ids: false,
        addr_out: false,
        tx_edges: false,
    };

    fn encode(self) -> [u8; 4] {
        [self.txid, self.addr_ids, self.addr_out, self.tx_edges].map(u8::from)
    }

    fn decode(bytes: &[u8]) -> Result<Self, IndexError> {
        let &[txid, addr_ids, addr_out, tx_edges] = bytes else {
            return Err(IndexError::Codec(codec::error::CodecError::InvalidLength {
                expected: 4,
                actual: bytes.len(),
            }));
        };

        Ok(Self {
            txid: txid != 0,
            addr_ids: addr_ids != 0,
            addr_out: addr_out != 0,
            tx_edges: tx_edges != 0,
        })
    }

    /// Name of the first table that is on here but off in `stored`.
    fn first_missing_from(self, stored: Self) -> Option<&'static str> {
        [
            ("txid", self.txid, stored.txid),
            ("addr_ids", self.addr_ids, stored.addr_ids),
            ("addr_out", self.addr_out, stored.addr_out),
            ("tx_edges", self.tx_edges, stored.tx_edges),
        ]
        .into_iter()
        .find_map(|(name, wanted, built)| (wanted && !built).then_some(name))
    }
}

/// Opens an LMDB environment with every table on.
///
/// See [`open_env_with`] to turn some of them off.
///
/// # Errors
///
/// Returns an error if LMDB operations fail, the stored version differs, or
/// some table was turned off earlier.
pub fn open_env(path: impl AsRef<Path>) -> Result<heed::Env, IndexError> {
    open_env_with(path, Tables::ALL)
}

/// Opens an LMDB environment and validates its layout version and tables.
///
/// A new environment receives the current layout version.
/// Existing environments with a different version are rejected.
///
/// # Errors
///
/// Returns an error if LMDB operations fail, the stored version differs, or
/// `tables` turns on a table this environment was not built with.
pub fn open_env_with(path: impl AsRef<Path>, tables: Tables) -> Result<heed::Env, IndexError> {
    let env = unsafe {
        EnvOpenOptions::new()
            .max_dbs(MAX_DBS)
            .map_size(MAP_SIZE)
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

    let stored = metadata
        .get(&wtxn, TABLES_KEY)
        .map_err(IndexError::Lmdb)?
        .map(Tables::decode)
        .transpose()?;

    // A table that was off has missing rows, so it cannot be turned back on.
    if let Some(missing) = stored.and_then(|stored| tables.first_missing_from(stored)) {
        return Err(IndexError::TableNotBuilt(missing));
    }

    metadata
        .put(&mut wtxn, TABLES_KEY, &tables.encode())
        .map_err(IndexError::Lmdb)?;

    wtxn.commit().map_err(IndexError::Lmdb)?;

    Ok(env)
}

/// The `addr` database: every transaction an address appears in.
pub mod addr;

/// The `tx` database: who is on each side of a transaction.
pub mod tx;
