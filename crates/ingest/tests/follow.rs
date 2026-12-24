//! Follows a small fake node.

mod common;

use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use bitcoin::hashes::Hash;
use bitcoin::p2p::Magic;
use bitcoin::{Block, BlockHash};
use common::node::{Behavior, FakeNode, linked_chain as chain};
use common::{
    assert_coins_equal_balances, assert_rollups_match_links, block, coinbase, coins_and_balances,
};
use heed::types::Bytes;
use heed::{CommitOrAbort, Env};
use index::blocks::BlocksDb;
use ingest::follow::{Config, Event, FollowError, follow};
use ingest::memory::Memory;
use ingest::rollback::RollbackError;
use tokio::sync::{mpsc, oneshot};

const MAGIC: Magic = Magic::REGTEST;

struct Running {
    up_to_date: mpsc::UnboundedReceiver<usize>,
    shutdown: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<(), FollowError>>,
    main: heed::Env,
    utxo: heed::Env,
    dirs: [tempfile::TempDir; 2],
}

impl Running {
    fn start(node: &FakeNode, genesis: BlockHash) -> Self {
        Self::start_until(node, genesis, None)
    }

    fn start_until(node: &FakeNode, genesis: BlockHash, last_height: Option<usize>) -> Self {
        Self::start_with(vec![node.addr], genesis, last_height)
    }

    fn start_with(peers: Vec<SocketAddr>, genesis: BlockHash, last_height: Option<usize>) -> Self {
        let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let main = index::open_env(dirs[0].path()).unwrap();
        let utxo = index::utxo::open_env(dirs[1].path()).unwrap();
        Self::start_in(dirs, main, utxo, peers, genesis, last_height)
    }

    /// Stops, then follows `node` on the same databases.
    async fn restart(self, node: &FakeNode, genesis: BlockHash) -> Self {
        self.shutdown.send(()).unwrap();
        self.task.await.unwrap().unwrap();
        Self::start_in(
            self.dirs,
            self.main,
            self.utxo,
            vec![node.addr],
            genesis,
            None,
        )
    }

    fn start_in(
        dirs: [tempfile::TempDir; 2],
        main: Env,
        utxo: Env,
        peers: Vec<SocketAddr>,
        genesis: BlockHash,
        last_height: Option<usize>,
    ) -> Self {
        let (events, up_to_date) = mpsc::unbounded_channel();
        let (shutdown, stopped) = oneshot::channel();

        let config = Config {
            peers,
            magic: MAGIC,
            genesis,
            window: 4,
            min_peers: ingest::multi_fetch::DEFAULT_PEERS,
            batch_txs: 5,
            last_height,
            memory: Memory::default(),
        };
        let task = tokio::spawn(follow(
            config,
            main.clone(),
            utxo.clone(),
            async move {
                let _ = stopped.await;
            },
            move |event| {
                if let Event::UpToDate { height } = event {
                    let _ = events.send(height);
                }
            },
        ));

        Self {
            up_to_date,
            shutdown,
            task,
            main,
            utxo,
            dirs,
        }
    }

    /// Waits until the index is at `height`, and returns how long it took.
    async fn wait_for(&mut self, height: usize) -> Duration {
        let start = Instant::now();
        tokio::time::timeout(Duration::from_secs(10), async {
            while self.up_to_date.recv().await.expect("still following") != height {}
        })
        .await
        .expect("the index catches up");
        start.elapsed()
    }

    fn hashes(&self) -> Vec<BlockHash> {
        let blocks = BlocksDb::open(&self.main).unwrap();
        let rtxn = self.main.read_txn().unwrap();
        blocks
            .entries(&rtxn)
            .unwrap()
            .map(|entry| BlockHash::from_byte_array(entry.unwrap().1.hash))
            .collect()
    }
}

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// Every row of every table of both environments.
fn rows(main: &Env, utxo: &Env) -> Vec<Rows> {
    let table = |env: &Env, name: &str| -> Rows {
        let wtxn = env.write_txn().unwrap();
        let db = env
            .create_databases_and_commit(wtxn, |opener, wtxn| {
                opener
                    .create_database::<Bytes, Bytes>(wtxn, Some(name))
                    .map(CommitOrAbort::<_, ()>::Commit)
            })
            .unwrap()
            .unwrap_commit();
        let rtxn = env.read_txn().unwrap();
        db.iter(&rtxn)
            .unwrap()
            .map(|entry| entry.map(|(key, value)| (key.to_vec(), value.to_vec())))
            .collect::<Result<_, _>>()
            .unwrap()
    };

    let mut rows: Vec<Rows> = [
        "blocks",
        "addr_dict",
        "links",
        "threads",
        "undo",
        "day_rollups",
        "addr_flags",
        "day_edges",
        "big_edge_txs",
    ]
    .map(|name| table(main, name))
    .into();
    rows.extend(["utxo", "state"].map(|name| table(utxo, name)));
    rows
}

