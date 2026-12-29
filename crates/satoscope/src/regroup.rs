//! `satoscope regroup`: makes the address groups again from what is saved,
//! with the file's `CoinJoin` limit, with no peer and no new block.

use anyhow::Context;
use ingest::command::{Typed, regroup_args};
use ingest::config;
use ingest::follow::regroup_engine;
use ingest::memory::{self, Memory};

/// Runs `regroup` with the options typed.
///
/// # Errors
///
/// Returns an error if the options or the config file are wrong, or the
/// folder cannot be grouped.
pub fn run(typed: Typed) -> anyhow::Result<()> {
    let home = crate::home();
    if let Some(created) = config::create(home.as_deref()) {
        eprintln!("{created}");
    }
    let (args, from_file) = regroup_args(typed, home.as_deref())?;
    if let Some(from_file) = from_file {
        eprintln!("{from_file}");
    }
    let memory = Memory::new(args.memory_gb, memory::machine(), None)?;
    let grouped = regroup_engine(&args.folder, &memory, args.coinjoin_min)
        .context("grouping the clusters")?;
    crate::sync::tell_grouped(grouped);

    Ok(())
}
