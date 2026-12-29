//! What `index_chain` and `query` are asked to do, read from its arguments and the config
//! file, and whether the folders it is given are of the kind it is asked to
//! write.
//!
//! It indexes into an engine folder. `regroup` as the first argument makes
//! the groups of one again. What is typed wins over the file, and the file
//! over the defaults.

use std::fmt;
use std::path::{Path, PathBuf};

use bitcoin::Network;

use crate::config::{self, ConfigError, LastHeight};
use crate::multi_fetch::DEFAULT_PEERS;

/// The word that makes the groups again.
pub const REGROUP: &str = "regroup";

/// Blocks asked of a single peer at once, when none is set.
const WINDOW: usize = 16;

/// Every form of the two commands.
pub const USAGE: &str = "usage:
  index_chain [addr] [window] [folder] [network] [last-height|tip] [memory-gb] [batch-txs] [peers]
  index_chain regroup [folder] [memory-gb]
  query <address|id> [folder] [memory-gb] [--all] [--details]
What is not typed is read from ~/.config/satoscope/satoscope.toml.";

/// Why the arguments or a folder were refused.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CommandError {
    /// A setting that has no default is neither typed nor in the file.
    #[error("the {what} is missing: type it, or set `{key}` in {path}\n{USAGE}")]
    Missing {
        /// What is missing.
        what: &'static str,
        /// Its name in the file.
        key: &'static str,
        /// The file.
        path: String,
    },

    /// The config file was refused.
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// The folder to group holds no index of the engine.
    #[error("{} is no engine folder: there is no index in it", .0.display())]
    NoEngineFolder(PathBuf),

    /// An argument is not what it should be.
    #[error("invalid {what}: {arg}")]
    Invalid {
        /// What the argument is for.
        what: &'static str,
        /// What was entered.
        arg: String,
    },

    /// `query` was not told which address.
    #[error("the address is missing\n{USAGE}")]
    NoAddress,

    /// An option that `query` does not have.
    #[error("unknown option: {0}\n{USAGE}")]
    UnknownOption(String),

    /// More arguments than the form takes.
    #[error("too many arguments: {0}\n{USAGE}")]
    TooMany(String),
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
    /// The `CoinJoin` limit the file asks for, if it does.
    pub coinjoin_min: Option<u32>,
}

/// What `regroup` needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Regroup {
    /// The engine's folder.
    pub folder: PathBuf,
    /// The memory limit, in GB.
    pub memory_gb: u64,
    /// The `CoinJoin` limit the file asks for, if it does.
    pub coinjoin_min: Option<u32>,
}

/// What `query` needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryArgs {
    /// The address as typed, or its id in the index.
    pub address: String,
    /// The engine's folder.
    pub folder: PathBuf,
    /// The memory limit, in GB.
    pub memory_gb: u64,
    /// The chain the file names, if it does.
    pub network: Option<Network>,
    /// Whether to print every row.
    pub all: bool,
    /// Whether to fetch what the index does not hold.
    pub details: bool,
    /// The limits the file sets.
    pub limits: QueryLimits,
}

/// How far `query` walks and how much it prints, as the file sets it. What is
/// `None` takes its default.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct QueryLimits {
    /// The most hops from the address.
    pub hops: Option<u32>,
    /// The most coins followed from one transaction.
    pub fan_out: Option<usize>,
    /// The most transactions read of the address's history.
    pub txs: Option<usize>,
    /// The most transactions of a whole walk.
    pub nodes: Option<usize>,
    /// A coin of less than this, in satoshis, is not followed.
    pub dust: Option<u64>,
    /// The rows of a list printed without `--all`.
    pub rows: Option<usize>,
}

/// What was taken from the config file. It displays as the line that says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FromFile {
    /// The file.
    pub path: PathBuf,
    /// The settings taken, in the order of the file's documentation.
    pub names: Vec<&'static str>,
}

impl fmt::Display for FromFile {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "From {}: {}",
            self.path.display(),
            self.names.join(", ")
        )
    }
}

/// One form of the command, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Indexes into an engine folder.
    Engine(EngineArgs, Option<FromFile>),
    /// Makes the groups of an engine folder again.
    Regroup(Regroup, Option<FromFile>),
}

fn number<T: std::str::FromStr>(arg: String, what: &'static str) -> Result<T, CommandError> {
    arg.parse().map_err(|_| CommandError::Invalid { what, arg })
}

