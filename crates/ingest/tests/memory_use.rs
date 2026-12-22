//! Measures what the RAM split of #60 assumes, with a counting allocator:
//! the memory of a decoded and of a prepared block per serialized byte,
//! and of a save per transaction. One test, so nothing else allocates
//! meanwhile.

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
use ingest::memory::Memory;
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

/// Blocks of `txs` ordinary transactions each, of two inputs with a
/// signature and a key, and two outputs to new addresses: the usual shape
/// on the chain today.
fn chain(len: u32, txs: usize) -> Vec<Block> {
    let mut next = 0;
    let mut coins: Vec<OutPoint> = Vec::new();
    let mut blocks = Vec::new();
    let output = |next: &mut u64| {
        *next += 1;
        TxOut {
            value: Amount::from_sat(1_000 + *next),
            script_pubkey: script(*next),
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
        coinbase.output = (0..2 * txs).map(|_| output(&mut next)).collect();
        let mut block_txs = vec![coinbase];

        let mut made = Vec::new();
        for _ in 0..txs {
            if coins.len() < 2 {
                break;
            }
            let input = (0..2)
                .map(|_| TxIn {
                    previous_output: coins.pop().unwrap(),
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::MAX,
                    witness: Witness::from_slice(&[vec![1_u8; 72], vec![2_u8; 33]]),
                })
                .collect();
            let tx = Transaction {
                version: TxVersion::TWO,
                lock_time: LockTime::ZERO,
                input,
                output: (0..2).map(|_| output(&mut next)).collect(),
            };
            made.extend((0..2).map(|vout| OutPoint::new(tx.compute_txid(), vout)));
            block_txs.push(tx);
        }
        let base = &block_txs[0];
        made.extend(
            (0..u32::try_from(2 * txs).unwrap())
                .map(|vout| OutPoint::new(base.compute_txid(), vout)),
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
        let syncer = Syncer::open(&main, &utxo, Memory::default()).unwrap();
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

const CHILD: &str = "SATOSCOPE_TEST_MEASURE_BATCH";
const PEAK_LINE: &str = "PEAK ";

/// The peak of a sync with saves of `batch_txs`, in a process of its own,
/// so memory the allocator kept from another run does not hide it.
fn peak_in_child(batch_txs: u64) -> u64 {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "memory_per_block_byte_and_per_transaction",
            "--nocapture",
        ])
        .env(CHILD, batch_txs.to_string())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    text.lines()
        .find_map(|line| line.strip_prefix(PEAK_LINE))
        .unwrap_or_else(|| panic!("no peak in: {text}"))
        .parse()
        .unwrap()
}

/// Bytes of memory per serialized byte of a decoded block, at most.
const DECODED: u64 = 3;

/// Bytes of memory per serialized byte of a prepared block, at most.
const PREPARED: u64 = 2;

/// Bytes of memory a save takes per transaction, at most.
const SAVE_TX_BYTES: u64 = 1_536;

/// Measured on 2026-12-22 (release build): a decoded block 1.95 times its
/// size, a prepared one 0.45 times, a save 1,133 to 1,147 bytes per
/// transaction. It takes minutes, so it runs on request:
/// `cargo test -p ingest --release --test memory_use -- --ignored --nocapture`.
#[test]
#[ignore = "takes minutes in a release build"]
fn memory_per_block_byte_and_per_transaction() {
    let blocks = chain(110, 2_000);
    if let Ok(batch_txs) = std::env::var(CHILD) {
        let peak = sync_peak(&blocks, batch_txs.parse().unwrap());
        eprintln!("{PEAK_LINE}{peak}");
        return;
    }

    let block = &blocks[5];
    let bytes = bitcoin::consensus::serialize(block);
    let decoded = per_hundred(bytes.len(), 40, || {
        bitcoin::consensus::deserialize::<Block>(&bytes).unwrap()
    });
    let prepared = per_hundred(bytes.len(), 40, || PreparedBlock::new(block));

    // Two save sizes over the same blocks: what differs is the save.
    let (small, large) = (20_000, 200_000);
    let (peak_small, peak_large) = (peak_in_child(small), peak_in_child(large));
    let per_tx = peak_large.saturating_sub(peak_small) / (large - small);

    eprintln!(
        "MEASURED block {} B, decoded {decoded}%, prepared {prepared}%, save {per_tx} B per tx (peaks {peak_small} and {peak_large})",
        bytes.len()
    );
    assert!(decoded <= DECODED * 100, "decoded {decoded}%");
    assert!(prepared <= PREPARED * 100, "prepared {prepared}%");
    assert!(per_tx <= SAVE_TX_BYTES, "save {per_tx} B per transaction");
}
