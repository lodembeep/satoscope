//! The `satoscope` program: indexes the chain from public peers and answers
//! questions about it.
//!
//! Every option can also be set in `~/.config/satoscope/satoscope.toml`. A
//! command that finds no file makes one with the defaults; a file that is
//! there is only ever read. What is typed wins over the file, and the file
//! over the default.

mod progress;
mod query;
mod regroup;
mod sync;

use std::path::PathBuf;

use clap::{Args, CommandFactory, Parser, Subcommand};
use ingest::command::Typed;

/// Indexes the Bitcoin chain from public peers and answers questions about it.
///
/// Options that are not typed are read from
/// `~/.config/satoscope/satoscope.toml`.
#[derive(Parser)]
#[command(name = "satoscope", disable_version_flag = true)]
struct Cli {
    /// Print the version and the commit it was built from.
    #[arg(long)]
    version: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Index the chain from public peers, or resume. Ctrl+C (or `kill` on Linux) saves and exits.
    Sync(SyncArgs),
    /// Make the address groups again from what is saved.
    Regroup(IndexArgs),
    /// Show what the index knows about an address.
    Query(QueryArgs),
}

/// Where the index is and how much memory to use.
#[derive(Args)]
struct IndexArgs {
    /// The index folder.
    #[arg(long)]
    folder: Option<String>,
    /// The memory limit, in GB.
    #[arg(long, value_name = "GB")]
    memory: Option<String>,
}

#[derive(Args)]
struct SyncArgs {
    #[command(flatten)]
    index: IndexArgs,
    /// The chain. [default: bitcoin]
    #[arg(long)]
    network: Option<String>,
    /// The height to stop at, or `tip` to follow the chain.
    #[arg(long, value_name = "HEIGHT|tip")]
    last_height: Option<String>,
    /// A single peer to download from, for debugging. [default: seeds]
    #[arg(long)]
    addr: Option<String>,
    /// Blocks asked of a single peer at once. [default: 16]
    #[arg(long, value_name = "BLOCKS")]
    window: Option<String>,
    /// How many peers to download from at once, at least. [default: 100]
    #[arg(long)]
    peers: Option<String>,
    /// The transactions per save. [default: from the memory]
    #[arg(long, value_name = "TXS")]
    batch_txs: Option<String>,
}

#[derive(Args)]
struct QueryArgs {
    /// The address, or its id in the index.
    #[arg(value_name = "ADDRESS|ID")]
    address: String,
    #[command(flatten)]
    index: IndexArgs,
    /// Print every row, not only the first and last ones.
    #[arg(long)]
    all: bool,
    /// Fetch the addresses and txids of the rows from public peers, which
    /// then know which blocks were asked for.
    #[arg(long)]
    details: bool,
}

impl IndexArgs {
    fn typed(self) -> Typed {
        Typed {
            folder: self.folder,
            memory: self.memory,
            ..Typed::default()
        }
    }
}

impl SyncArgs {
    fn typed(self) -> Typed {
        Typed {
            network: self.network,
            last_height: self.last_height,
            addr: self.addr,
            window: self.window,
            peers: self.peers,
            batch_txs: self.batch_txs,
            ..self.index.typed()
        }
    }
}

/// The home folder, which the config file is under.
fn home() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });

    home.map(PathBuf::from)
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if cli.version {
        println!("{}", ingest::version::LINE);
        return Ok(());
    }

    match cli.command {
        Some(Command::Sync(args)) => sync::run(args.typed()),
        Some(Command::Regroup(args)) => regroup::run(args.typed()),
        Some(Command::Query(args)) => {
            query::run(args.address, args.index.typed(), args.all, args.details)
        }
        None => {
            Cli::command().print_help()?;
            Ok(())
        }
    }
}
