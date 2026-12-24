//! The lines `index_chain` prints, for the LMDB index and the engine alike,
//! from the module they share.

#[allow(dead_code, reason = "each user takes its part of the module")]
#[path = "../examples/progress/mod.rs"]
mod progress;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use codec::primitives::Height;
use ingest::follow::Event;
use ingest::memory::EngineMemory;
use ingest::multi_fetch::Replaced;
use ingest::sync::{PauseReason, SaveTimes, WritingNow};
use progress::Display;

/// A display without bars, or with them, and the lines it printed.
fn display(engine: bool, bars: bool) -> (Display, impl Fn() -> Vec<String>) {
    let lines = Arc::new(Mutex::new(Vec::new()));
    let printed = Arc::clone(&lines);
    let display = Display::printing(engine, bars, move |line| {
        printed.lock().unwrap().push(line.to_string());
    });

    (display, move || lines.lock().unwrap().clone())
}

fn writing(saving: bool, paused: Option<PauseReason>) -> WritingNow {
    WritingNow {
        height: 12_345,
        txs: 2000,
        done: 1500,
        saving,
        last_save: SaveTimes::default(),
        paused,
    }
}

fn fetched() -> Event<'static> {
    Event::Fetched {
        height: 10,
        target: 100,
        connected_peers: 3,
        wanted_peers: 8,
        blocks: 10,
        bytes: 3_000_000,
        elapsed: Duration::from_secs(2),
    }
}

/// Told before the writer has a block: the speed of the download only.
fn downloading(bytes_per_second: u64) -> Event<'static> {
    Event::Indexing {
        now: WritingNow {
            height: 0,
            txs: 0,
            done: 0,
            ..writing(false, None)
        },
        target: 100_000,
        download: bytes_per_second,
    }
}

fn committed() -> Event<'static> {
    let millis = Duration::from_millis;
    Event::Committed {
        height: Height(12_000),
        hits: 3,
        misses: 1,
        took: SaveTimes {
            threads: millis(1200),
            coins: millis(300),
            index_commit: millis(400),
            coin_commit: millis(100),
        },
    }
}

/// Every event once, in the order of a run.
fn run(display: &mut Display) {
    let replaced = Replaced {
        peer: "192.0.2.1:8333".parse().unwrap(),
        reason: "too slow".to_string(),
    };
    display.show(&Event::Connected {
        user_agent: "/Satoshi:27.0.0/",
        height: 100,
    });
    display.show(&Event::Headers {
        height: 100,
        target: 100,
    });
    display.show(&downloading(1_500_000));
    display.show(&fetched());
    display.show(&Event::PeerReplaced(&replaced));
    display.show(&Event::Indexing {
        now: writing(false, None),
        target: 100_000,
        download: 1_500_000,
    });
    display.show(&committed());
    display.show(&Event::RolledBack {
        height: 98,
        blocks: 2,
    });
    display.show(&Event::UpToDate { height: 100 });
}

/// The lines of [`run`] but the one for the save.
const BEFORE_SAVE: [&str; 5] = [
    "Connected to /Satoshi:27.0.0/, its tip is at height 100",
    "Headers: 100 of 100, 0/s ? left",
    "Blocks: 10 of 100, 0/s 1.5 MB/s, 3/8 peers, ? left",
    "Peer 192.0.2.1:8333 replaced: too slow",
    "Indexing block 12,345/100,000 (12.35%): 1,500/2,000 txs",
];
const AFTER_SAVE: [&str; 2] = [
    "Reorg: rolled back 2 block(s), now at height 98",
    "Up to date at height 100",
];

#[test]
fn the_lines_of_index_chain() {
    let (mut display, lines) = display(false, false);
    run(&mut display);

    let save = "Indexed up to height 12000, saved in 2.0 s (threads 1.2, coins 0.3, index \
                commit 0.4, coin commit 0.1), UTXO cache hit rate 75% (3 hits, 1 misses)";
    let expected = [&BEFORE_SAVE[..], &[save], &AFTER_SAVE[..]].concat();
    assert_eq!(lines(), expected);
}

