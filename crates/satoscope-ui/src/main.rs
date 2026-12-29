//! `satoscope-ui`: the map of the index in a window.

use clap::Parser;

/// The map of a Satoscope index, in a window.
#[derive(Parser)]
struct Cli {
    /// Print the version and exit.
    #[arg(short = 'V', long)]
    version: bool,
}

fn main() -> anyhow::Result<()> {
    if Cli::parse().version {
        println!("{}", ingest::version::LINE);
        return Ok(());
    }

    satoscope_ui::run()
}
