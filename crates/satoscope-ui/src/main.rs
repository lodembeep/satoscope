//! `satoscope-ui`: the sync and the map of its index in a window.

use std::path::{Path, PathBuf};

use clap::Parser;
use ingest::command::{CommandError, Typed, engine_args, view_args};
use ingest::config;
use ingest::memory::{self, Memory};
use satoscope_ui::syncer::Plan;
use satoscope_ui::{SETTINGS_NAME, Source};

/// Beside a sync, the window takes one part in this many of the memory
/// entered, and the sync the rest.
const WINDOW_PART: u64 = 4;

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
    /// The memory limit, in GB. Beside a sync the window takes a quarter of
    /// it, the sync the rest.
    #[arg(long, value_name = "GB")]
    memory: Option<String>,
}

fn home() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
    home.map(PathBuf::from)
}

/// Reads the settings. What is wrong with them is shown in the window.
fn source(typed: Typed) -> Source {
    let home = home();
    if let Some(created) = config::create(home.as_deref()) {
        eprintln!("{created}");
    }
    let settings = view_args(typed.clone(), home.as_deref())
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
        Ok((folder, memory_gb)) => {
            let sync = sync(typed, home.as_deref(), memory_gb);
            // With no sync to share with, the window has all of it.
            let part = if sync.is_ok() { WINDOW_PART } else { 1 };
            Source::Index {
                folder,
                ram_bytes: memory_gb * 1_000_000_000 / part,
                memory_gb,
                sync,
            }
        }
        Err(error) => Source::Missing(error.to_string()),
    }
}

/// The sync to run beside the map, or why the map is all there is.
fn sync(typed: Typed, home: Option<&Path>, memory_gb: u64) -> Result<Box<Plan>, String> {
    let share = memory_gb - memory_gb.div_ceil(WINDOW_PART);
    if share == 0 {
        return Err(
            "No sync: the memory entered must be at least 2 GB to share it with the window."
                .to_string(),
        );
    }
    let (args, from_file) = engine_args(typed, home).map_err(|error| match error {
        // The window has no option for it.
        CommandError::Missing {
            key: key @ "last_height",
            path,
            ..
        } => format!("Map only, no sync: set `{key}` in {path}"),
        error => format!("Map only, no sync: {error}"),
    })?;
    if let Some(from_file) = from_file {
        eprintln!("{from_file}");
    }

    Ok(Box::new(Plan {
        args,
        memory_gb: share,
    }))
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if cli.version {
        println!("{}", ingest::version::LINE);
        return Ok(());
    }

    // Beside the config file.
    let switches = home()
        .filter(|home| home.is_absolute())
        .map(|home| config::path(&home).with_file_name(SETTINGS_NAME));
    let source = source(Typed {
        folder: cli.folder,
        memory: cli.memory,
        ..Typed::default()
    });
    satoscope_ui::run(source, switches)
}