/// The config file under one home folder, and what has been taken from it.
struct File {
    settings: config::Settings,
    path: Option<PathBuf>,
    home: Option<PathBuf>,
    taken: Vec<&'static str>,
}

impl File {
    fn read(home: Option<&Path>) -> Result<Self, CommandError> {
        // Without a full home folder there is no place for the file.
        let home = home.filter(|home| home.is_absolute());
        Ok(Self {
            settings: home.map(config::read).transpose()?.unwrap_or_default(),
            path: home.map(config::path),
            home: home.map(Path::to_path_buf),
            taken: Vec::new(),
        })
    }

    /// The typed argument, read by `read`, or the file's value, which is then
    /// noted as taken.
    fn or<T>(
        &mut self,
        typed: Option<String>,
        read: impl FnOnce(String) -> Result<T, CommandError>,
        written: Option<T>,
        key: &'static str,
    ) -> Result<Option<T>, CommandError> {
        if let Some(typed) = typed {
            return read(typed).map(Some);
        }
        if written.is_some() {
            self.taken.push(key);
        }

        Ok(written)
    }

    fn missing(&self, what: &'static str, key: &'static str) -> CommandError {
        CommandError::Missing {
            what,
            key,
            path: self.path.as_ref().map_or_else(
                || config::SHOWN_PATH.to_string(),
                |path| path.display().to_string(),
            ),
        }
    }

    fn folder(&mut self, typed: Option<String>) -> Result<PathBuf, CommandError> {
        let written = self.settings.folder.clone();
        // A Linux shell turns `~/` into the home folder before it gets here.
        // PowerShell and cmd leave it to the program.
        let home = self.home.clone().filter(|_| cfg!(windows));
        let read = |arg: String| {
            let rest = arg.strip_prefix("~/").or_else(|| arg.strip_prefix("~\\"));
            Ok(home
                .zip(rest)
                .map_or_else(|| PathBuf::from(&arg), |(home, rest)| home.join(rest)))
        };
        self.or(typed, read, written, "folder")?
            .ok_or_else(|| self.missing("folder", "folder"))
    }

    fn memory_gb(&mut self, typed: Option<String>) -> Result<u64, CommandError> {
        let written = self.settings.memory_gb;
        self.or(
            typed,
            |arg| number(arg, "memory in GB"),
            written,
            "memory_gb",
        )?
        .ok_or_else(|| self.missing("memory in GB", "memory_gb"))
    }

    fn coinjoin_min(&mut self) -> Option<u32> {
        let limit = self.settings.coinjoin_min;
        if limit.is_some() {
            self.taken.push("coinjoin_min");
        }

        limit
    }

    fn query_limits(&mut self) -> QueryLimits {
        let limits = self.settings.query;
        let set = [
            ("query_hops", limits.hops.is_some()),
            ("query_fan_out", limits.fan_out.is_some()),
            ("query_txs", limits.txs.is_some()),
            ("query_nodes", limits.nodes.is_some()),
            ("query_dust", limits.dust.is_some()),
            ("query_rows", limits.rows.is_some()),
        ];
        self.taken
            .extend(set.iter().filter(|(_, set)| *set).map(|(name, _)| name));

        limits
    }

    fn told(self) -> Option<FromFile> {
        let names = self.taken;
        self.path
            .filter(|_| !names.is_empty())
            .map(|path| FromFile { path, names })
    }
}

/// Reads the whole command, the arguments after the program's name, with the
/// config file under `home`. Nothing is made.
///
/// # Errors
///
/// As [`engine_args`] and [`regroup_args`].
pub fn read(
    args: impl IntoIterator<Item = String>,
    home: Option<&Path>,
) -> Result<Command, CommandError> {
    let mut args = args.into_iter().peekable();
    if args.peek().is_some_and(|first| first == REGROUP) {
        let (regroup, from_file) = regroup_args(args.skip(1), home)?;
        return Ok(Command::Regroup(regroup, from_file));
    }
    let (engine, from_file) = engine_args(args, home)?;

    Ok(Command::Engine(engine, from_file))
}

