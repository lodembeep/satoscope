//! The config file, `~/.config/satoscope/satoscope.toml`: the one place for
//! every setting. A command that finds none makes one with the defaults. A
//! file that is there is only ever read.

use std::fmt;
use std::io::{ErrorKind, Write as _};
use std::net::SocketAddr;
use std::ops::Range;
use std::path::{Path, PathBuf};

use bitcoin::Network;
use codec::coinjoin::{DEFAULT_COINJOIN_MIN, LEAST_COINJOIN_MIN};
use serde::Deserialize;
use serde::de::{self, Deserializer, Unexpected, Visitor};
use toml::Spanned;

use crate::command::QueryLimits;
use crate::memory::MIN_GB;
use crate::multi_fetch::DEFAULT_PEERS;

/// Where blocks come from, unless set: public peers.
pub const DEFAULT_ADDR: &str = "seeds";
/// Blocks asked of a single peer at once, unless set.
pub const DEFAULT_WINDOW: usize = 16;
/// The chain a sync follows, unless set.
pub const DEFAULT_NETWORK: Network = Network::Bitcoin;
/// The most hops `query` walks from an address, unless set.
pub const DEFAULT_QUERY_HOPS: u32 = 3;
/// The most coins `query` follows from one transaction, unless set.
pub const DEFAULT_QUERY_FAN_OUT: usize = 50;
/// The most transactions `query` reads of an address's history, unless set.
pub const DEFAULT_QUERY_TXS: usize = 100;
/// The most transactions of a whole walk of `query`, unless set.
pub const DEFAULT_QUERY_NODES: usize = 1_000;
/// `query` follows no coin of less than this, in satoshis, unless set.
pub const DEFAULT_QUERY_DUST: u64 = 546;
/// The rows of a list `query` prints without `--all`, unless set.
pub const DEFAULT_QUERY_ROWS: usize = 10;

/// The file's path as a message says it when there is no home folder.
pub const SHOWN_PATH: &str = "~/.config/satoscope/satoscope.toml";

/// Where the file is, under the home folder `home`. This is the one place
/// that names it.
#[must_use]
pub fn path(home: &Path) -> PathBuf {
    home.join(".config/satoscope/satoscope.toml")
}

/// What [`create`] did when there was no file. It displays as the line that
/// says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Created {
    /// The file was made.
    Made(PathBuf),
    /// It could not be made, so the run goes on with the defaults.
    Failed {
        /// The file.
        path: PathBuf,
        /// What the system said.
        error: String,
    },
}

impl fmt::Display for Created {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Made(path) => write!(out, "Made {} with the defaults", path.display()),
            Self::Failed { path, error } => write!(
                out,
                "Could not make {}: {error}. Going on with the defaults",
                path.display()
            ),
        }
    }
}

/// The text of a new file: every setting, with its default. A setting with no
/// default is left unset, with an example. So are those where writing the
/// default down would not be the same as leaving it out.
fn defaults() -> String {
    format!(
        r#"# Satoscope's settings. A typed option wins over this file.
# A line starting with # sets nothing.

# The index folder: a full path, or one starting with ~/. No default.
# folder = "~/satoscope-index"

# The memory limit, in GB. No default.
# memory_gb = 16

# The height a sync stops at, or "tip" to follow the chain. No default.
# last_height = 100000

# The chain: bitcoin, testnet, testnet4, signet or regtest. Left out, a sync
# takes {DEFAULT_NETWORK} and query takes an address of any chain.
# network = "{DEFAULT_NETWORK}"

# "{DEFAULT_ADDR}" for public peers, or a single peer's address, for debugging.
addr = "{DEFAULT_ADDR}"

# Blocks asked of a single peer at once.
window = {DEFAULT_WINDOW}

# How many peers to download from at once, at least.
peers = {DEFAULT_PEERS}

# The transactions per save. Left out, it comes from the memory limit.
# batch_txs = 500000

# Equal outputs that make a transaction a CoinJoin, for the address groups.
# Left out, an index keeps the number it has, or takes {DEFAULT_COINJOIN_MIN}.
# coinjoin_min = {DEFAULT_COINJOIN_MIN}

# The most hops query walks from an address.
query_hops = {DEFAULT_QUERY_HOPS}

# The most coins followed from one transaction.
query_fan_out = {DEFAULT_QUERY_FAN_OUT}

# The most transactions read of an address's history.
query_txs = {DEFAULT_QUERY_TXS}

# The most transactions of a whole walk.
query_nodes = {DEFAULT_QUERY_NODES}

# Coins of less than this, in satoshis, are not followed.
query_dust = {DEFAULT_QUERY_DUST}

# The rows of a list printed without --all.
query_rows = {DEFAULT_QUERY_ROWS}
"#
    )
}

