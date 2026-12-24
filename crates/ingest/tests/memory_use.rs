//! Measures what the RAM split of #60 assumes, as the anonymous memory of
//! the process: the memory of a decoded and of a prepared block per
//! serialized byte, for several shapes of transactions, and of a save per
//! input and per output. Each figure is taken in a process of its own.

use std::convert::Infallible;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::transaction::Version as TxVersion;
use bitcoin::{
    Amount, Block, BlockHash, CompactTarget, OutPoint, ScriptBuf, Sequence, Transaction, TxIn,
    TxMerkleNode, TxOut, Witness,
};
use ingest::block_source::BlockSource;
use ingest::memory::{DECODED, Memory, PREPARED, save_price};
use ingest::prepare::PreparedBlock;
use ingest::sync::Syncer;

/// Bytes of anonymous memory the process holds: its heap and stacks, not
/// the database files it maps. What the allocator keeps is included.
fn anonymous() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status
        .lines()
        .find(|line| line.starts_with("RssAnon:"))
        .unwrap();
    let kb: u64 = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    kb * 1024
}

struct SliceSource<'a>(std::slice::Iter<'a, Block>);

impl BlockSource for SliceSource<'_> {
    type Error = Infallible;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        Ok(self.0.next().cloned())
    }
}

/// A new pay to witness key hash script each time.
fn script(n: u64) -> ScriptBuf {
    let mut bytes = vec![0x00, 0x14];
    bytes.extend_from_slice(&n.to_be_bytes());
    bytes.extend_from_slice(&[7; 12]);
    ScriptBuf::from_bytes(bytes)
}

/// The shape of the transactions of a block.
#[derive(Clone, Copy, Debug)]
struct Shape {
    name: &'static str,
    inputs: usize,
    outputs: usize,
    /// A signature and a key in each input's witness.
    witness: bool,
    /// A signature in each input's script, the old way.
    script_sig: bool,
    /// Outputs of an empty script instead of a new address.
    empty_outputs: bool,
}

const fn shape(name: &'static str, inputs: usize, outputs: usize) -> Shape {
    Shape {
        name,
        inputs,
        outputs,
        witness: true,
        script_sig: false,
        empty_outputs: false,
    }
}

/// The shapes whose decoded and prepared memory is measured, the review's
/// table among them.
const BLOCK_SHAPES: [Shape; 5] = [
    shape("2 in 2 out, witness", 2, 2),
    Shape {
        script_sig: true,
        witness: false,
        ..shape("1 in 2 out, old style", 1, 2)
    },
    shape("1 in 1 out, witness", 1, 1),
    shape("1 in 20 out", 1, 20),
    Shape {
        witness: false,
        empty_outputs: true,
        ..shape("1 in 1 out, empty scripts", 1, 1)
    },
];

/// The shapes whose saves are measured: the price of an input and of an
/// output are their differences with the first.
const SAVE_SHAPES: [Shape; 3] = [
    shape("2 in 2 out", 2, 2),
    shape("2 in 20 out", 2, 20),
    shape("10 in 2 out", 10, 2),
];

/// Blocks of `txs` transactions of `shape` each, every input spending a
/// coin of an earlier block.
fn chain(len: u32, txs: usize, shape: Shape) -> Vec<Block> {
    let mut next = 0;
    let mut coins: Vec<OutPoint> = Vec::new();
    let mut blocks = Vec::new();
    let output = |next: &mut u64, empty: bool| {
        *next += 1;
        TxOut {
            value: Amount::from_sat(1_000 + *next),
            script_pubkey: if empty {
                ScriptBuf::new()
            } else {
                script(*next)
            },
        }
    };

    for height in 0..len {
        let mut coinbase = Transaction {
            version: TxVersion::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::null(),
                script_sig: ScriptBuf::from_bytes(height.to_be_bytes().to_vec()),
                sequence: Sequence::MAX,
                witness: Witness::new(),
            }],
            output: Vec::new(),
        };
        let coinbase_outputs = shape.inputs * txs;
        coinbase.output = (0..coinbase_outputs)
            .map(|_| output(&mut next, false))
            .collect();
        let mut block_txs = vec![coinbase];

        let mut made = Vec::new();
        for _ in 0..txs {
            if coins.len() < shape.inputs {
                break;
            }
            let input = (0..shape.inputs)
                .map(|_| TxIn {
                    previous_output: coins.pop().unwrap(),
                    script_sig: if shape.script_sig {
                        ScriptBuf::from_bytes(vec![3; 72])
                    } else {
                        ScriptBuf::new()
                    },
                    sequence: Sequence::MAX,
                    witness: if shape.witness {
                        Witness::from_slice(&[vec![1_u8; 72], vec![2_u8; 33]])
                    } else {
                        Witness::new()
                    },
                })
                .collect();
            let tx = Transaction {
                version: TxVersion::TWO,
                lock_time: LockTime::ZERO,
                input,
                output: (0..shape.outputs)
                    .map(|_| output(&mut next, shape.empty_outputs))
                    .collect(),
            };
            let (outputs, txid) = (u32::try_from(shape.outputs).unwrap(), tx.compute_txid());
            made.extend((0..outputs).map(|vout| OutPoint::new(txid, vout)));
            block_txs.push(tx);
        }
        // Once: a coinbase of many outputs is long to hash.
        let base = block_txs[0].compute_txid();
        made.extend(
            (0..u32::try_from(coinbase_outputs).unwrap()).map(|vout| OutPoint::new(base, vout)),
        );
        coins.extend(made);

        let txids: Vec<u8> = block_txs
            .iter()
            .flat_map(|tx| tx.compute_txid().to_byte_array())
            .collect();
        blocks.push(Block {
            header: Header {
                version: Version::ONE,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::hash(&txids),
                time: 1_231_006_505 + height * 600,
                bits: CompactTarget::from_consensus(0x207f_ffff),
                nonce: 0,
            },
            txdata: block_txs,
        });
    }

    blocks
}

