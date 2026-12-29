//! Raw blocks served by fake peers make, through the whole program, the
//! answers worked out from the blocks themselves.

mod common;

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bitcoin::hashes::{Hash, sha256};
use bitcoin::p2p::Magic;
use bitcoin::{Amount, Block, BlockHash, OutPoint, ScriptBuf, Transaction};
use codec::primitives::{AddrId, Height};
use codec::records::rollups::{Day, Level};
use codec::records::utxo::UtxoKey;
use common::engine::assert_answers;
use common::node::{Behavior, FakeNode};
use common::{Random, block, coinbase, op_return, outpoint, script, tx_paying};
use engine::Reader;
use ingest::command::{EngineArgs, Typed, engine_args, regroup_args};
use ingest::follow::{Config, Event, FollowError, Grouped, follow_engine, regroup_engine};
use ingest::memory::Memory;
use ingest::store_digest::{Cut, engine_state, hash_engine};
use tokio::sync::{mpsc, oneshot};

/// The last block of the part that both branches share.
const FORK: u32 = 400;

/// Where the first run of the engine stops, part way.
const PART: usize = 200;

/// An hour between blocks, so the chain spans weeks, and every seventh
/// block two hours back in time.
fn time(height: u32) -> u32 {
    let time = 1_231_006_505 + height * 3_600;
    if height % 7 == 6 { time - 7_200 } else { time }
}

/// The coinbase of a block, with 50 coins to spend.
fn subsidy(number: u32) -> Transaction {
    let mut tx = coinbase(number);
    tx.output[1].value = Amount::from_sat(5_000_000_000);
    tx
}

/// Adds the block at `height` to the chain.
fn mine(chain: &mut Vec<Block>, txs: Vec<Transaction>) {
    let mut next = block(txs);
    next.header.time = time(u32::try_from(chain.len()).unwrap());
    if let Some(previous) = chain.last() {
        next.header.prev_blockhash = previous.block_hash();
    }
    chain.push(next);
}

/// Pays `coin` to `outputs`, 1 satoshi each, and the rest to the first.
fn pay(coin: (OutPoint, u64), more: &[(OutPoint, u64)], outputs: Vec<ScriptBuf>) -> Transaction {
    let inputs: Vec<OutPoint> = std::iter::once(&coin)
        .chain(more)
        .map(|&(outpoint, _)| outpoint)
        .collect();
    let total: u64 = coin.1 + more.iter().map(|&(_, amount)| amount).sum::<u64>();
    let count = u64::try_from(outputs.len()).unwrap();
    let outputs = outputs
        .into_iter()
        .enumerate()
        .map(|(number, script)| {
            let amount = if number == 0 { total - (count - 1) } else { 1 };
            (script, amount)
        })
        .collect();

    tx_paying(&inputs, outputs)
}

/// The coins of a transaction's outputs, `OP_RETURN` ones left out.
fn made(tx: &Transaction) -> Vec<(OutPoint, u64)> {
    (0..)
        .zip(&tx.output)
        .filter(|(_, output)| !output.script_pubkey.is_op_return())
        .map(|(vout, output)| (outpoint(tx, vout), output.value.to_sat()))
        .collect()
}

