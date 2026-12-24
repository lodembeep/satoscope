//! Prints a SHA-256 of every table of an index, of both environments, and
//! one over all of them, to tell whether two indexes hold the same bytes.
//! It opens both environments for reading only, so it changes nothing and
//! a running sync never waits for it, and it refuses a folder with no
//! index. The index must be of this version of satoscope, with every table
//! made: a finished run of `index_chain`.
//!
//! Usage: `cargo run --profile profiling -p index --example hash_index -- <main-db-dir> <utxo-db-dir>`

use anyhow::{Context, ensure};
use index::digest::{self, TableDigest};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: hash_index <main-db-dir> <utxo-db-dir>";
    let main_dir = args.next().context(usage)?;
    let utxo_dir = args.next().context(usage)?;

    let main =
        index::open_env_read_only(&main_dir).with_context(|| format!("opening {main_dir}"))?;
    let utxo =
        index::open_env_read_only(&utxo_dir).with_context(|| format!("opening {utxo_dir}"))?;

    let mut every = Vec::new();
    for (label, env, wanted) in [
        ("main", &main, index::TABLES),
        ("utxo", &utxo, index::utxo::TABLES),
    ] {
        let tables = digest::tables(env).with_context(|| format!("reading {label}"))?;
        ensure!(
            tables.len() == wanted as usize,
            "{label} has {} tables, {wanted} expected: is it a finished index of this version?",
            tables.len()
        );
        for table in &tables {
            print_table(label, table);
        }
        every.extend(tables);
    }
    println!("all {}", hex(&digest::all(&every)));
    Ok(())
}

fn print_table(label: &str, table: &TableDigest) {
    println!(
        "{label} {} {} rows {}",
        table.name,
        table.rows,
        hex(&table.hash)
    );
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}
