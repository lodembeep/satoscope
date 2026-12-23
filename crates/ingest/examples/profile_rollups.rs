//! Times the rollup pass on made-up blocks (#30): the day rollups with the
//! miner tags and the edges, the grouping of addresses, and what each
//! group did each day, one line each.
//!
//! It indexes a made-up chain into a folder of its own, deletes what the
//! sweep wrote and times the catch-up that writes it again, then groups.
//! It never reads or writes an index of a real chain.
//!
//! Usage: `cargo run --profile profiling -p ingest --example profile_rollups -- [new-empty-dir] [blocks] [txs-per-block]`
//!
//! Without a folder it uses a temporary one, removed at the end. Defaults
//! to 2,000 blocks of up to 20 transactions.

use std::convert::Infallible;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::{Context, ensure};
use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version};
use bitcoin::hashes::Hash;
use bitcoin::transaction::Version as TxVersion;
use bitcoin::{
    Amount, Block, BlockHash, CompactTarget, OutPoint, ScriptBuf, Sequence, Transaction, TxIn,
    TxMerkleNode, TxOut, Witness,
};
use heed::types::Bytes;
use heed::{CommitOrAbort, Env};
use ingest::block_source::BlockSource;
use ingest::clusters::{Regrouped, regroup_timed};
use ingest::coinjoin::DEFAULT_COINJOIN_MIN;
use ingest::memory::Memory;
use ingest::sync::Syncer;

/// The tables the sweep writes.
const DERIVED: [&str; 4] = ["day_rollups", "addr_flags", "day_edges", "big_edge_txs"];

struct SliceSource<'a>(std::slice::Iter<'a, Block>);

impl BlockSource for SliceSource<'_> {
    type Error = Infallible;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        Ok(self.0.next().cloned())
    }
}

/// A small linear congruential generator, so every run makes the same
/// chain.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        usize::try_from(self.0 >> 33).unwrap_or(0) % n
    }
}

fn script(n: usize) -> ScriptBuf {
    let mut bytes = vec![0x00, 0x14];
    bytes.extend_from_slice(&(n as u64).to_be_bytes());
    bytes.extend_from_slice(&[7; 12]);
    ScriptBuf::from_bytes(bytes)
}

fn transaction(inputs: Vec<TxIn>, outputs: Vec<usize>) -> Transaction {
    Transaction {
        version: TxVersion::TWO,
        lock_time: LockTime::ZERO,
        input: inputs,
        output: outputs
            .into_iter()
            .map(|address| TxOut {
                value: Amount::from_sat(1_000),
                script_pubkey: script(address),
            })
            .collect(),
    }
}

fn input(previous_output: OutPoint, script_sig: ScriptBuf) -> TxIn {
    TxIn {
        previous_output,
        script_sig,
        sequence: Sequence::MAX,
        witness: Witness::new(),
    }
}

/// `len` blocks, an hour apart, of up to `txs` transactions that spend one
/// to three random coins and pay a few of `len` addresses.
fn chain(len: u32, txs: usize) -> Vec<Block> {
    let mut random = Random(30);
    let addresses = len as usize;
    let mut coins: Vec<OutPoint> = Vec::new();
    let mut blocks = Vec::new();

    for height in 0..len {
        let base = transaction(
            vec![input(
                OutPoint::null(),
                ScriptBuf::from_bytes(height.to_be_bytes().to_vec()),
            )],
            vec![random.below(addresses)],
        );
        let mut made = vec![OutPoint::new(base.compute_txid(), 0)];
        let mut block_txs = vec![base];
        for _ in 0..random.below(txs + 1) {
            if coins.is_empty() {
                break;
            }
            let spent: Vec<TxIn> = (0..=random.below(3).min(coins.len() - 1))
                .map(|_| {
                    input(
                        coins.swap_remove(random.below(coins.len())),
                        ScriptBuf::new(),
                    )
                })
                .collect();
            let outputs: Vec<usize> = (0..=random.below(3))
                .map(|_| random.below(addresses))
                .collect();
            let count = u32::try_from(outputs.len()).unwrap_or(0);
            let payment = transaction(spent, outputs);
            let txid = payment.compute_txid();
            made.extend((0..count).map(|vout| OutPoint::new(txid, vout)));
            block_txs.push(payment);
        }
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
                time: 1_231_006_505 + height * 3_600,
                bits: CompactTarget::from_consensus(0x207f_ffff),
                nonce: 0,
            },
            txdata: block_txs,
        });
    }

    blocks
}