/// The shared blocks, and the coins they leave unspent. Blocks spend coins
/// made in them, pay old and new scripts, and have `OP_RETURN` outputs. The
/// coinbase of height 5 is mined again at height 50, its coin unspent.
fn shared() -> (Vec<Block>, Vec<(OutPoint, u64)>) {
    let mut random = Random(11);
    let mut chain = Vec::new();
    let mut coins: Vec<(OutPoint, u64)> = Vec::new();
    let mut fresh = 0_u16;

    for height in 0..=FORK {
        let base = subsidy(if height == 50 { 5 } else { height });
        let mut txs = vec![base.clone()];
        if height != 5 && height != 50 {
            coins.extend(made(&base));
        }
        for _ in 0..random.below(5) {
            // A coin with little in it cannot pay several outputs.
            let spendable: Vec<usize> = (0..coins.len()).filter(|&at| coins[at].1 > 4).collect();
            if spendable.is_empty() {
                break;
            }
            // Often the newest, which the same block may have made.
            let at = if random.below(3) == 0 {
                *spendable.last().unwrap()
            } else {
                spendable[random.below(spendable.len())]
            };
            let coin = coins.remove(at);
            let more: Vec<_> = (0..random.below(3).min(coins.len()))
                .map(|_| coins.remove(random.below(coins.len())))
                .collect();
            let mut outputs: Vec<ScriptBuf> = (0..=random.below(3))
                .map(|_| {
                    if random.below(4) == 0 {
                        fresh += 1;
                        let [high, low] = fresh.to_be_bytes();
                        script(&[b'n', high, low])
                    } else {
                        script(&[b'a', u8::try_from(random.below(60)).unwrap()])
                    }
                })
                .collect();
            if random.below(5) == 0 {
                outputs.push(op_return());
            }
            // `OP_RETURN` comes last, so the first output takes the rest.
            let payment = pay(coin, &more, outputs);
            coins.extend(made(&payment));
            txs.push(payment);
        }
        mine(&mut chain, txs);
    }

    (chain, coins)
}

/// `len` blocks after the shared ones. The block at `at` of them also pays
/// the coin of its number to the script of its name.
fn branch(
    shared: &[Block],
    coins: &[(OutPoint, u64)],
    len: u32,
    nonce: u32,
    pays: &[(u32, &[u8])],
) -> Vec<Block> {
    let mut chain = shared.to_vec();
    let mut coins = coins.iter().filter(|coin| coin.1 > 4);
    for at in 0..len {
        let height = u32::try_from(chain.len()).unwrap();
        let mut txs = vec![subsidy(height + nonce)];
        for &(block, name) in pays {
            if block == at {
                let coin = *coins.next().unwrap();
                txs.push(pay(coin, &[], vec![script(name)]));
            }
        }
        mine(&mut chain, txs);
    }
    chain
}

struct Running {
    up_to_date: mpsc::UnboundedReceiver<usize>,
    /// The heights of the saves.
    saved: mpsc::UnboundedReceiver<u32>,
    shutdown: oneshot::Sender<()>,
    /// What the run ends with: the engine's also says what it grouped.
    task: tokio::task::JoinHandle<Result<Option<Grouped>, FollowError>>,
}

