//! Prints a SHA-256 of every table of an engine folder, or compares two
//! folders and names each table that differs with the first key that does
//! (#59, #30). The folders are opened for reading only, so nothing changes
//! and a running sync never waits. A folder that is not the engine's is
//! refused.
//!
//! The memory is the RAM limit, in GB of 10^9 bytes, entered for the
//! readers, which read a day of a table at a time. `compare` gives each of
//! its two half of it.
//!
//! Usage:
//! `cargo run --profile profiling -p ingest --example hash_store -- engine <engine-dir> <GB>`
//! `cargo run --profile profiling -p ingest --example hash_store -- compare <engine-dir> <engine-dir> <GB>`
//!
//! `compare` exits with 1 when the folders differ. Any command exits with 2
//! when it is refused or cannot read a folder.

use anyhow::{Context, bail};
use engine::Reader;
use ingest::store_digest::{Cut, State, TableDigest, all, compare, engine_state, hash_engine, hex};

const USAGE: &str = "usage: hash_store engine <engine-dir> <GB> | \
                     hash_store compare <engine-dir> <engine-dir> <GB>";

fn main() {
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(error) => {
            eprintln!("Error: {error:#}");
            std::process::exit(2);
        }
    }
}

/// Runs the command: `false` when the folders differ.
fn run() -> anyhow::Result<bool> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["engine", dir, gb] => {
            let mut reader = open_engine(dir, gigabytes(gb)?)?;
            let state = engine_state(&reader)?;
            print_state("engine", &state);
            print_tables(&hash_engine(&mut reader, &Cut::of(&state))?);
        }
        ["compare", first, second, gb] => {
            let bytes = gigabytes(gb)? / 2;
            let mut first = open_engine(first, bytes)?;
            let mut second = open_engine(second, bytes)?;
            print_state("first", &engine_state(&first)?);
            print_state("second", &engine_state(&second)?);
            let comparison = compare(&mut first, &mut second)?;
            print_tables(&comparison.tables);
            if comparison.differences.is_empty() {
                println!("The folders hold the same data.");
            } else {
                for difference in &comparison.differences {
                    println!(
                        "DIFFERS {}: {} rows {} in the first, {} rows {} in the second; first: {}",
                        difference.table,
                        difference.first.rows,
                        hex(&difference.first.hash),
                        difference.second.rows,
                        hex(&difference.second.hash),
                        difference.at
                    );
                }
                return Ok(false);
            }
        }
        _ => bail!(USAGE),
    }

    Ok(true)
}

fn gigabytes(text: &str) -> anyhow::Result<u64> {
    let gb: u64 = text
        .parse()
        .with_context(|| format!("{text} is not a number of GB"))?;
    gb.checked_mul(1_000_000_000)
        .filter(|&bytes| bytes > 0)
        .with_context(|| format!("{text} GB is not a memory limit"))
}

fn open_engine(dir: &str, bytes: u64) -> anyhow::Result<Reader> {
    Reader::open(dir, bytes).with_context(|| format!("{dir} is not an engine folder"))
}

fn print_state(label: &str, state: &State) {
    let height = state
        .tip
        .map_or_else(|| "no block".to_owned(), |tip| tip.0.to_string());
    let day = state
        .covered
        .map_or_else(|| "none".to_owned(), |day| day.0.to_string());
    let grouping = state.grouping.map_or_else(
        || "none".to_owned(),
        |grouping| {
            format!(
                "up to block {}, rule {}, CoinJoin limit {}",
                grouping.through.0, grouping.rule, grouping.coinjoin_min
            )
        },
    );
    println!("{label}: tip {height}, days counted up to {day}, groups {grouping}");
}

fn print_tables(tables: &[TableDigest]) {
    for table in tables {
        println!("{} {} rows {}", table.name, table.rows, hex(&table.hash));
    }
    println!("all of the {} tables {}", tables.len(), hex(&all(tables)));
}