/// Empties what the sweep writes, and its mark.
fn delete_derived(main: &Env) -> anyhow::Result<()> {
    let open = |name: &str| -> anyhow::Result<heed::Database<Bytes, Bytes>> {
        Ok(main
            .create_databases_and_commit(main.write_txn()?, |opener, wtxn| {
                opener
                    .create_database::<Bytes, Bytes>(wtxn, Some(name))
                    .map(CommitOrAbort::<_, ()>::Commit)
            })?
            .unwrap_commit())
    };
    let metadata = open("metadata")?;
    let derived = DERIVED.map(open);

    let mut wtxn = main.write_txn()?;
    for db in derived {
        db?.clear(&mut wtxn)?;
    }
    metadata.delete(&mut wtxn, b"rollups_through")?;
    metadata.delete(&mut wtxn, b"derived_version")?;
    wtxn.commit()?;
    Ok(())
}

fn run(dir: &Path, len: u32, txs: usize) -> anyhow::Result<()> {
    let (main_dir, utxo_dir) = (dir.join("main"), dir.join("utxo"));
    std::fs::create_dir_all(&main_dir)?;
    std::fs::create_dir_all(&utxo_dir)?;
    let main = index::open_env(&main_dir)?;
    let utxo = index::utxo::open_env(&utxo_dir)?;
    let memory = Memory::default();

    let blocks = chain(len, txs);
    let count: usize = blocks.iter().map(|block| block.txdata.len()).sum();
    eprintln!("Indexing {len} made-up blocks, {count} transactions...");
    Syncer::open(&main, &utxo, memory)?.run(
        &mut SliceSource(blocks.iter()),
        usize::MAX,
        &AtomicBool::new(false),
        |_, _| {},
    )?;

    delete_derived(&main)?;
    let start = Instant::now();
    drop(Syncer::open(&main, &utxo, memory)?);
    println!(
        "Day rollups, tags and edges: {:.3} s",
        start.elapsed().as_secs_f64()
    );

    let (regrouped, times) = regroup_timed(&main, memory.target_bytes(), DEFAULT_COINJOIN_MIN)?;
    ensure!(
        matches!(regrouped, Regrouped::New(..)),
        "the chain is too short to group"
    );
    println!("Grouping: {:.3} s", times.grouping.as_secs_f64());
    println!("Cluster rollups: {:.3} s", times.rollups.as_secs_f64());
    Ok(())
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = args.next();
    let len: u32 = args
        .next()
        .map(|arg| {
            arg.parse()
                .with_context(|| format!("invalid blocks: {arg}"))
        })
        .transpose()?
        .unwrap_or(2_000);
    let txs: usize = args
        .next()
        .map(|arg| {
            arg.parse()
                .with_context(|| format!("invalid transactions: {arg}"))
        })
        .transpose()?
        .unwrap_or(20);
    ensure!(len > 200, "the chain needs more than 200 blocks to group");

    if let Some(dir) = dir {
        let dir = Path::new(&dir);
        // Never an index or anything else already there.
        ensure!(
            !dir.exists() || std::fs::read_dir(dir)?.next().is_none(),
            "{} is not empty",
            dir.display()
        );
        run(dir, len, txs)
    } else {
        let dir = tempfile::tempdir()?;
        run(dir.path(), len, txs)
    }
}