/// Makes the file under the home folder `home` with the defaults, if there is
/// none. A file that is there is left as it is. Without a full home folder
/// there is no place for one.
///
/// Returns what to say: `None` when nothing was to be done.
#[must_use]
pub fn create(home: Option<&Path>) -> Option<Created> {
    let path = path(home.filter(|home| home.is_absolute())?);
    match write_new(&path, &defaults()) {
        Ok(()) => Some(Created::Made(path)),
        Err(_) if path.exists() => None,
        Err(error) => Some(Created::Failed {
            path,
            error: error.to_string(),
        }),
    }
}

/// Writes `text` to a file that is not there yet, and its folder. A file half
/// written is taken away again.
fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut file = std::fs::File::create_new(path)?;
    file.write_all(text.as_bytes()).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// Why the file was refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    /// The file is there and cannot be read.
    #[error("{}: {error}", path.display())]
    Unreadable {
        /// The file.
        path: PathBuf,
        /// What the system said.
        error: String,
    },

    /// Something in the file is not what it should be.
    #[error("{}, line {line} (`{text}`): {reason}", path.display())]
    Wrong {
        /// The file.
        path: PathBuf,
        /// The line, from 1.
        line: usize,
        /// What the line holds.
        text: String,
        /// What is wrong with it.
        reason: String,
    },
}

/// Where a run stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LastHeight {
    /// It follows the chain.
    Tip,
    /// At this height.
    At(usize),
}

impl<'de> Deserialize<'de> for LastHeight {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Height;

        impl Visitor<'_> for Height {
            type Value = LastHeight;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a height or \"tip\"")
            }

            fn visit_i64<E: de::Error>(self, height: i64) -> Result<LastHeight, E> {
                usize::try_from(height)
                    .map(LastHeight::At)
                    .map_err(|_| E::invalid_value(Unexpected::Signed(height), &self))
            }

            fn visit_u64<E: de::Error>(self, height: u64) -> Result<LastHeight, E> {
                usize::try_from(height)
                    .map(LastHeight::At)
                    .map_err(|_| E::invalid_value(Unexpected::Unsigned(height), &self))
            }

            fn visit_str<E: de::Error>(self, word: &str) -> Result<LastHeight, E> {
                if word == "tip" {
                    Ok(LastHeight::Tip)
                } else {
                    Err(E::invalid_value(Unexpected::Str(word), &self))
                }
            }
        }

        deserializer.deserialize_any(Height)
    }
}

/// What the file sets. Every setting may be left out.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `seeds`, or the address of a single peer.
    pub addr: Option<String>,
    /// Blocks asked of a single peer at once.
    pub window: Option<usize>,
    /// The engine's folder, a full path.
    pub folder: Option<PathBuf>,
    /// The chain.
    pub network: Option<Network>,
    /// Where a run stops.
    pub last_height: Option<LastHeight>,
    /// The memory limit, in GB.
    pub memory_gb: Option<u64>,
    /// The transactions per save.
    pub batch_txs: Option<u64>,
    /// How many peers to download from at once, at least.
    pub peers: Option<usize>,
    /// The `CoinJoin` limit of the groups.
    pub coinjoin_min: Option<u32>,
    /// The limits of `query`, written `query_hops` and so on.
    pub query: QueryLimits,
}

/// The file as written, each value with its place in it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    addr: Option<Spanned<String>>,
    window: Option<Spanned<usize>>,
    folder: Option<Spanned<String>>,
    network: Option<Spanned<String>>,
    last_height: Option<Spanned<LastHeight>>,
    memory_gb: Option<Spanned<u64>>,
    batch_txs: Option<Spanned<u64>>,
    peers: Option<Spanned<usize>>,
    coinjoin_min: Option<Spanned<u32>>,
    query_hops: Option<Spanned<u32>>,
    query_fan_out: Option<Spanned<usize>>,
    query_txs: Option<Spanned<usize>>,
    query_nodes: Option<Spanned<usize>>,
    query_dust: Option<Spanned<u64>>,
    query_rows: Option<Spanned<usize>>,
}

