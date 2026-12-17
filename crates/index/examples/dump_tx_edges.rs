//! Dumps every (height, `tx_index`) row in the `tx_edges` database, with
//! each output's `addr_id` resolved to its script via `addr_rev`.
//!
//! Usage: `cargo run -p index --example dump_tx_edges -- <path-to-lmdb-dir>`

use anyhow::Context;
use codec::primitives::AddrId;
use codec::records::addr_rev::AddrRevKey;
use heed::RoTxn;
use index::addr_rev::AddrRevDb;
use index::tx_edges::TxEdgesDb;

fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .context("usage: dump_tx_edges <path-to-lmdb-dir>")?;

    let env = index::open_env(&path).with_context(|| format!("opening {path}"))?;
    let addr_rev = AddrRevDb::open(&env).context("opening addr_rev")?;
    let tx_edges = TxEdgesDb::open(&env).context("opening tx_edges")?;

    let rtxn = env.read_txn().context("opening a read transaction")?;

    for entry in tx_edges.entries(&rtxn)? {
        let (key, edges) = entry.context("decoding a stored record")?;

        let inputs: Vec<String> = edges
            .inputs
            .iter()
            .map(|input| describe(&addr_rev, &rtxn, input.addr_id))
            .collect::<anyhow::Result<_>>()?;

        let outputs: Vec<String> = edges
            .outputs
            .iter()
            .map(|&addr_id| describe(&addr_rev, &rtxn, addr_id))
            .collect::<anyhow::Result<_>>()?;

        println!(
            "height {} tx_index {}: inputs=[{}] outputs=[{}]",
            key.height.0,
            key.tx_index.0,
            inputs.join(", "),
            outputs.join(", "),
        );
    }

    Ok(())
}

fn describe(addr_rev: &AddrRevDb<'_>, rtxn: &RoTxn<'_>, addr_id: AddrId) -> anyhow::Result<String> {
    let script = addr_rev
        .get(rtxn, &AddrRevKey { addr_id })
        .context("reading addr_rev")?
        .map_or_else(
            || "<unknown script>".to_string(),
            |value| hex_encode(&value.script_pub_key),
        );

    Ok(format!("{}:{script}", addr_id.0))
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}
