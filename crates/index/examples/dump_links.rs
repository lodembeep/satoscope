//! Dumps every row of the `links` database: the `addr_id`s on each side of
//! each transaction.
//!
//! Usage: `cargo run -p index --example dump_links -- <path-to-lmdb-dir>`

use anyhow::Context;
use codec::primitives::AddrId;
use index::links::LinksDb;

fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .context("usage: dump_links <path-to-lmdb-dir>")?;

    let env = index::open_env(&path).with_context(|| format!("opening {path}"))?;
    let links = LinksDb::open(&env).context("opening the links database")?;

    let rtxn = env.read_txn().context("opening a read transaction")?;

    for entry in links.entries(&rtxn)? {
        let (key, value) = entry.context("decoding a stored record")?;

        println!(
            "height {} tx_index {}: inputs=[{}] outputs=[{}]",
            key.height.0,
            key.tx_index.0,
            join(&value.inputs),
            join(&value.outputs),
        );
    }

    Ok(())
}

fn join(addr_ids: &[AddrId]) -> String {
    let ids: Vec<String> = addr_ids.iter().map(|id| id.0.to_string()).collect();
    ids.join(", ")
}