/// Reads the file under the home folder `home`. A file that is not there
/// sets nothing.
///
/// # Errors
///
/// Returns [`ConfigError::Unreadable`] for a file that cannot be read, and
/// [`ConfigError::Wrong`], with the line, for an unknown setting, a value of
/// the wrong type or one that no run could take.
pub fn read(home: &Path) -> Result<Settings, ConfigError> {
    let path = path(home);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        // Where a plain file stands in the path, there is no file either.
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(Settings::default());
        }
        Err(error) => {
            return Err(ConfigError::Unreadable {
                path,
                error: error.to_string(),
            });
        }
    };

    settings(&text, home).map_err(|(place, reason)| {
        let before = &text.as_bytes()[..place.start.min(text.len())];
        let line = before.split(|byte| *byte == b'\n').count();
        let written = text.lines().nth(line - 1).unwrap_or_default();
        ConfigError::Wrong {
            path,
            line,
            text: written.trim().to_string(),
            reason,
        }
    })
}

/// What is wrong, and where in the text.
type Wrong = (Range<usize>, String);

/// A value that `test` accepts, or what it says it must be.
fn checked<T>(
    value: Option<Spanned<T>>,
    test: impl FnOnce(&T) -> bool,
    must: impl FnOnce() -> String,
) -> Result<Option<T>, Wrong> {
    let Some(value) = value else {
        return Ok(None);
    };
    let place = value.span();
    let value = value.into_inner();
    if !test(&value) {
        return Err((place, must()));
    }

    Ok(Some(value))
}

fn settings(text: &str, home: &Path) -> Result<Settings, Wrong> {
    let written: Written = toml::from_str(text).map_err(|error| {
        (
            error.span().unwrap_or_default(),
            error.message().to_string(),
        )
    })?;

    let network = written
        .network
        .map(|name| {
            let place = name.span();
            name.into_inner().parse().map_err(|_| {
                let must = "network must be bitcoin, testnet, testnet4, signet or regtest";
                (place, must.to_string())
            })
        })
        .transpose()?;

    // `~/` is the home folder: no shell is here to say so. A relative path
    // would name another folder in each place a run starts from.
    let folder = written
        .folder
        .map(|folder| {
            let place = folder.span();
            let folder = folder.into_inner();
            let full = folder
                .strip_prefix("~/")
                .map_or_else(|| PathBuf::from(&folder), |rest| home.join(rest));
            if full.is_absolute() {
                Ok(full)
            } else {
                let must = "folder must be a full path, or start with ~/";
                Err((place, must.to_string()))
            }
        })
        .transpose()?;

    let at_least_one = |value: Option<Spanned<usize>>, name: &str| {
        checked(
            value,
            |value| *value > 0,
            || format!("{name} must be at least 1"),
        )
    };
    let query = QueryLimits {
        hops: written.query_hops.map(Spanned::into_inner),
        fan_out: at_least_one(written.query_fan_out, "query_fan_out")?,
        txs: at_least_one(written.query_txs, "query_txs")?,
        nodes: at_least_one(written.query_nodes, "query_nodes")?,
        dust: written.query_dust.map(Spanned::into_inner),
        rows: at_least_one(written.query_rows, "query_rows")?,
    };

    Ok(Settings {
        query,
        addr: checked(
            written.addr,
            |addr| addr == "seeds" || addr.parse::<SocketAddr>().is_ok(),
            || "addr must be \"seeds\" or an address such as 127.0.0.1:8333".to_string(),
        )?,
        window: checked(
            written.window,
            |window| *window > 0,
            || "window must be at least 1".to_string(),
        )?,
        folder,
        network,
        last_height: written.last_height.map(Spanned::into_inner),
        memory_gb: checked(
            written.memory_gb,
            |gb| *gb >= MIN_GB,
            || format!("memory_gb must be at least {MIN_GB}"),
        )?,
        batch_txs: checked(
            written.batch_txs,
            |txs| *txs > 0,
            || "batch_txs must be at least 1".to_string(),
        )?,
        peers: checked(
            written.peers,
            |peers| *peers > 0,
            || "peers must be at least 1".to_string(),
        )?,
        coinjoin_min: checked(
            written.coinjoin_min,
            |limit| *limit >= LEAST_COINJOIN_MIN,
            || format!("coinjoin_min must be at least {LEAST_COINJOIN_MIN}"),
        )?,
    })
}
