//! Prints a SHA-256 of every table of an LMDB index or an engine folder,
//! hashed alike, or compares the two and names each table that differs
//! with the first key that does (#59). Both are opened for reading only, so
//! nothing changes and a running sync never waits. A folder of the wrong
//! kind is refused.
//!
//! The memory is the RAM limit, in GB of 10^9 bytes, entered for the
//! engine's reader, which reads a day of a table at a time.
//!
//! Usage:
//! `cargo run --profile profiling -p ingest --example hash_store -- lmdb <main-db-dir> <utxo-db-dir> <GB>`
//! `cargo run --profile profiling -p ingest --example hash_store -- engine <engine-dir> <GB>`
//! `cargo run --profile profiling -p ingest --example hash_store -- compare <main-db-dir> <utxo-db-dir> <engine-dir> <GB>`
//!
//! `compare` exits with 1 when the stores differ. Any command exits with 2
//! when it is refused or cannot read a store.

use anyhow::{Context, bail};
use engine::Reader;
use index::digest::{self, TableDigest};
use ingest::store_digest::{
    Cut, LMDB_TABLES, Lmdb, State, compare, engine_state, hash_engine, hash_lmdb, hex,
};

const USAGE: &str = "usage: hash_store lmdb <main-db-dir> <utxo-db-dir> <GB> | \
                     hash_store engine <engine-dir> <GB> | \
                     hash_store compare <main-db-dir> <utxo-db-dir> <engine-dir> <GB>";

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

/// Runs the command: `false` when the stores differ.
fn run() -> anyhow::Result<bool> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["lmdb", main, utxo, gb] => {
            let _ = gigabytes(gb)?;
            let (main, utxo) = open_lmdb(main, utxo)?;
            let lmdb = Lmdb {
                main: &main,
                utxo: &utxo,
            };
            let state = lmdb.state()?;
            print_state("lmdb", &state);
            print_tables(&hash_lmdb(&lmdb, &Cut::of(&state))?);
        }
        ["engine", dir, gb] => {
            let mut reader = open_engine(dir, gigabytes(gb)?)?;
            let state = engine_state(&reader)?;
            print_state("engine", &state);
            print_tables(&hash_engine(&mut reader, &Cut::of(&state))?);
        }
        ["compare", main, utxo, dir, gb] => {
            let mut reader = open_engine(dir, gigabytes(gb)?)?;
            let (main, utxo) = open_lmdb(main, utxo)?;
            let lmdb = Lmdb {
                main: &main,
                utxo: &utxo,
            };
            print_state("lmdb", &lmdb.state()?);
            print_state("engine", &engine_state(&reader)?);
            for (env, table, what) in LMDB_TABLES {
                println!("{env} {table}: {what}");
            }
            let comparison = compare(&lmdb, &mut reader)?;
            print_tables(&comparison.tables);
            if comparison.differences.is_empty() {
                println!("The stores hold the same data.");
            } else {
                for difference in &comparison.differences {
                    println!(
                        "DIFFERS {}: {} rows {} in LMDB, {} rows {} in the engine; first: {}",
                        difference.table,
                        difference.lmdb.rows,
                        hex(&difference.lmdb.hash),
                        difference.engine.rows,
                        hex(&difference.engine.hash),
                        difference.first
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

fn open_lmdb(main: &str, utxo: &str) -> anyhow::Result<(heed::Env, heed::Env)> {
    let main_env =
        index::open_env_read_only(main).with_context(|| format!("{main} is not an LMDB index"))?;
    let utxo_env = index::open_env_read_only(utxo)
        .with_context(|| format!("{utxo} is not an LMDB coin map"))?;
    Ok((main_env, utxo_env))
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
    println!(
        "all of the {} compared tables (not the LMDB index's whole) {}",
        tables.len(),
        hex(&digest::all(tables))
    );
}