/// Reads the engine form's arguments, and takes what is not typed from the
/// file under `home`.
///
/// # Errors
///
/// Returns an error for a wrong file, a setting with no default that is in
/// neither place, or a typed argument that is not what it should be.
pub fn engine_args(
    args: impl IntoIterator<Item = String>,
    home: Option<&Path>,
) -> Result<(EngineArgs, Option<FromFile>), CommandError> {
    let mut file = File::read(home)?;
    let mut args = args.into_iter();

    let written = file.settings.addr.clone();
    let addr = file
        .or(args.next(), Ok, written, "addr")?
        .unwrap_or_else(|| "seeds".to_string());
    let written = file.settings.window;
    let window = file
        .or(args.next(), |arg| number(arg, "window"), written, "window")?
        .unwrap_or(WINDOW);
    let folder = file.folder(args.next())?;
    let written = file.settings.network;
    let network = file
        .or(
            args.next(),
            |arg| number(arg, "network"),
            written,
            "network",
        )?
        .ok_or_else(|| file.missing("network", "network"))?;
    let written = file.settings.last_height;
    let height = |arg: String| {
        if arg == "tip" {
            Ok(LastHeight::Tip)
        } else {
            number(arg, "last height").map(LastHeight::At)
        }
    };
    let last_height = match file
        .or(args.next(), height, written, "last_height")?
        .ok_or_else(|| file.missing("last height", "last_height"))?
    {
        LastHeight::Tip => None,
        LastHeight::At(height) => Some(height),
    };
    let memory_gb = file.memory_gb(args.next())?;
    let written = file.settings.batch_txs;
    let batch_txs = file.or(
        args.next(),
        |arg| number(arg, "batch size"),
        written,
        "batch_txs",
    )?;
    let written = file.settings.peers;
    let peers = file
        .or(
            args.next(),
            |arg| number(arg, "number of peers"),
            written,
            "peers",
        )?
        .unwrap_or(DEFAULT_PEERS);
    if let Some(extra) = args.next() {
        return Err(CommandError::TooMany(extra));
    }
    let coinjoin_min = file.coinjoin_min();

    let engine = EngineArgs {
        addr,
        window,
        folder,
        network,
        last_height,
        memory_gb,
        batch_txs,
        peers,
        coinjoin_min,
    };

    Ok((engine, file.told()))
}

/// Reads the arguments after `regroup`. It makes no folder.
///
/// # Errors
///
/// As [`engine_args`], and [`CommandError::NoEngineFolder`] for a folder that
/// holds no index of the engine.
pub fn regroup_args(
    args: impl IntoIterator<Item = String>,
    home: Option<&Path>,
) -> Result<(Regroup, Option<FromFile>), CommandError> {
    let mut file = File::read(home)?;
    let mut args = args.into_iter();
    let folder = file.folder(args.next())?;
    let memory_gb = file.memory_gb(args.next())?;
    if let Some(extra) = args.next() {
        return Err(CommandError::TooMany(extra));
    }
    if !engine::is_engine_folder(&folder) {
        return Err(CommandError::NoEngineFolder(folder));
    }
    let coinjoin_min = file.coinjoin_min();

    let regroup = Regroup {
        folder,
        memory_gb,
        coinjoin_min,
    };

    Ok((regroup, file.told()))
}

/// Reads the arguments of `query`. The options can be anywhere. It makes no
/// folder.
///
/// # Errors
///
/// As [`regroup_args`], and [`CommandError::NoAddress`] or
/// [`CommandError::UnknownOption`].
pub fn query_args(
    args: impl IntoIterator<Item = String>,
    home: Option<&Path>,
) -> Result<(QueryArgs, Option<FromFile>), CommandError> {
    let (options, typed): (Vec<_>, Vec<_>) =
        args.into_iter().partition(|arg| arg.starts_with("--"));
    let (mut all, mut details) = (false, false);
    for option in options {
        match option.as_str() {
            "--all" => all = true,
            "--details" => details = true,
            _ => return Err(CommandError::UnknownOption(option)),
        }
    }

    let mut args = typed.into_iter();
    let address = args.next().ok_or(CommandError::NoAddress)?;
    let mut file = File::read(home)?;
    let folder = file.folder(args.next())?;
    let memory_gb = file.memory_gb(args.next())?;
    if let Some(extra) = args.next() {
        return Err(CommandError::TooMany(extra));
    }
    if !engine::is_engine_folder(&folder) {
        return Err(CommandError::NoEngineFolder(folder));
    }
    let network = file.settings.network;
    if network.is_some() {
        file.taken.push("network");
    }
    let limits = file.query_limits();

    let query = QueryArgs {
        address,
        folder,
        memory_gb,
        network,
        all,
        details,
        limits,
    };

    Ok((query, file.told()))
}
