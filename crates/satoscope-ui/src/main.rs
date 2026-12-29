//! `satoscope-ui`: the map of the index in a window.

use std::path::PathBuf;

use clap::Parser;
use ingest::command::{Typed, view_args};
use ingest::config;
use ingest::memory::{self, Memory};
use satoscope_ui::Source;

/// The map of a Satoscope index, in a window. What is not typed comes from the
/// config file.
#[derive(Parser)]
struct Cli {
    /// Print the version and exit.
    #[arg(short = 'V', long)]
    version: bool,
    /// The index folder.
    #[arg(long)]
    folder: Option<String>,
    /// The memory limit, in GB. The window takes a quarter of it.
    #[arg(long, value_name = "GB")]
    memory: Option<String>,
}

/// Reads the settings. What is wrong with them is shown in the window.
fn source(typed: Typed) -> Source {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    let home = home.map(PathBuf::from);
    if let Some(created) = config::create(home.as_deref()) {
        eprintln!("{created}");
    }
    let settings = view_args(typed, home.as_deref())
        .map_err(anyhow::Error::from)
        .and_then(|(folder, memory_gb, from_file)| {
            if let Some(from_file) = from_file {
                eprintln!("{from_file}");
            }
            // Refuses a limit the machine does not have, as a sync does.
            Memory::new(memory_gb, memory::machine(), None)?;
            Ok((folder, memory_gb))
        });

    match settings {
        Ok((folder, memory_gb)) => Source::Index {
            folder,
            ram_bytes: memory_gb * 1_000_000_000 / 4,
        },
        Err(error) => Source::Missing(error.to_string()),
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if cli.version {
        println!("{}", ingest::version::LINE);
        return Ok(());
    }

    satoscope_ui::run(source(Typed {
        folder: cli.folder,
        memory: cli.memory,
        ..Typed::default()
    }))
}
