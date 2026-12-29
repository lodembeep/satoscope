//! What grouping takes in memory with the worst blocks there can be, each
//! measured in its own process: one that has freed memory would reuse it
//! and seem to take less.

// It reads `/proc`, which only Linux has.
#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;
use std::{env, fs};

use codec::coinjoin::DEFAULT_COINJOIN_MIN;
use codec::primitives::{AddrId, Height};
use codec::records::links::{LinksEntry, LinksValue};
use engine::clusters::{build, ram_needed};
use logs::{Block, Logs, Snapshot};

/// The most outputs a block can hold: it weighs at most 4,000,000, and none
/// weighs less than 36.
const OUTPUTS: u32 = 4_000_000 / 36;

/// The most inputs: none weighs less than 164.
const INPUTS: u32 = 4_000_000 / 164;

/// The most transactions: none with an input and an output weighs less than
/// 240.
const TXS: u32 = 4_000_000 / 240;

/// What tells a process to measure, and what.
const TASK: &str = "SATOSCOPE_CLUSTER_MEMORY";

/// An entry for each of `count` addresses from `first`, of amounts that all
/// differ.
fn entries(first: u32, count: u32) -> Vec<LinksEntry> {
    (first..first + count)
        .map(|id| LinksEntry {
            addr_id: AddrId(id),
            amount: u64::from(id),
        })
        .collect()
}

/// The rows of the worst blocks, without their coinbases. Each entry is of
/// an address of its own, which no block can quite do: the bound is from
/// above.
fn shape(name: &str) -> Vec<Vec<LinksValue>> {
    let transactions = || -> Vec<LinksValue> {
        (0..TXS)
            .map(|tx| LinksValue {
                inputs: entries(tx, 1),
                outputs: entries(TXS + tx, 1),
            })
            .collect()
    };
    match name {
        // As many outputs as fit, with the five inputs that make the rule
        // copy and sort their amounts.
        "outputs" => vec![vec![LinksValue {
            inputs: entries(0, 5),
            outputs: entries(5, OUTPUTS),
        }]],
        "inputs" => vec![vec![LinksValue {
            inputs: entries(0, INPUTS),
            outputs: entries(INPUTS, 1),
        }]],
        // As many transactions as fit, for what each row costs by itself.
        "transactions" => vec![transactions()],
        // The worst block, then one group of more members than the least
        // slice holds: what a block took may still be there while they are
        // written.
        "group" => {
            let joined = (0..8).map(|block| {
                let mut inputs = entries(2 * TXS + block * INPUTS, INPUTS);
                inputs[0].addr_id = AddrId(0);
                vec![LinksValue {
                    inputs,
                    outputs: entries(1, 1),
                }]
            });
            std::iter::once(transactions()).chain(joined).collect()
        }
        _ => unreachable!("{name}"),
    }
}

/// Saves a chain that starts with the blocks of the shape, as far below
/// its tip as a grouping of them needs.
fn save(dir: &Path, name: &str) {
    let mut blocks = shape(name);
    for rows in &mut blocks {
        let coinbase = LinksValue {
            inputs: Vec::new(),
            outputs: entries(0, 1),
        };
        rows.insert(0, coinbase);
    }
    let addresses = blocks
        .iter()
        .flatten()
        .flat_map(|row| row.inputs.iter().chain(&row.outputs))
        .map(|entry| entry.addr_id.0 + 1)
        .max()
        .unwrap();
    let hashes: Vec<[u8; 32]> = (0..addresses)
        .map(|id| {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&id.to_be_bytes());
            hash
        })
        .collect();

    let mut logs = Logs::create(dir).unwrap();
    let length = u8::try_from(blocks.len()).unwrap() + 101;
    for height in 0..length {
        let links = blocks
            .get(usize::from(height))
            .map_or(&[][..], Vec::as_slice);
        logs.append(Block {
            hash: [height; 32],
            header_time: u32::from(height),
            bits: 0,
            links,
            sources: &vec![Vec::new(); links.len()],
            new_addresses: if height == 0 { &hashes } else { &[] },
            created: &[],
            spent: &[],
        })
        .unwrap();
    }
    let done = logs.start_commit().unwrap().run(&[]).unwrap();
    logs.finish_commit(done).unwrap();
}

/// A line of `/proc/self/status`, in bytes.
fn status(name: &str) -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with(name)).unwrap();
    let kb: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kb * 1024
}

/// Prints how far above where it started the memory of this process went
/// while it did the task: `rows <dir>` or `build <dir>`.
fn measure(task: &str) {
    let (what, dir) = task.split_once(' ').unwrap();
    let dir = Path::new(dir);
    let saved = Snapshot::open(dir.join("logs")).unwrap();
    let through = Height(saved.blocks() - 102);
    let next = saved.block(Height(through.0 + 1)).unwrap().unwrap();
    let addresses = next.first_addr_id.0;
    // Starts the peak again from what is held now.
    fs::write("/proc/self/clear_refs", "5").unwrap();
    let before = status("VmRSS:");

    if what == "rows" {
        let rows = saved.links_block(Height(0)).unwrap().unwrap();
        assert!(rows.len() > 1);
    } else {
        let groups = dir.join("clusters");
        build(
            &saved,
            through,
            DEFAULT_COINJOIN_MIN,
            &groups,
            1,
            ram_needed(addresses),
        )
        .unwrap();
    }

    let peak = status("VmHWM:") - before;
    println!("peak={peak} least={}", ram_needed(addresses));
}

/// Runs a task in a process of its own, and returns the peak and the least
/// memory it printed.
fn measured(task: &str) -> (u64, u64) {
    let run = Command::new(env::current_exe().unwrap())
        .args(["--nocapture", "--test-threads=1"])
        .env(TASK, task)
        .output()
        .unwrap();
    let out = String::from_utf8(run.stdout).unwrap();
    assert!(run.status.success(), "{out}");
    let number = |name: &str| {
        let (_, rest) = out.split_once(name).unwrap();
        let digits = rest.split(|c: char| !c.is_ascii_digit()).next().unwrap();
        digits.parse().unwrap()
    };

    (number("peak="), number("least="))
}

#[test]
fn a_build_of_the_worst_blocks_takes_no_more_than_the_least_memory() {
    if let Ok(task) = env::var(TASK) {
        measure(&task);
        return;
    }

    for name in ["outputs", "inputs", "transactions", "group"] {
        let temp = tempfile::tempdir().unwrap();
        save(&temp.path().join("logs"), name);
        let dir = temp.path().to_str().unwrap();
        let (rows, _) = measured(&format!("rows {dir}"));
        let (whole, least) = measured(&format!("build {dir}"));
        println!("{name}: rows {rows}, build {whole}, least {least}");
        // With no address, the least is the room for a block and a slice.
        assert!(rows <= ram_needed(0) - 1_000_000, "{name}: rows {rows}");
        assert!(whole <= least, "{name}: {whole} > {least}");
    }
}