#[test]
fn the_engine_prints_the_same_lines_but_for_the_save() {
    let (mut display, lines) = display(true, false);
    run(&mut display);

    let save = "Indexed up to height 12000, saved in 2.0 s (history and addresses 1.2, coins \
                0.3, commit 0.4), UTXO cache hit rate 75% (3 hits, 1 misses)";
    let expected = [&BEFORE_SAVE[..], &[save], &AFTER_SAVE[..]].concat();
    assert_eq!(lines(), expected);
}

#[test]
fn the_engine_says_how_it_shares_the_limit() {
    let shares = engine::ram::Shares {
        sync: 0,
        queues: engine::ram::Queues {
            ahead: 100_000_000,
            downloaded: 200_000_000,
            prepared: 300_000_000,
            looked_up: 400_000_000,
        },
        layers: 0,
        logs: 0,
        day_slice: 0,
        readers: 0,
        coins: 2_000_000_000,
        history: 500_000_000,
        addresses: 300_000_000,
        buffers: 200_000_000,
        address_cache: 1_500_000_000,
        system: 0,
    };
    let (mut display, lines) = display(true, false);
    display.show(&Event::Opened(EngineMemory {
        limit: 8_000_000_000,
        shares,
    }));

    assert_eq!(
        lines(),
        [
            "Memory: 8 GB in all, as a limit the engine shares out. address cache 1.5 GB, blocks \
          in flight up to 1.2 GB, coins and balances up to 2.0 GB, history and addresses up to \
          1.0 GB. What a part does not use is left to the system's file cache."
        ]
    );
}

#[test]
fn a_wait_is_said_once_when_it_starts() {
    let (mut display, lines) = display(true, false);
    for paused in [
        None,
        Some(PauseReason::Memory),
        Some(PauseReason::Memory),
        None,
    ] {
        display.show(&Event::Indexing {
            now: writing(true, paused),
            target: 100_000,
            download: 0,
        });
    }

    assert_eq!(
        lines(),
        [
            "Saving the blocks up to 12,345/100,000 (12.35%)...",
            "Waiting at block 12,345: the memory limit is full",
        ]
    );
}

#[test]
fn a_bar_has_the_rate_above_the_block_being_indexed() {
    let (mut display, lines) = display(false, true);
    display.show(&fetched());
    display.show(&Event::Indexing {
        now: writing(false, None),
        target: 100_000,
        download: 1_500_000,
    });

    assert_eq!(
        display.bar_message().unwrap(),
        "0/s 1.5 MB/s, 3/8 peers, ? left\n\
         Indexing block 12,345/100,000 (12.35%): 1,500/2,000 txs"
    );
    assert_eq!(lines(), Vec::<String>::new());

    // The speed follows the download while no block is handed over.
    display.show(&downloading(12_300_000));
    assert_eq!(
        display.bar_message().unwrap(),
        "0/s 12.3 MB/s, 3/8 peers, ? left\n\
         Indexing block 12,345/100,000 (12.35%): 1,500/2,000 txs"
    );
}

#[test]
fn the_rate_is_that_of_the_last_minute() {
    let start = Instant::now();
    let at = |secs| start + Duration::from_secs(secs);
    let mut pace = progress::Pace::default();
    pace.saw(at(0), 100);
    assert!(pace.per_second(at(0)) < 1.0);
    pace.saw(at(30), 1900);
    assert!((pace.per_second(at(30)) - 60.0).abs() < 0.1);
    // Slower from here: the fast start no longer counts.
    pace.saw(at(100), 3090);
    assert!((pace.per_second(at(100)) - 17.0).abs() < 0.1);
    // Nothing arrives: the rate falls, to nothing after a minute.
    assert!(pace.per_second(at(130)) < 14.0);
    assert!(pace.per_second(at(160)) < 0.1);
}

#[test]
fn the_cluster_lines() {
    assert_eq!(
        progress::clusters_too_short(),
        "Clusters: the chain is too short to group"
    );
    assert_eq!(
        progress::clusters_unchanged(99_899),
        "Clusters: already grouped up to block 99899"
    );
    assert_eq!(
        progress::clusters_grouped(99_899, 12, 5),
        "Clusters: grouped up to block 99899, 12 likely CoinJoins left out \
         (at least 5 input addresses and outputs of one value)"
    );
}
