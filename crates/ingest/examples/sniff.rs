//! Quick experiment: handshake with a real mainnet peer, then print every
//! message it sends us for a bit. Not tied to any tracked issue.

use std::time::Duration;

use anyhow::Context;
use bitcoin::consensus::Decodable;
use bitcoin::consensus::encode::CheckedData;
use bitcoin::p2p::Magic;
use bitcoin::p2p::message::CommandString;

fn main() -> anyhow::Result<()> {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "[2001:4090:a244:815d:be24:11ff:fef1:5929]:8333".to_string());

    let addr = addr
        .parse()
        .with_context(|| format!("invalid address: {addr}"))?;

    let (mut stream, version) = ingest::handshake::connect(addr, Magic::BITCOIN)
        .with_context(|| format!("handshake with {addr} failed"))?;

    println!("Connected to {addr} ({})", version.user_agent);
    println!("Listening for 90s...\n");

    stream.set_read_timeout(Some(Duration::from_secs(90)))?;

    loop {
        // Read just the header and raw payload bytes, skipping the
        // per-command payload decode: some peers (this one runs Bitcoin
        // Knots) send message shapes rust-bitcoin 0.32 doesn't parse
        // cleanly, and we only want the command name here anyway.
        let result: Result<_, bitcoin::consensus::encode::Error> = (|| {
            let _magic = Magic::consensus_decode(&mut stream)?;
            let cmd = CommandString::consensus_decode(&mut stream)?;
            let payload = CheckedData::consensus_decode(&mut stream)?;
            Ok((cmd, payload.into_data().len()))
        })();

        match result {
            Ok((cmd, len)) => println!("{cmd} ({len} bytes)"),
            Err(error) => {
                println!("stopped: {error}");
                break;
            }
        }
    }

    Ok(())
}