fn hashes(blocks: &[Block]) -> Vec<BlockHash> {
    blocks.iter().map(Block::block_hash).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn new_blocks_are_indexed_within_a_second() {
    let blocks = chain(30);
    let node = FakeNode::start(&blocks[..20]);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(19).await;

    for len in 21..=25 {
        node.set_chain(&blocks[..len]);
        assert!(running.wait_for(len - 1).await < Duration::from_secs(1));
    }

    // One announcement for several blocks.
    node.set_chain(&blocks);
    running.wait_for(29).await;
    assert_eq!(running.hashes(), hashes(&blocks));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_connection_is_made_again() {
    let blocks = chain(12);
    let node = FakeNode::start(&blocks[..10]);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(9).await;

    // Nobody hears about this block.
    node.drop_connections();
    *node.blocks.lock().unwrap() = blocks[..11].to_vec();
    running.wait_for(10).await;

    node.set_chain(&blocks);
    running.wait_for(11).await;
    assert_eq!(running.hashes(), hashes(&blocks));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

/// `blocks` up to `at`, then `len` new blocks.
fn branch(blocks: &[Block], at: usize, len: u32) -> Vec<Block> {
    let mut branch = blocks[..=at].to_vec();
    for nonce in 0..len {
        let mut block = block(vec![coinbase(100 + nonce)]);
        block.header.prev_blockhash = branch.last().unwrap().block_hash();
        branch.push(block);
    }
    branch
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reorg_rolls_back_and_indexes_the_new_branch() {
    let blocks = chain(10);
    let node = FakeNode::start(&blocks);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(9).await;

    // Blocks 8 and 9 leave the chain, which goes on to 10.
    let other = branch(&blocks, 7, 3);
    node.set_chain(&other);
    running.wait_for(10).await;
    assert_eq!(running.hashes(), hashes(&other));

    // The same rows as an index that only ever saw the new branch.
    let fresh_node = FakeNode::start(&other);
    let fresh = Running::start_until(&fresh_node, blocks[0].block_hash(), Some(10));
    let (main, utxo) = (fresh.main.clone(), fresh.utxo.clone());
    tokio::time::timeout(Duration::from_secs(10), fresh.task)
        .await
        .expect("stops")
        .unwrap()
        .unwrap();
    assert_eq!(rows(&running.main, &running.utxo), rows(&main, &utxo));
    assert_coins_equal_balances(&running.main, &running.utxo);

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_asks_only_for_the_headers_after_the_index() {
    let blocks = chain(60);
    let node = FakeNode::start(&blocks[..50]);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(49).await;

    let longer = FakeNode::start(&blocks);
    let mut running = running.restart(&longer, blocks[0].block_hash()).await;
    running.wait_for(59).await;
    assert_eq!(longer.headers_sent.load(Ordering::Relaxed), 10);
    assert_eq!(running.hashes(), hashes(&blocks));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reorg_while_stopped_is_rolled_back_on_restart() {
    let blocks = chain(10);
    let node = FakeNode::start(&blocks);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(9).await;

    // Blocks 8 and 9 left the chain while it was stopped.
    let other = branch(&blocks, 7, 3);
    let moved = FakeNode::start(&other);
    let mut running = running.restart(&moved, blocks[0].block_hash()).await;
    running.wait_for(10).await;
    assert_eq!(running.hashes(), hashes(&other));
    assert_coins_equal_balances(&running.main, &running.utxo);

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_branch_without_more_work_is_ignored() {
    let blocks = chain(10);
    let node = FakeNode::start(&blocks);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(9).await;

    // As much work as ours: ours stays.
    node.set_chain(&branch(&blocks, 8, 1));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(running.hashes(), hashes(&blocks));

    // Nor after a restart, when the old branch is only in the index.
    let even = FakeNode::start(&branch(&blocks, 8, 1));
    let mut running = running.restart(&even, blocks[0].block_hash()).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(running.hashes(), hashes(&blocks));
    running.up_to_date.close();

    // More work: it is taken.
    let longer = branch(&blocks, 8, 2);
    let mut running = running.restart(&node, blocks[0].block_hash()).await;
    node.set_chain(&longer);
    running.wait_for(10).await;
    assert_eq!(running.hashes(), hashes(&longer));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn several_peers_are_followed_past_the_bad_ones() {
    let blocks = chain(100);
    let unused = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let node = FakeNode::start(&blocks[..90]);
    let drops = FakeNode::start_as(&blocks[..90], Behavior::DropsOnGetData);
    let genesis = blocks[0].block_hash();
    let mut running = Running::start_with(vec![unused, drops.addr, node.addr], genesis, None);
    running.wait_for(89).await;

    drops.set_chain(&blocks);
    node.set_chain(&blocks);
    running.wait_for(99).await;
    assert_eq!(running.hashes(), hashes(&blocks));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_header_peer_is_left_for_another() {
    let blocks = chain(30);
    let slow = FakeNode::start_as(&blocks, Behavior::SlowHeaders);
    let node = FakeNode::start(&blocks);
    let genesis = blocks[0].block_hash();
    let mut running = Running::start_with(vec![slow.addr, node.addr], genesis, None);

    let took = running.wait_for(29).await;
    assert!(took < Duration::from_secs(8), "{took:?}");
    assert_eq!(running.hashes(), hashes(&blocks));

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_far_behind_is_left_and_a_deep_reorg_stops() {
    // More blocks than have undo records.
    let blocks = chain(150);
    let node = FakeNode::start(&blocks);
    let mut running = Running::start(&node, blocks[0].block_hash());
    running.wait_for(149).await;

    // An honest peer on the same chain, far behind: less work, left.
    let behind = FakeNode::start(&blocks[..30]);
    let running = running.restart(&behind, blocks[0].block_hash()).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!running.task.is_finished());
    assert_eq!(running.hashes(), hashes(&blocks));

    // More work, but further back than the undo records: it stops.
    let deep = FakeNode::start(&branch(&blocks, 20, 140));
    let running = running.restart(&deep, blocks[0].block_hash()).await;
    let result = tokio::time::timeout(Duration::from_secs(10), running.task).await;
    assert!(matches!(
        result.expect("stops").unwrap(),
        Err(FollowError::Rollback(RollbackError::TooDeep { height: 49 }))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_last_height_ends_the_run() {
    let blocks = chain(12);
    let node = FakeNode::start(&blocks);

    for (last_height, indexed) in [(7, 8), (11, 12), (50, 12)] {
        let running = Running::start_until(&node, blocks[0].block_hash(), Some(last_height));
        let main = running.main.clone();
        let result = tokio::time::timeout(Duration::from_secs(10), running.task).await;
        result.expect("stops").unwrap().unwrap();

        let blocks_db = BlocksDb::open(&main).unwrap();
        let rtxn = main.read_txn().unwrap();
        assert_eq!(blocks_db.entries(&rtxn).unwrap().count(), indexed);
    }
}

#[tokio::test]
async fn the_first_connection_must_succeed() {
    let unused = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let node = FakeNode::at(unused);
    let running = Running::start(&node, BlockHash::all_zeros());
    assert!(matches!(
        running.task.await.unwrap(),
        Err(FollowError::Connect(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_from_another_version_is_refused_before_anything() {
    let dirs = [(); 2].map(|()| tempfile::tempdir().unwrap());
    let main = index::open_env(dirs[0].path()).unwrap();
    let utxo = index::utxo::open_env(dirs[1].path()).unwrap();
    let rollups = index::rollups::RollupsDb::open(&main).unwrap();
    let mut wtxn = main.write_txn().unwrap();
    rollups
        .set_mark(
            &mut wtxn,
            &codec::records::rollups::RollupMark {
                day: codec::records::rollups::Day(14_247),
                height: codec::primitives::Height(0),
            },
        )
        .unwrap();
    wtxn.commit().unwrap();
    let before = rows(&main, &utxo);

    // Nobody listens there: the refusal comes before any connection.
    let unused = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let running = Running::start_in(dirs, main, utxo, vec![unused], BlockHash::all_zeros(), None);
    assert!(matches!(
        running.task.await.unwrap(),
        Err(FollowError::Resume(ingest::sync::ResumeError::Outdated))
    ));
    assert_eq!(rows(&running.main, &running.utxo), before);
}

/// Calls the regtest fixture's RPC and returns the raw JSON `result`.
fn rpc(method: &str, params: &str) -> String {
    use std::io::{Read, Write};

    let body = format!(r#"{{"jsonrpc":"1.0","id":0,"method":"{method}","params":[{params}]}}"#);
    let mut stream = std::net::TcpStream::connect("127.0.0.1:18443").unwrap();
    // satoscope:satoscope, from docker-compose.yml.
    write!(
        stream,
        "POST / HTTP/1.0\r\nAuthorization: Basic c2F0b3Njb3BlOnNhdG9zY29wZQ==\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();

    let result = reply.split(r#""result":"#).nth(1).expect("a result");
    let end = result.find(r#","error":"#).expect("an error field");
    assert!(result[end..].starts_with(r#","error":null"#), "{reply}");
    result[..end].trim_matches('"').to_string()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the regtest fixture peer on 127.0.0.1:18444, and changes its chain"]
async fn a_regtest_reorg_is_rolled_back() {
    // Run with: cargo test -p ingest --test follow -- --ignored a_regtest
    let peer: SocketAddr = "127.0.0.1:18444".parse().unwrap();
    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).block_hash();
    // Each call pays to a script of its own, so that no block it mines is
    // one that was mined and invalidated before.
    let mine = |blocks: u32| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let script = format!("10{nanos:032x}");
        let info = rpc("getdescriptorinfo", &format!(r#""raw({script})""#));
        let checksum = info.split(r#""checksum":""#).nth(1).unwrap();
        let descriptor = format!("raw({script})#{}", &checksum[..8]);
        rpc(
            "generatetodescriptor",
            &format!(r#"{blocks},"{descriptor}""#),
        );
    };

    mine(2);
    let tip: usize = rpc("getblockcount", "").parse().unwrap();
    let mut running = Running::start_with(vec![peer], genesis, None);
    running.wait_for(tip).await;

    // The last two blocks leave the chain, three new ones replace them.
    let left = rpc("getblockhash", &(tip - 1).to_string());
    rpc("invalidateblock", &format!(r#""{left}""#));
    mine(3);
    running.wait_for(tip + 1).await;

    let fresh = Running::start_with(vec![peer], genesis, Some(tip + 1));
    let (main, utxo) = (fresh.main.clone(), fresh.utxo.clone());
    tokio::time::timeout(Duration::from_secs(30), fresh.task)
        .await
        .expect("stops")
        .unwrap()
        .unwrap();
    assert_eq!(rows(&running.main, &running.utxo), rows(&main, &utxo));

    // Bitcoin's coin set leaves out the genesis coin, which can never be
    // spent. The fixture has no `OP_RETURN` with an amount and no script
    // over 10,000 bytes, which it would also leave out.
    assert_rollups_match_links(&running.main);
    let (coins, balances) = coins_and_balances(&running.main, &running.utxo);
    assert_eq!(coins, balances);
    let info = rpc("gettxoutsetinfo", "");
    let total = info
        .split(r#""total_amount":"#)
        .nth(1)
        .and_then(|rest| rest.split([',', '}']).next())
        .expect("a total_amount");
    assert_eq!(balances, sats(total) + 5_000_000_000, "{info}");

    running.shutdown.send(()).unwrap();
    running.task.await.unwrap().unwrap();
}

/// Satoshis in a decimal amount of bitcoin, as RPC writes them.
fn sats(btc: &str) -> u64 {
    let (whole, fraction) = btc.split_once('.').unwrap_or((btc, ""));
    let fraction = format!("{fraction:0<8}");

    whole.parse::<u64>().unwrap() * 100_000_000 + fraction[..8].parse::<u64>().unwrap()
}
