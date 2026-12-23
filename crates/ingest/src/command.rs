//! What `index_chain` is asked to do, read from its arguments, and whether
//! the folders it is given are of the kind it is asked to write.
//!
//! With `engine` as the first argument it indexes into an engine folder;
//! anything else is the command of the LMDB index, as it always was.

use std::path::{Path, PathBuf};

use bitcoin::Network;

use crate::multi_fetch::DEFAULT_PEERS;

/// The word that picks the engine.
pub const ENGINE: &str = "engine";

/// Both forms of the command.
pub const USAGE: &str = "usage:
  index_chain [addr] [window] [main-db-dir] [utxo-db-dir] [network] [last-height] [memory-gb] [batch-txs] [peers]
  index_chain engine <addr> <window> <folder> <network> <last-height|tip> <memory-gb> [batch-txs] [peers]";

/// Why the arguments or a folder were refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CommandError {
    /// A required argument of the engine form is missing.
    #[error("the {0} is missing\n{USAGE}")]
    Missing(&'static str),

    /// An argument is not what it should be.
    #[error("invalid {what}: {arg}")]
    Invalid {
        /// What the argument is for.
        what: &'static str,
        /// What was entered.
        arg: String,
    },

    /// More arguments than the engine form takes.
    #[error("too many arguments: {0}\n{USAGE}")]
    TooMany(String),

    /// The first argument is close to `engine`, but not it.
    #[error("{0} is not a peer address: did you mean `engine`?\n{USAGE}")]
    LooksLikeEngine(String),

    /// A folder given for an LMDB index holds something else.
    #[error(
        "{} holds no LMDB index but other files, perhaps an engine folder: it was left as it is",
        .0.display()
    )]
    NotLmdbFolder(PathBuf),
}

/// The engine form's arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineArgs {
    /// `seeds`, or the address of a single peer.
    pub addr: String,
    /// Blocks asked of a single peer at once.
    pub window: usize,
    /// The engine's folder.
    pub folder: PathBuf,
    /// The chain.
    pub network: Network,
    /// The last height, or `None` for `tip`: follow the chain.
    pub last_height: Option<usize>,
    /// The memory limit, in GB.
    pub memory_gb: u64,
    /// The transactions per save entered, if any.
    pub batch_txs: Option<u64>,
    /// How many peers to download from at once, at least.
    pub peers: usize,
}

/// Whether `first`, the first argument, picks the engine.
///
/// # Errors
///
/// Returns [`CommandError::LooksLikeEngine`] for a word close to `engine`,
/// such as `Engine` or `engines`, which would otherwise be read as a peer
/// address.
pub fn is_engine(first: Option<&str>) -> Result<bool, CommandError> {
    let Some(first) = first else {
        return Ok(false);
    };
    if first == ENGINE {
        return Ok(true);
    }
    let lower = first.to_ascii_lowercase();
    if lower.trim_end_matches('s') == ENGINE {
        return Err(CommandError::LooksLikeEngine(first.to_owned()));
    }

    Ok(false)
}

fn number<T: std::str::FromStr>(arg: String, what: &'static str) -> Result<T, CommandError> {
    arg.parse().map_err(|_| CommandError::Invalid { what, arg })
}

/// Reads the engine form's arguments, those after `engine`.
///
/// # Errors
///
/// Returns an error naming the first required argument missing, or one
/// that is not what it should be.
pub fn engine_args(args: impl IntoIterator<Item = String>) -> Result<EngineArgs, CommandError> {
    let mut args = args.into_iter();
    let mut required = |what| args.next().ok_or(CommandError::Missing(what));

    let addr = required("peer address")?;
    let window = number(required("window")?, "window")?;
    let folder = PathBuf::from(required("folder")?);
    let network = number(required("network")?, "network")?;
    let last_height = match required("last height")? {
        tip if tip == "tip" => None,
        height => Some(number(height, "last height")?),
    };
    let memory_gb = number(required("memory in GB")?, "memory in GB")?;
    let batch_txs = args
        .next()
        .map(|arg| number(arg, "batch size"))
        .transpose()?;
    let peers = args
        .next()
        .map(|arg| number(arg, "number of peers"))
        .transpose()?
        .unwrap_or(DEFAULT_PEERS);
    if let Some(extra) = args.next() {
        return Err(CommandError::TooMany(extra));
    }

    Ok(EngineArgs {
        addr,
        window,
        folder,
        network,
        last_height,
        memory_gb,
        batch_txs,
        peers,
    })
}

/// Whether an LMDB index may be opened or made in `dir`: one that holds
/// `data.mdb` is opened as it always was, and one that is missing or empty
/// is made, a lone `lock.mdb` counting as empty. This only reads.
///
/// # Errors
///
/// Returns [`CommandError::NotLmdbFolder`] for anything else, such as an
/// engine folder or a file.
pub fn lmdb_folder(dir: &Path) -> Result<(), CommandError> {
    let refused = || CommandError::NotLmdbFolder(dir.to_path_buf());
    if dir.join("data.mdb").is_file() {
        return Ok(());
    }
    match std::fs::read_dir(dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(refused()),
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|_| refused())?;
                if entry.file_name() != "lock.mdb" {
                    return Err(refused());
                }
            }
            Ok(())
        }
    }
}
