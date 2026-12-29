//! What a sync leaves in the engine does not depend on how it got there:
//! the saves, the stops, the memory limit, a kill or a reorg.

mod common;

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use bitcoin::p2p::Magic;
use bitcoin::{Block, BlockHash};
use common::engine::{assert_answers, hashes, tables};
use common::node::FakeNode;
use common::{block, coinbase, op_return, outpoint, script, tx, tx_paying};
use ingest::follow::{Config, Event, FollowError, follow_engine};
use ingest::memory::Memory;
use ingest::rollback::RollbackError;
use tokio::sync::{mpsc, oneshot};

const CHILD_DIR: &str = "SATOSCOPE_TEST_ENGINE_SYNC_DIR";
const COMMIT_LINE: &str = "committed height ";

/// Each block pays a new address and one of a few old ones. A later block
/// spends one of the coins, and the same block spends the other half the
/// time.
fn chain(len: u32) -> Vec<Block> {
    fork(&[], len, 0)
}

/// `chain` continued from `prefix` up to `len` blocks, with coinbases that
/// differ by `salt`.
fn fork(prefix: &[Block], len: u32, salt: u32) -> Vec<Block> {
    let mut blocks: Vec<Block> = prefix.to_vec();
    let start = u32::try_from(prefix.len()).unwrap();

    for height in start..len {
        let mut txs = vec![coinbase(height + salt)];

        if let Some(previous) = blocks.last() {
            // The amounts differ, so that a balance off by one coin shows.
            let pay = tx_paying(
                &[outpoint(&previous.txdata[0], 1)],
                vec![
                    (script(&height.to_be_bytes()), u64::from(height) * 3 + 1),
                    (op_return(), 5),
                    (script(&[u8::try_from(height % 7).unwrap()]), 1_000),
                ],
            );

            if height % 2 == 0 {
                txs.push(pay.clone());
                txs.push(tx(&[outpoint(&pay, 0)], vec![script(b"shop")]));
            } else {
                txs.push(pay);
            }

            if let Some(older) = blocks
                .len()
                .checked_sub(9)
                .and_then(|i| blocks[i].txdata.get(1))
            {
                txs.push(tx(&[outpoint(older, 2)], vec![script(b"old")]));
            }
        }

        push(&mut blocks, txs, time(height));
    }

    blocks
}

/// Adds a block that links to the last one.
fn push(blocks: &mut Vec<Block>, txs: Vec<bitcoin::Transaction>, time: u32) {
    let mut next = block(txs);
    next.header.time = time;
    if let Some(previous) = blocks.last() {
        next.header.prev_blockhash = previous.block_hash();
    }
    blocks.push(next);
}

/// About four blocks a day from the genesis time. Every fifth block goes
/// back in time, and four days have no block after height 150.
fn time(height: u32) -> u32 {
    let mut time = 1_231_006_505 + height * 20_000;
    if height % 5 == 4 {
        time -= 30_000;
    }
    if height >= 150 {
        time += 5 * 86_400;
    }
    time
}

struct Running {
    up_to_date: mpsc::UnboundedReceiver<usize>,
    saved: mpsc::UnboundedReceiver<u32>,
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), FollowError>>,
}

impl Running {
    fn start(
        dir: &Path,
        peer: SocketAddr,
        genesis: BlockHash,
        batch_txs: usize,
        last_height: Option<usize>,
        memory: Memory,
    ) -> Self {
        let (events, up_to_date) = mpsc::unbounded_channel();
        let (on_save, saved) = mpsc::unbounded_channel();
        let (shutdown, stopped) = oneshot::channel::<()>();
        let config = Config {
            peers: vec![peer],
            magic: Magic::REGTEST,
            genesis,
            window: 4,
            min_peers: ingest::multi_fetch::DEFAULT_PEERS,
            batch_txs,
            save_every: None,
            last_height,
            memory,
        };
        let dir = dir.to_path_buf();
        let task = tokio::spawn(async move {
            let stopped = async move {
                let _ = stopped.await;
            };
            let on_event = move |event: Event<'_>| match event {
                Event::UpToDate { height } => {
                    let _ = events.send(height);
                }
                Event::Committed { height, .. } => {
                    let _ = on_save.send(height.0);
                }
                _ => {}
            };
            let run = follow_engine(config, &dir, None, stopped, on_event).await;
            run.map(|_| ())
        });

        Self {
            up_to_date,
            saved,
            shutdown,
            task,
        }
    }

    async fn wait_for(&mut self, height: usize) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while self.up_to_date.recv().await.expect("still following") != height {}
        })
        .await
        .expect("the index catches up");
    }

    async fn stop(self) {
        self.shutdown.send(()).unwrap();
        self.task.await.unwrap().unwrap();
    }

    /// Waits for the run to end by itself.
    async fn end(self) -> Result<(), FollowError> {
        tokio::time::timeout(Duration::from_secs(60), self.task)
            .await
            .expect("stops")
            .unwrap()
    }
}