/// A block of the shape, its transactions spending made up coins.
fn block_of(shape: Shape) -> Block {
    let mut blocks = chain(2, 4_000, shape);
    blocks.pop().unwrap()
}

/// Anonymous bytes per hundred serialized bytes that `copies` copies of a
/// block made by `make` hold.
fn per_hundred<T>(bytes: usize, copies: usize, make: impl Fn() -> T) -> u64 {
    let before = anonymous();
    let held: Vec<T> = (0..copies).map(|_| make()).collect();
    let after = anonymous();
    drop(held);
    (after - before) * 100 / u64::try_from(bytes * copies).unwrap()
}

/// The most anonymous bytes held during a sync of `blocks` with saves of
/// `batch_txs`, above what was held before.
fn sync_peak(blocks: &[Block], batch_txs: usize) -> u64 {
    sync_peak_with(blocks, batch_txs, Memory::default())
}

/// [`sync_peak`] with `memory`, counted from before the caches are made.
fn sync_peak_with(blocks: &[Block], batch_txs: usize, memory: Memory) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let (main, utxo) = (dir.path().join("main"), dir.path().join("utxo"));
    fs::create_dir_all(&main).unwrap();
    fs::create_dir_all(&utxo).unwrap();
    let main = index::open_env(main).unwrap();
    let utxo = index::utxo::open_env(utxo).unwrap();

    let before = anonymous();
    let peak = AtomicU64::new(before);
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                peak.fetch_max(anonymous(), Ordering::Relaxed);
                thread::sleep(Duration::from_millis(2));
            }
        });
        let syncer = Syncer::open(&main, &utxo, memory).unwrap();
        syncer
            .run(
                &mut SliceSource(blocks.iter()),
                batch_txs,
                &AtomicBool::new(false),
                |_, _| {},
            )
            .unwrap();
        done.store(true, Ordering::Relaxed);
    });
    peak.load(Ordering::Relaxed) - before
}

const CHILD: &str = "SATOSCOPE_TEST_MEASURE";
const RESULT_LINE: &str = "RESULT ";

/// Runs the test again in a process of its own with `task`, so memory the
/// allocator kept from another measurement does not hide this one, and
/// returns the number it prints.
fn in_child(test_name: &str, task: &str) -> u64 {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name, "--ignored", "--nocapture"])
        .env(CHILD, task)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    text.lines()
        .find_map(|line| line.strip_prefix(RESULT_LINE))
        .unwrap_or_else(|| panic!("no result for {task} in: {text}"))
        .parse()
        .unwrap()
}

/// Does a task the parent asked for: `decoded <shape>`, `prepared <shape>`
/// or `save <shape> <transactions per save>`, shapes by index.
fn child(task: &str) -> u64 {
    let words: Vec<&str> = task.split(' ').collect();
    let index: usize = words[1].parse().unwrap();
    match words[0] {
        "decoded" => {
            let block = block_of(BLOCK_SHAPES[index]);
            let bytes = bitcoin::consensus::serialize(&block);
            per_hundred(bytes.len(), 40, || {
                bitcoin::consensus::deserialize::<Block>(&bytes).unwrap()
            })
        }
        "prepared" => {
            let block = block_of(BLOCK_SHAPES[index]);
            let size = block.total_size();
            per_hundred(size, 40, || PreparedBlock::new(&block))
        }
        "save" => {
            let blocks = chain(110, SAVE_BLOCK_TXS, SAVE_SHAPES[index]);
            sync_peak(&blocks, words[2].parse().unwrap())
        }
        other => panic!("unknown task {other}"),
    }
}

