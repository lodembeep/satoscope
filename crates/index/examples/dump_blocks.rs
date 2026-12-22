//! Dumps every row of the `blocks` database: height, hash, header time and
//! first `addr_id`.
//!
//! Hashes are printed in the byte order block explorers use, the reverse of
//! the stored one.
//!
//! Usage: `cargo run -p index --example dump_blocks -- <path-to-lmdb-dir>`

use anyhow::Context;
use index::blocks::BlocksDb;

fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .context("usage: dump_blocks <path-to-lmdb-dir>")?;

    let env = index::open_env(&path).with_context(|| format!("opening {path}"))?;
    let blocks = BlocksDb::open(&env).context("opening the blocks database")?;

    let rtxn = env.read_txn().context("opening a read transaction")?;

    for entry in blocks.entries(&rtxn)? {
        let (key, value) = entry.context("decoding a stored record")?;
        println!(
            "{}: {} time={} first_addr_id={}",
            key.height.0,
            display_hash(&value.hash),
            value.header_time,
            value.first_addr_id.0,
        );
    }

    Ok(())
}

fn display_hash(hash: &[u8]) -> String {
    use std::fmt::Write as _;

    hash.iter().rev().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}