/// Indexes `blocks` into `dir` up to the height `to`, resuming from
/// whatever is there.
async fn sync_to(dir: &Path, blocks: &[Block], to: usize, batch_txs: usize, memory: Memory) {
    let node = FakeNode::start(blocks);
    let genesis = blocks[0].block_hash();
    Running::start(dir, node.addr, genesis, batch_txs, Some(to), memory)
        .end()
        .await
        .unwrap();
}

async fn sync(dir: &Path, blocks: &[Block]) {
    sync_to(dir, blocks, blocks.len() - 1, 100, Memory::default()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn saves_stops_and_the_memory_limit_change_nothing() {
    let blocks = chain(300);
    let whole = tempfile::tempdir().unwrap();
    sync(whole.path(), &blocks).await;
    assert_answers(whole.path(), &blocks);
    let want = tables(whole.path());

    let small = Memory::new(1, None, None).unwrap();
    for (batch_txs, memory) in [(1, Memory::default()), (7, small), (100_000, small)] {
        let parts = tempfile::tempdir().unwrap();
        for to in [0, 37, 38, 190, 299] {
            sync_to(parts.path(), &blocks, to, batch_txs, memory).await;
        }
        assert_eq!(tables(parts.path()), want, "saves of {batch_txs}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_coinbase_is_no_input_in_any_count() {
    let mut blocks = chain(20);
    let repeated = blocks[10].txdata[0].clone();
    push(&mut blocks, vec![repeated], time(20));
    for height in 21..200 {
        push(&mut blocks, vec![coinbase(height)], time(height));
    }
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks).await;
    assert_answers(dir.path(), &blocks);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reorg_leaves_what_the_new_branch_alone_would() {
    let blocks = chain(250);
    // The new branch leaves 40 blocks down, and later does so again.
    let second = fork(&blocks[..210], 260, 1_000);
    let third = fork(&second[..240], 270, 2_000);

    let dir = tempfile::tempdir().unwrap();
    let node = FakeNode::start(&blocks);
    let genesis = blocks[0].block_hash();
    let mut running = Running::start(dir.path(), node.addr, genesis, 5, None, Memory::default());
    running.wait_for(249).await;
    for branch in [&second, &third] {
        node.set_chain(branch);
        running.wait_for(branch.len() - 1).await;
    }
    running.stop().await;

    let fresh = tempfile::tempdir().unwrap();
    sync(fresh.path(), &third).await;
    // Only a run to a last height groups the addresses, and waits for the
    // counts of the days that have closed: a stop may leave the last one out.
    sync(dir.path(), &third).await;
    assert_answers(dir.path(), &third);
    assert_eq!(tables(dir.path()), tables(fresh.path()));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reorg_too_deep_is_refused_and_changes_nothing() {
    let blocks = chain(150);
    let dir = tempfile::tempdir().unwrap();
    sync(dir.path(), &blocks).await;
    let before = tables(dir.path());

    let deep = fork(&blocks[..21], 160, 1_000);
    for _ in 0..2 {
        let node = FakeNode::start(&deep);
        let genesis = blocks[0].block_hash();
        let running = Running::start(dir.path(), node.addr, genesis, 5, None, Memory::default());
        assert!(matches!(
            running.end().await,
            Err(FollowError::Rollback(RollbackError::TooDeep { height: 49 }))
        ));
        assert_eq!(tables(dir.path()), before);
    }
}

/// Not a test on its own: the process that the next one kills.
#[tokio::test(flavor = "multi_thread")]
async fn killed_child() {
    let Ok(dir) = std::env::var(CHILD_DIR) else {
        return;
    };
    let blocks = chain(300);
    let node = FakeNode::start(&blocks);
    let genesis = blocks[0].block_hash();
    let mut running = Running::start(
        Path::new(&dir),
        node.addr,
        genesis,
        5,
        Some(299),
        Memory::default(),
    );
    while let Some(height) = running.saved.recv().await {
        println!("{COMMIT_LINE}{height}");
    }
    running.end().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn kill_dash_nine_at_any_point_resumes_cleanly() {
    let blocks = chain(300);
    let whole = tempfile::tempdir().unwrap();
    sync(whole.path(), &blocks).await;
    let dir = tempfile::tempdir().unwrap();

    // Killed after a few saves, and then a little further in each time.
    for (saves, wait) in [(1, 0), (2, 1), (3, 3), (1, 7), (4, 2)] {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "killed_child", "--nocapture", "--test-threads=1"])
            .env(CHILD_DIR, dir.path())
            // One thread for the parallel work, where the whole one had all.
            .env("RAYON_NUM_THREADS", "1")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut seen = 0;
        for line in lines {
            seen += usize::from(line.unwrap().contains(COMMIT_LINE));
            if seen == saves {
                break;
            }
        }
        sleep(Duration::from_millis(wait));
        // It may have ended by itself.
        let _ = child.kill();
        child.wait().unwrap();

        // Whatever is left is a part of the chain.
        let held = hashes(dir.path());
        let want: Vec<_> = blocks
            .iter()
            .take(held.len())
            .map(Block::block_hash)
            .collect();
        assert_eq!(held, want);
    }

    sync(dir.path(), &blocks).await;
    assert_eq!(tables(dir.path()), tables(whole.path()));
}
