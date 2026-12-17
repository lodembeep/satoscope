//! Dumps every (height, hash) pair in the `blocks` database.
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

    for entry in blocks.hashes(&rtxn)? {
        let (key, hash) = entry.context("decoding a stored record")?;
        println!("{}: {}", key.height.0, hex_encode(&hash));
    }

    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}
