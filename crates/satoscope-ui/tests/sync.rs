//! The sync the window runs, against a fake peer on this machine, and the
//! loader that reads what it saves. No window is opened.

#[path = "../../ingest/tests/common/mod.rs"]
mod common;

use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bitcoin::{Block, Network};
use common::engine::linked;
use common::node::{Behavior, FakeNode};
use common::{block, coinbase};
use engine::{Height, Reader};
use ingest::command::EngineArgs;
use satoscope_ui::load::{Loader, Update};
use satoscope_ui::status::Status;
use satoscope_ui::syncer::{Plan, Shared, Syncer};

/// Far more than anything here takes: only a hang reaches it.
const WAIT: Duration = Duration::from_secs(60);

const RAM: u64 = 1 << 30;

/// A regtest chain of `len` blocks, the genesis block first.
fn chain(len: u32) -> Vec<Block> {
    let mut blocks = vec![bitcoin::constants::genesis_block(Network::Regtest)];
    blocks.extend((1..len).map(|height| block(vec![coinbase(height)])));

    linked(blocks)
}

/// The settings of a sync from `node` into `folder`.
fn plan(node: &FakeNode, folder: &Path, last_height: Option<usize>) -> Plan {
    Plan {
        args: EngineArgs {
            addr: node.addr.to_string(),
            window: 16,
            folder: folder.to_owned(),
            network: Network::Regtest,
            last_height,
            memory_gb: 2,
            batch_txs: None,
            peers: 1,
            coinjoin_min: None,
        },
        memory_gb: 1,
    }
}

/// A sync and what the window would hear of it.
struct Run {
    syncer: Syncer,
    status: Shared,
    wakes: Receiver<()>,
}

impl Run {
    fn start(plan: Plan) -> Self {
        let status = Arc::new(Mutex::new(Status::new(plan.args.last_height)));
        let (wake, wakes) = mpsc::channel();
        let syncer = Syncer::spawn(plan, status.clone(), move || {
            let _ = wake.send(());
        });

        Self {
            syncer,
            status,
            wakes,
        }
    }

    fn line(&self) -> String {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .line()
    }

    /// Looks at the sync each time it wakes, as the window does, until `done`.
    /// A change that wakes nobody is never seen.
    fn until(&self, done: impl Fn(&Self) -> bool) -> String {
        let start = Instant::now();
        while !done(self) {
            let woken = self.wakes.recv_timeout(WAIT);
            assert!(
                woken.is_ok() && start.elapsed() < WAIT,
                "still waiting at: {}",
                self.line()
            );
        }

        self.line()
    }

    /// The line once the thread has ended.
    fn end(&self) -> String {
        self.until(|run| run.syncer.ended())
    }
}

/// How many blocks a loader reads from `folder`, once it has at least `least`.
fn loaded(folder: &Path, least: usize) -> usize {
    let (send, updates) = mpsc::channel();
    let _loader = Loader::spawn(folder.to_owned(), RAM, send, || {});
    let mut blocks = 0;
    while blocks < least {
        match updates.recv_timeout(WAIT).expect("blocks to load") {
            Update::Blocks(batch) => blocks += batch.len(),
            Update::Reset => blocks = 0,
            // Nothing here asks for a scope or a path.
            Update::Waiting(_)
            | Update::Reading { .. }
            | Update::Scope { .. }
            | Update::Outgoing { .. }
            | Update::Busy { .. }
            | Update::Path { .. }
            | Update::Restored(_)
            | Update::Mark { .. }
            | Update::Card(_)
            | Update::Search { .. }
            | Update::Text { .. }
            | Update::Txid { .. }
            | Update::TextTrouble(_)
            | Update::Flows { .. }
            | Update::History { .. }
            | Update::Tree(_)
            | Update::More { .. } => {}
        }
    }

    blocks
}

/// The block the line says is being indexed.
fn block_of(line: &str) -> Option<u32> {
    let after = line.split("· block ").nth(1)?;

    after.split(" /").next()?.replace(',', "").parse().ok()
}

fn tip(folder: &Path) -> u32 {
    let reader = Reader::open(folder, RAM).unwrap();
    let Some(Height(tip)) = reader.tip().unwrap() else {
        panic!("nothing was saved");
    };

    tip
}

#[test]
fn it_follows_the_tip_and_the_loader_reads_its_saves() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("index");
    let node = FakeNode::start(&chain(30));
    let mut run = Run::start(plan(&node, &folder, None));

    let line = run.until(|run| run.line().starts_with("up to date"));
    assert_eq!(line, "up to date · block 29 / 29 · saved through 29");
    assert_eq!(loaded(&folder, 30), 30);
    assert!(!run.syncer.ended(), "it goes on following");

    run.syncer.stop();
    let line = run.end();
    assert!(line.starts_with("stopped · "), "{line}");
}

#[test]
fn a_stop_saves_what_is_indexed_and_ends() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("index");
    let node = FakeNode::start_as(&chain(3_000), Behavior::Paced(20));
    let mut run = Run::start(plan(&node, &folder, None));
    let line = run.until(|run| block_of(&run.line()).is_some_and(|at| at >= 100));
    let seen = block_of(&line).unwrap();

    run.syncer.stop();
    let line = run.end();

    assert!(line.starts_with("stopped · "), "{line}");
    let tip = tip(&folder);
    // The block the line named may not have been whole yet.
    assert!(tip + 1 >= seen, "saved through {tip}, was at block {seen}");
    assert!(tip < 2_999, "it stopped on the way: {tip}");
    assert!(line.ends_with(&format!("saved through {tip}")), "{line}");
}

#[test]
fn it_ends_by_itself_at_the_last_height() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("index");
    let node = FakeNode::start(&chain(30));
    let run = Run::start(plan(&node, &folder, Some(19)));

    let line = run.end();

    assert_eq!(line, "up to date · block 19 / 19 · saved through 19");
    assert_eq!(tip(&folder), 19);
    assert_eq!(loaded(&folder, 20), 20);
}

#[test]
fn a_second_writer_is_refused_and_the_first_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("index");
    let node = FakeNode::start(&chain(30));
    let mut first = Run::start(plan(&node, &folder, None));
    first.until(|run| run.line().starts_with("up to date"));

    let second = Run::start(plan(&node, &folder, None));
    let line = second.end();

    assert!(line.starts_with("failed: "), "{line}");
    assert!(line.ends_with("already has a writer"), "{line}");
    assert!(!first.syncer.ended());
    assert!(first.line().starts_with("up to date"), "{}", first.line());
    first.syncer.stop();
    first.end();
}

#[test]
fn a_wrong_setting_shows_why_and_makes_no_index() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("index");
    let node = FakeNode::start(&chain(2));
    let refused = |change: fn(&mut EngineArgs)| {
        let mut plan = plan(&node, &folder, None);
        change(&mut plan.args);
        let line = Run::start(plan).end();
        assert!(!folder.exists(), "{line}");

        line
    };

    let line = refused(|args| args.addr = "nonsense".to_owned());
    assert!(
        line.starts_with("failed: invalid peer address: nonsense"),
        "{line}"
    );
    let line = refused(|args| args.batch_txs = Some(0));
    assert!(
        line.starts_with("failed: the batch must hold at least one transaction"),
        "{line}"
    );
    // It says that the sync has only a part of what was entered.
    let line = refused(|args| args.batch_txs = Some(10_000_000_000));
    assert!(
        line.contains("(the sync has 1 GB of the memory entered"),
        "{line}"
    );
}