/// Transactions in each block of a save measurement.
const SAVE_BLOCK_TXS: usize = 2_000;

/// Bytes a save takes per transaction of `shape`: the difference of the
/// peaks of two save sizes over the same blocks.
fn save_per_tx(index: usize) -> u64 {
    let (small, large) = (20_000, 200_000);
    let peak_small = in_child(MEASURE_TEST, &format!("save {index} {small}"));
    let peak_large = in_child(MEASURE_TEST, &format!("save {index} {large}"));
    peak_large.saturating_sub(peak_small) / (large - small)
}

/// Measured on 2026-12-23 (release build), each figure in a fresh process:
/// see `ingest::memory` for the results and the prices kept. It takes
/// minutes, so it runs on request:
/// `cargo test -p ingest --release --test memory_use -- --ignored --nocapture`.
#[test]
#[ignore = "takes minutes in a release build"]
fn memory_per_block_byte_and_per_transaction() {
    if let Ok(task) = std::env::var(CHILD) {
        eprintln!("{RESULT_LINE}{}", child(&task));
        return;
    }

    for (index, shape) in BLOCK_SHAPES.iter().enumerate() {
        let block = block_of(*shape);
        let per_tx = block.total_size() / block.txdata.len();
        let decoded = in_child(MEASURE_TEST, &format!("decoded {index}"));
        let prepared = in_child(MEASURE_TEST, &format!("prepared {index}"));
        eprintln!(
            "MEASURED {}: {per_tx} B per tx, decoded {decoded}%, prepared {prepared}%",
            shape.name
        );
        assert!(
            decoded <= DECODED * 100,
            "{}: decoded {decoded}%",
            shape.name
        );
        assert!(
            prepared <= PREPARED * 100,
            "{}: prepared {prepared}%",
            shape.name
        );
    }

    let costs: Vec<u64> = (0..SAVE_SHAPES.len()).map(save_per_tx).collect();
    for (shape, cost) in SAVE_SHAPES.iter().zip(&costs) {
        let priced = save_price(shape.inputs as u64, shape.outputs as u64);
        eprintln!(
            "MEASURED save, {}: {cost} B per tx, priced {priced}",
            shape.name
        );
        assert!(
            *cost <= priced,
            "{}: save {cost} B per tx over {priced}",
            shape.name
        );
    }
    let output = (costs[1] - costs[0]) / 18;
    let input = costs[2].saturating_sub(costs[0]) / 8;
    eprintln!("MEASURED an output {output} B, an input {input} B in a save");
}

const MEASURE_TEST: &str = "memory_per_block_byte_and_per_transaction";
const LIMIT_TEST: &str = "a_sync_stays_under_the_smallest_limit";

/// Blocks of about a megabyte, of transactions with 20 outputs each, the
/// kind a save pays most for: the queues and the saves of a 1 GB limit
/// fill many times over.
fn heavy_chain() -> Vec<Block> {
    chain(150, 1_200, BLOCK_SHAPES[3])
}

/// The most memory a sync of [`heavy_chain`] given `gb` GB takes, from
/// before its caches are made: it must stay under the limit. It takes
/// minutes, so it runs on request:
/// `cargo test -p ingest --release --test memory_use -- --ignored --nocapture`.
#[test]
#[ignore = "takes minutes in a release build"]
fn a_sync_stays_under_the_smallest_limit() {
    let gb = ingest::memory::MIN_GB;
    if std::env::var(CHILD).is_ok() {
        let memory = Memory::new(gb, None, None).unwrap();
        let blocks = heavy_chain();
        let peak = sync_peak_with(&blocks, usize::try_from(memory.save_txs()).unwrap(), memory);
        eprintln!("{RESULT_LINE}{peak}");
        return;
    }

    let peak = in_child(LIMIT_TEST, "limit");
    let block = &heavy_chain()[100];
    eprintln!(
        "MEASURED a sync of {} B blocks at {gb} GB: peak {peak} B",
        block.total_size()
    );
    assert!(peak <= gb * 1_000_000_000, "peak {peak} B over {gb} GB");
}
