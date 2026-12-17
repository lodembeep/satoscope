//! Connects to a node and performs the version/verack handshake.
//!
//! Usage: `cargo run -p ingest --example handshake -- [addr]`
//! Defaults to a local regtest node at `127.0.0.1:18444`.

use anyhow::Context;
use bitcoin::p2p::Magic;

fn main() -> anyhow::Result<()> {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:18444".to_string());

    let addr = addr
        .parse()
        .with_context(|| format!("invalid address: {addr}"))?;

    let (_stream, version) = ingest::handshake::connect(addr, Magic::REGTEST)
        .with_context(|| format!("handshake with {addr} failed"))?;

    println!("Connected to {addr}");
    println!("  user agent:    {}", version.user_agent);
    println!("  protocol:      {}", version.version);
    println!("  start height:  {}", version.start_height);

    Ok(())
}
