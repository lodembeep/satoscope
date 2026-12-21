//! Finds public mainnet peers.

use std::collections::HashSet;
use std::net::{SocketAddr, ToSocketAddrs};
use std::thread;

/// Port of mainnet nodes.
const PORT: u16 = 8333;

/// DNS seeds of mainnet, from `src/kernel/chainparams.cpp` of Bitcoin Core
/// v32.1. Each one answers with the addresses of a few dozen nodes.
const DNS_SEEDS: [&str; 7] = [
    "dnsseed.bluematt.me.",
    "seed.bitcoin.jonasschnelli.ch.",
    "seed.btc.petertodd.net.",
    "seed.bitcoin.sprovoost.nl.",
    "dnsseed.emzy.de.",
    "seed.bitcoin.wiz.biz.",
    "seed.mainnet.achownodes.xyz.",
];

/// Asks every DNS seed for peers. Seeds that do not answer are skipped, so
/// the result is empty only if none does.
///
/// # Panics
///
/// Panics if a lookup thread panics.
#[must_use]
pub fn from_dns_seeds() -> Vec<SocketAddr> {
    let lookups = DNS_SEEDS.map(|seed| {
        thread::spawn(move || {
            (seed, PORT)
                .to_socket_addrs()
                .map_or_default(Vec::from_iter)
        })
    });

    interleave(&lookups.map(|lookup| lookup.join().expect("a DNS lookup panicked")))
}

/// Takes one address of each seed in turn, so that no seed picks all the
/// first peers. Drops duplicates.
fn interleave<const N: usize>(seeds: &[Vec<SocketAddr>; N]) -> Vec<SocketAddr> {
    let longest = seeds.iter().map(Vec::len).max().unwrap_or(0);
    let mut seen = HashSet::new();

    (0..longest)
        .flat_map(|i| seeds.iter().filter_map(move |seed| seed.get(i)))
        .copied()
        .filter(|addr| seen.insert(*addr))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeds_take_turns_and_duplicates_are_dropped() {
        let addr = |last: u8| SocketAddr::from(([10, 0, 0, last], PORT));

        assert_eq!(
            interleave(&[
                vec![addr(1), addr(2), addr(3)],
                vec![],
                vec![addr(4), addr(1)]
            ]),
            [addr(1), addr(4), addr(2), addr(3)]
        );
    }
}
