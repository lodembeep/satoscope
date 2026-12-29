//! What a [`Reader`] takes in memory, the newest blocks included, against
//! the limit it is given. It measures a process of its own, whose memory
//! nothing else has used.

// It reads `/proc`, which only Linux has.
#![cfg(target_os = "linux")]

use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;

use codec::records::links::{LinksEntry, LinksValue};
use engine::{AddrId, Block, Engine, Error, Height, LinksKey, Reader, TxIndex, UtxoKey, UtxoValue};

/// The task of a child: `<folder> <limit>`.
const TASK: &str = "SATOSCOPE_READER_MEMORY";

/// The blocks written, and the outputs of each. Half are spent in the next.
const BLOCKS: u32 = 220;
const OUTPUTS: u32 = 1_500;

fn hash(block: u32, output: u32) -> [u8; 32] {
    let mut hash = [0; 32];
    hash[..4].copy_from_slice(&block.wrapping_mul(2_654_435_761).to_be_bytes());
    hash[4..8].copy_from_slice(&block.to_be_bytes());
    hash[8..12].copy_from_slice(&output.to_be_bytes());
    hash
}

/// Writes a folder of [`BLOCKS`] blocks.
fn write(dir: &Path) {
    let mut engine = Engine::open(dir, 1 << 30).unwrap();
    for number in 0..BLOCKS {
        let first = number * OUTPUTS;
        let key = |block, vout| UtxoKey {
            txid: hash(block, 0),
            vout,
        };
        let coin = |made, addr_id| UtxoValue {
            addr_id: AddrId(addr_id),
            amount: 1,
            made: LinksKey {
                height: Height(made),
                tx_index: TxIndex(0),
            },
        };
        let entry = |addr_id| LinksEntry {
            addr_id: AddrId(addr_id),
            amount: 1,
        };
        let spent: Vec<_> = match number.checked_sub(1) {
            Some(before) => (0..OUTPUTS / 2)
                .map(|vout| (key(before, vout), coin(before, first - OUTPUTS + vout)))
                .collect(),
            None => Vec::new(),
        };
        let new: Vec<_> = (0..OUTPUTS).map(|output| hash(number, output)).collect();
        let created: Vec<_> = (0..OUTPUTS)
            .map(|vout| (key(number, vout), coin(number, first + vout)))
            .collect();
        let links = [LinksValue {
            inputs: spent
                .iter()
                .map(|&(_, coin)| entry(coin.addr_id.0))
                .collect(),
            outputs: (first..first + OUTPUTS).map(entry).collect(),
        }];
        engine
            .append(Block {
                hash: hash(number, 0),
                header_time: number,
                bits: 0,
                links: &links,
                sources: &[spent.iter().map(|&(_, coin)| coin.into()).collect()],
                new_addresses: &new,
                created: &created,
                spent: &spent,
            })
            .unwrap();
    }
    engine.save().unwrap();
}

/// Says that the newest block's coins and addresses are all there.
fn check(reader: &Reader) {
    let last = BLOCKS - 1;
    assert_eq!(reader.tip().unwrap(), Some(Height(last)));
    for output in [0, OUTPUTS / 2, OUTPUTS - 1] {
        let key = UtxoKey {
            txid: hash(last, 0),
            vout: output,
        };
        let addr_id = AddrId(last * OUTPUTS + output);
        assert_eq!(reader.coin(&key).unwrap().unwrap().addr_id, addr_id);
        assert_eq!(reader.addr_id(&hash(last, output)).unwrap(), Some(addr_id));
        assert_eq!(reader.balance(addr_id).unwrap(), 1);
        // Spent by the block after it.
        let spent = UtxoKey {
            txid: hash(last - 1, 0),
            vout: 0,
        };
        assert_eq!(reader.coin(&spent).unwrap(), None);
    }
}

/// A line of `/proc/self/status`, in bytes.
fn status(name: &str) -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with(name)).unwrap();
    let kb: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kb * 1024
}

/// The child: opens the folder with the limit, refreshes, and prints how far
/// its memory went above where it started, and what the refresh said.
fn measure(task: &str) {
    let (dir, limit) = task.split_once(' ').unwrap();
    let limit = limit.parse().unwrap();
    // Starts the peak again from what is held now.
    fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = status("VmRSS:");

    let mut reader = Reader::open(dir, limit).unwrap();
    let opened = status("VmHWM:") - before;
    let needed = match reader.refresh() {
        Ok(()) => 0,
        Err(Error::Ram(too_little)) => too_little.needed,
        Err(error) => panic!("{error}"),
    };
    let peak = status("VmHWM:") - before;
    check(&reader);
    println!("opened={opened} peak={peak} needed={needed}");
}

/// Runs [`measure`] in a process of its own.
fn measured(dir: &Path, limit: u64) -> (u64, u64, u64) {
    let run = Command::new(env::current_exe().unwrap())
        .args(["--nocapture", "--test-threads=1"])
        .env(TASK, format!("{} {limit}", dir.display()))
        .output()
        .unwrap();
    let out = String::from_utf8(run.stdout).unwrap();
    assert!(run.status.success(), "{out}");
    let number = |name: &str| {
        let (_, rest) = out.split_once(name).unwrap();
        let digits = rest.split(|c: char| !c.is_ascii_digit()).next().unwrap();
        digits.parse().unwrap()
    };

    (number("opened="), number("peak="), number("needed="))
}

/// The memory a reader that is opened with `limit` says it needs.
fn needed(dir: &Path, limit: u64) -> u64 {
    match Reader::open(dir, limit) {
        Err(Error::Ram(too_little)) => too_little.needed,
        Err(error) => panic!("{error}"),
        Ok(_) => panic!("{limit} bytes were enough"),
    }
}

/// What a process takes beside what it holds: stacks, buffers, the heap's
/// own.
const BESIDE: u64 = 8 << 20;

#[test]
fn the_newest_blocks_are_within_a_readers_limit() {
    if let Ok(task) = env::var(TASK) {
        return measure(&task);
    }
    let dir = tempfile::tempdir().unwrap();
    write(dir.path());

    // The tables' indexes fit in this, the newest blocks do not.
    let least = needed(dir.path(), 1 << 20);
    needed(dir.path(), least - 1);
    // The changes of the 101 blocks in no table.
    let changes = u64::from(101 * OUTPUTS * 3 / 2);

    // Room to open, and not to hold a second copy.
    let (opened, peak, refresh_needs) = measured(dir.path(), least);
    eprintln!(
        "one copy: {least} bytes counted, {opened} taken, {} a change",
        opened / changes
    );
    assert!(opened <= least + BESIDE, "{opened} for {least}");
    assert!(refresh_needs > least, "a second copy fitted in one's room");
    // It said no before it took the memory of one.
    assert!(peak <= least + BESIDE, "{peak} for {least}");

    let (_, peak, refresh_needs) = measured(dir.path(), refresh_needs);
    assert_eq!(refresh_needs, 0);
    let (_, again, _) = measured(dir.path(), 2 * least);
    eprintln!("with a refresh: {peak} and {again} taken of {}", 2 * least);
    assert!(again <= 2 * least + BESIDE, "{again} for {}", 2 * least);
}