impl Running {
    fn start(
        dir: &Path,
        peers: Vec<SocketAddr>,
        genesis: BlockHash,
        last_height: Option<usize>,
        memory: Memory,
    ) -> Self {
        let (events, up_to_date) = mpsc::unbounded_channel();
        let (on_save, saved) = mpsc::unbounded_channel();
        let (shutdown, stopped) = oneshot::channel::<()>();
        let config = Config {
            peers,
            magic: Magic::REGTEST,
            genesis,
            window: 4,
            min_peers: ingest::multi_fetch::DEFAULT_PEERS,
            batch_txs: 5,
            save_every: None,
            last_height,
            memory,
        };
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

        let dir = dir.to_path_buf();
        let task =
            tokio::spawn(async move { follow_engine(config, &dir, None, stopped, on_event).await });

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

    /// Waits for a run that has a last height to end by itself.
    async fn end(self) -> Option<Grouped> {
        tokio::time::timeout(Duration::from_secs(60), self.task)
            .await
            .expect("the run ends")
            .unwrap()
            .unwrap()
    }
}

/// Panics unless nothing of `left` is found that `taken` does not have.
fn assert_gone(dir: &Path, left: &[Block], taken: &[Block]) {
    let reader = Reader::open(dir, 1 << 30).unwrap();
    let kept = testkit::chain::Expected::of(taken);
    let mut scripts = 0;
    for tx in left.iter().flat_map(|block| &block.txdata) {
        let txid = tx.compute_txid().to_byte_array();
        for (vout, output) in (0..).zip(&tx.output) {
            let script_hash = sha256::Hash::hash(output.script_pubkey.as_bytes()).to_byte_array();
            if !kept.addresses.contains(&script_hash) {
                assert_eq!(reader.addr_id(&script_hash).unwrap(), None);
                scripts += 1;
            }
            if !kept.coins.contains_key(&(txid, vout)) {
                let key = UtxoKey { txid, vout };
                assert_eq!(reader.coin(&key).unwrap(), None, "coin {key:?}");
            }
        }
    }
    assert!(scripts > 0, "the branch left has a script of its own");
}

/// Follows `chain`, then `reorg`, which leaves some of it.
async fn follow_both_branches(dir: &Path, chain: &[Block], reorg: &[Block]) {
    let node = FakeNode::start(chain);
    let mut running = Running::start(
        dir,
        vec![node.addr],
        chain[0].block_hash(),
        None,
        Memory::default(),
    );
    running.wait_for(chain.len() - 1).await;
    node.set_chain(reorg);
    running.wait_for(reorg.len() - 1).await;
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_engine_answers_what_the_blocks_say() {
    let (shared, coins) = shared();
    // After the fork, the branch left pays `x`, a new address. The branch
    // taken gives its id to `y`, and pays `x` later, which needs a new one.
    let left = branch(&shared, &coins, 10, 1_000, &[(0, b"x"), (3, b"z")]);
    let taken = branch(&shared, &coins, 15, 2_000, &[(0, b"y"), (5, b"x")]);
    let genesis = shared[0].block_hash();

    // The engine first stops part way, with two peers and the smallest RAM
    // limit, then goes on where it stopped.
    let dir = tempfile::tempdir().unwrap();
    let engine = dir.path();
    let nodes = [FakeNode::start(&left), FakeNode::start(&left)];
    let peers = nodes.iter().map(|node| node.addr).collect();
    let small = Memory::new(1, None, None).unwrap();
    Running::start(engine, peers, genesis, Some(PART), small)
        .end()
        .await;
    let part = Reader::open(dir.path(), 1 << 30).unwrap();
    assert_eq!(
        part.tip().unwrap(),
        Some(Height(u32::try_from(PART).unwrap()))
    );
    drop(part);
    follow_both_branches(engine, &left, &taken).await;

    // A run that reaches its last block also writes the days that have
    // closed, and groups the addresses.
    let node = FakeNode::start(&taken);
    // The last block of a grouping is 101 below the tip.
    let through = u32::try_from(taken.len() - 1 - 101).unwrap();
    for again in [false, true] {
        let grouped = Running::start(
            engine,
            vec![node.addr],
            genesis,
            Some(taken.len() - 1),
            Memory::default(),
        )
        .end()
        .await;
        match grouped.unwrap() {
            Grouped::New {
                through: to,
                coinjoin_min,
                ..
            } if !again => assert_eq!((to, coinjoin_min), (through, 5)),
            Grouped::Unchanged(to) if again => assert_eq!(to, through),
            other => panic!("{other:?}"),
        }
        assert_answers(dir.path(), &taken);
        assert_gone(dir.path(), &left, &taken);
    }
    let reader = Reader::open(dir.path(), 1 << 30).unwrap();
    assert!(reader.grouping().unwrap().is_some());
}

/// The groups of an engine folder: the last block grouped, the group of each
/// address, and what the groups did each day of `chain`.
fn groups(dir: &Path, chain: &[Block]) -> impl PartialEq + std::fmt::Debug + use<> {
    let mut reader = Reader::open(dir, 1 << 30).unwrap();
    let ids = reader.next_addr_id().unwrap().0;
    let (listed, groups) = reader.grouping().unwrap().expect("grouped");
    let through = listed.through;
    let of: Vec<AddrId> = (0..ids)
        .map(|id| groups.group_of(AddrId(id)).unwrap())
        .collect();
    let days: BTreeSet<u32> = chain
        .iter()
        .map(|block| block.header.time / 86_400)
        .collect();
    let did: Vec<_> = days
        .into_iter()
        .map(|day| {
            let rows = reader.group_bucket(Level::Day, Day(day)).unwrap();
            rows.expect("grouped")
                .map(Result::unwrap)
                .collect::<Vec<_>>()
        })
        .collect();

    (through, of, did)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_stopped_by_ctrl_c_is_finished_by_the_same_command() {
    let (shared, coins) = shared();
    let chain = branch(&shared, &coins, 15, 1_000, &[(0, b"x")]);
    let genesis = chain[0].block_hash();
    let last = chain.len() - 1;
    let node = FakeNode::start(&chain);
    let run =
        |dir: &Path, peer| Running::start(dir, vec![peer], genesis, Some(last), Memory::default());

    let whole = tempfile::tempdir().unwrap();
    run(whole.path(), node.addr).end().await;

    // The same, stopped after its first save.
    let dir = tempfile::tempdir().unwrap();
    let slow = FakeNode::start_as(&chain, Behavior::Paced(20));
    let mut stopped = run(dir.path(), slow.addr);
    stopped.saved.recv().await.expect("a save");
    stopped.stop().await;
    let part = Reader::open(dir.path(), 1 << 30).unwrap();
    let tip = part.tip().unwrap().expect("saved");
    assert!((tip.0 as usize) < last, "stopped part way, at {}", tip.0);
    assert!(part.grouping().unwrap().is_none());
    drop(part);

    let grouped = run(dir.path(), node.addr).end().await;
    assert!(matches!(grouped, Some(Grouped::New { .. })), "{grouped:?}");
    // Blocks, addresses, coins, day counts, links and miner tags.
    assert_answers(dir.path(), &chain);
    assert_eq!(groups(dir.path(), &chain), groups(whole.path(), &chain));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_says_once_how_it_shares_the_limit() {
    let (shared, _) = shared();
    let node = FakeNode::start(&shared);
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        peers: vec![node.addr],
        magic: Magic::REGTEST,
        genesis: shared[0].block_hash(),
        window: 4,
        min_peers: 1,
        batch_txs: 500,
        save_every: None,
        last_height: Some(shared.len() - 1),
        memory: Memory::default(),
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let events = Arc::clone(&seen);
    let on_event = move |event: Event<'_>| match event {
        Event::Opened(_) => events.lock().unwrap().push("opened"),
        Event::Connected { .. } => events.lock().unwrap().push("connected"),
        _ => {}
    };
    let never = std::future::pending::<()>();
    follow_engine(config, dir.path(), None, never, on_event)
        .await
        .unwrap();
    assert_eq!(*seen.lock().unwrap(), ["opened", "connected"]);
}

/// Runs what `sync` read of its command against the fake peer, whose
/// chain has a genesis block of its own, and says what the run grouped and
/// which `CoinJoin` limit it said it kept.
async fn run_command(args: &EngineArgs, chain: &[Block]) -> (Option<Grouped>, Vec<(u32, u32)>) {
    let config = Config {
        peers: vec![args.addr.parse().unwrap()],
        magic: args.network.magic(),
        genesis: chain[0].block_hash(),
        window: args.window,
        min_peers: args.peers,
        batch_txs: usize::try_from(args.batch_txs.unwrap()).unwrap(),
        save_every: None,
        last_height: args.last_height,
        memory: Memory::new(args.memory_gb, None, args.batch_txs).unwrap(),
    };
    let kept = Arc::new(Mutex::new(Vec::new()));
    let told = Arc::clone(&kept);
    let on_event = move |event: Event<'_>| {
        if let Event::CoinJoinKept { asked, stored } = event {
            told.lock().unwrap().push((asked, stored));
        }
    };
    let never = std::future::pending::<()>();
    let grouped = tokio::time::timeout(
        Duration::from_secs(60),
        follow_engine(config, &args.folder, args.coinjoin_min, never, on_event),
    )
    .await
    .expect("the run ends")
    .unwrap();
    let kept = kept.lock().unwrap().clone();

    (grouped, kept)
}

/// The `sync` of what is `typed`, with the config file under `home`.
fn command(typed: Typed, home: &Path) -> EngineArgs {
    engine_args(typed, Some(home)).unwrap().0
}

/// The hash of every table of an engine folder.
fn hashes(dir: &Path) -> impl PartialEq + std::fmt::Debug + use<> {
    let mut reader = Reader::open(dir, 1 << 30).unwrap();
    let cut = Cut::of(&engine_state(&reader).unwrap());
    hash_engine(&mut reader, &cut).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_from_the_config_file_is_the_run_typed_in_full() {
    let (shared, coins) = shared();
    let chain = branch(&shared, &coins, 15, 1_000, &[(0, b"x")]);
    let last = (chain.len() - 1).to_string();
    let node = FakeNode::start(&chain);
    let peer = node.addr.to_string();
    let home = tempfile::tempdir().unwrap();
    let file = ingest::config::path(home.path());
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    let write = |limit: u32| {
        let text = format!(
            "window = 4\nfolder = \"~/from-file\"\nnetwork = \"regtest\"\n\
             last_height = {last}\nmemory_gb = 1\nbatch_txs = 5\npeers = 1\n\
             coinjoin_min = {limit}\n"
        );
        std::fs::write(&file, text).unwrap();
    };

    // The address typed, the rest from the file.
    let addressed = Typed {
        addr: Some(peer.clone()),
        ..Typed::default()
    };
    write(2);
    let from_file = command(addressed.clone(), home.path());
    let (grouped, kept) = run_command(&from_file, &chain).await;
    assert!(
        matches!(
            grouped,
            Some(Grouped::New {
                coinjoin_min: 2,
                ..
            })
        ),
        "{grouped:?}"
    );
    assert_eq!(kept, []);

    // Typed in full, with no file: the default limit.
    let folder = home.path().join("typed");
    let in_full = Typed {
        window: Some("4".to_owned()),
        folder: Some(folder.display().to_string()),
        network: Some("regtest".to_owned()),
        last_height: Some(last.clone()),
        memory: Some("1".to_owned()),
        batch_txs: Some("5".to_owned()),
        peers: Some("1".to_owned()),
        ..addressed.clone()
    };
    let nowhere = tempfile::tempdir().unwrap();
    run_command(&command(in_full, nowhere.path()), &chain).await;
    assert_ne!(
        groups(&from_file.folder, &chain),
        groups(&folder, &chain),
        "the chain has no transaction that the two limits tell apart"
    );

    // Another limit in the file: the groups are kept, and it is said.
    let before = hashes(&from_file.folder);
    write(5);
    let asked = command(addressed.clone(), home.path());
    let (grouped, kept) = run_command(&asked, &chain).await;
    assert!(
        matches!(grouped, Some(Grouped::Unchanged(_))),
        "{grouped:?}"
    );
    assert_eq!(kept, [(5, 2)]);
    assert_eq!(hashes(&from_file.folder), before);

    // `regroup` finds the folder to be the engine's.
    let typed = Typed {
        folder: Some(asked.folder.display().to_string()),
        ..Typed::default()
    };
    regroup_args(typed, Some(home.path())).unwrap();

    // `regroup` makes them with it, and then every table is as typed.
    let memory = Memory::new(1, None, None).unwrap();
    let grouped = regroup_engine(&asked.folder, &memory, asked.coinjoin_min).unwrap();
    assert!(
        matches!(
            grouped,
            Grouped::New {
                coinjoin_min: 5,
                ..
            }
        ),
        "{grouped:?}"
    );
    assert_eq!(hashes(&from_file.folder), hashes(&folder));
    let again = regroup_engine(&asked.folder, &memory, None).unwrap();
    assert!(matches!(again, Grouped::Unchanged(_)), "{again:?}");
}
