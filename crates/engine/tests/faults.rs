//! The engine under crashes, refused writes and a full disk, against the
//! expected answers of a random chain with reorgs.
//!
//! A child process appends, saves and reorgs while a fault is injected. Right
//! after a failure, in that process, every read gives the right answer or an
//! error. Once it has ended, the folder opens on a state that was committed
//! no earlier than the last call that said it was durable, answers as the
//! model does for that chain, takes another reorg and the rest of the chain.
//! The days are written on their own thread meanwhile: those saved are whole,
//! and the others are written again. A reader that stays open through all of
//! it answers as one save or says it has to be refreshed.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::thread;
use std::time::Duration;

use bitcoin::Block;
use bitcoin::hashes::Hash;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksValue;
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::records::utxo::{UtxoKey, UtxoValue};
use engine::days::{Day, Level};
use engine::{Engine, Error, Reader};
use faults::{Change, Fault};
use logs::LogError;
use tempfile::TempDir;
use testkit::chain::{Expected, Step, generate};

/// A limit large enough that no buffer fills.
const AMPLE: u64 = 1 << 30;

/// The chain of this seed reorgs 1, 22, 6 and 100 blocks within 60 blocks of
/// the folder the child starts from.
const SEED: u64 = 3;
/// The blocks of that folder.
const START: usize = 110;
/// The blocks the child appends.
const APPENDS: usize = 60;

/// The variables the child reads.
const DIR: &str = "SATOSCOPE_ENGINE_FAULTS_DIR";
const RAM: &str = "SATOSCOPE_ENGINE_FAULTS_RAM";
/// Keeps blocks from landing while a save runs.
const NONE_LATE: &str = "SATOSCOPE_ENGINE_FAULTS_NONE_LATE";

/// One thing the child does.
enum Op {
    Append,
    /// A save that begins on another thread.
    StartSave,
    /// Waits for that save.
    Wait,
    Save,
    /// A reorg that takes this many blocks off.
    Cut(usize),
    /// A reorg that is too deep.
    Refused(usize),
}

/// The folder's chain, what the child does to it, and the chain after each of
/// those.
struct Scenario {
    start: Vec<Block>,
    ops: Vec<Op>,
    /// The chain before the first op, then after each.
    states: Vec<Vec<Block>>,
}

impl Scenario {
    /// Without `late`, no block lands while a save runs.
    fn new(late: bool) -> Self {
        let mut steps = generate(SEED).0.into_iter();
        let mut chain = Vec::new();
        while chain.len() < START {
            match steps.next().unwrap() {
                Step::Block(block) => chain.push(block),
                Step::Reorg(depth) => chain.truncate(chain.len() - depth),
                Step::Refused(_) => {}
            }
        }
        let start = chain.clone();

        let mut ops = Vec::new();
        let mut states = vec![chain.clone()];
        let mut appends = 0;
        while appends < APPENDS {
            let step = steps.next().unwrap();
            let mut added = Vec::new();
            match step {
                Step::Block(block) => {
                    chain.push(block);
                    appends += 1;
                    added.push(Op::Append);
                    if appends % 9 == 0 {
                        added.push(if late { Op::StartSave } else { Op::Save });
                    } else if appends % 9 == 4 && late {
                        added.push(Op::Wait);
                    } else if appends % 23 == 0 {
                        added.push(Op::Save);
                    }
                }
                Step::Reorg(depth) => {
                    // The reorg arrives while a save runs.
                    if late {
                        states.push(chain.clone());
                        ops.push(Op::StartSave);
                    }
                    chain.truncate(chain.len() - depth);
                    added.push(Op::Cut(depth));
                }
                Step::Refused(depth) => added.push(Op::Refused(depth)),
            }
            for op in added {
                states.push(chain.clone());
                ops.push(op);
            }
        }

        Self { start, ops, states }
    }
}

/// The id of the first new address of block `height`, which is also the
/// number of addresses before it.
fn addresses_before(chain: &Expected, height: usize) -> usize {
    chain
        .blocks
        .get(height)
        .map_or(chain.addresses.len(), |block| block.first_addr_id as usize)
}

fn append(engine: &mut Engine, chain: &Expected, height: usize) -> Result<(), Error> {
    let block = &chain.blocks[height];
    let coins = &chain.block_coins[height];
    engine.append(engine::Block {
        hash: block.hash,
        header_time: block.header_time,
        bits: 0x207f_ffff,
        links: &block.links,
        new_addresses: &chain.addresses
            [block.first_addr_id as usize..addresses_before(chain, height + 1)],
        created: &coins.created,
        spent: &coins.spent,
    })?;

    Ok(())
}

/// Appends the blocks of `chain` from `from` on.
fn extend(engine: &mut Engine, chain: &[Block], from: usize) -> Result<(), Error> {
    let expected = Expected::of(chain);
    for height in from..chain.len() {
        append(engine, &expected, height)?;
    }

    Ok(())
}

/// The reads an engine and a reader of its folder share.
trait Reads {
    fn blocks(&self) -> Result<u32, Error>;
    fn addresses(&self) -> Result<u32, Error>;
    fn id_of(&self, script_hash: &[u8; 32]) -> Result<Option<AddrId>, Error>;
    fn balance_of(&self, addr_id: AddrId) -> Result<u64, Error>;
    fn rows_of(&self, addr_id: AddrId) -> Result<Vec<(ThreadsKey, ThreadsValue)>, Error>;
    fn coin_of(&self, key: &UtxoKey) -> Result<Option<UtxoValue>, Error>;
    fn hash_at(&self, height: Height) -> Result<Option<[u8; 32]>, Error>;
    fn links_of(&self, height: Height, tx: TxIndex) -> Result<Option<LinksValue>, Error>;
}

macro_rules! reads {
    ($of:ty) => {
        impl Reads for $of {
            fn blocks(&self) -> Result<u32, Error> {
                Ok(self.tip()?.map_or(0, |tip| tip.0 + 1))
            }
            fn addresses(&self) -> Result<u32, Error> {
                Ok(self.next_addr_id()?.0)
            }
            fn id_of(&self, script_hash: &[u8; 32]) -> Result<Option<AddrId>, Error> {
                self.addr_id(script_hash)
            }
            fn balance_of(&self, addr_id: AddrId) -> Result<u64, Error> {
                self.balance(addr_id)
            }
            fn rows_of(&self, addr_id: AddrId) -> Result<Vec<(ThreadsKey, ThreadsValue)>, Error> {
                self.history(addr_id)
            }
            fn coin_of(&self, key: &UtxoKey) -> Result<Option<UtxoValue>, Error> {
                self.coin(key)
            }
            fn hash_at(&self, height: Height) -> Result<Option<[u8; 32]>, Error> {
                Ok(self.block(height)?.map(|record| record.hash))
            }
            fn links_of(&self, height: Height, tx: TxIndex) -> Result<Option<LinksValue>, Error> {
                self.links(height, tx)
            }
        }
    };
}

reads!(Engine);
reads!(Reader);

/// Every read answers as `chain`, or with an error that `may` allows.
fn check(engine: &impl Reads, chain: &[Block], may: impl Fn(&Error) -> bool) {
    macro_rules! read {
        ($read:expr, $wanted:expr, $($what:tt)*) => {
            match $read {
                Ok(got) => assert_eq!(got, $wanted, $($what)*),
                Err(error) => assert!(may(&error), "{error:?}"),
            }
        };
    }

    let chain_of = Expected::of(chain);
    let blocks = chain.len();
    let mut history = vec![Vec::new(); chain_of.addresses.len()];
    for (&(addr_id, height, tx_index), &balance) in &chain_of.history {
        history[addr_id as usize].push((height, tx_index, balance));
    }
    for (addr_id, wanted) in (0..).zip(history) {
        let script_hash = chain_of.addresses[addr_id as usize];
        let addr_id = AddrId(addr_id);
        read!(
            engine.id_of(&script_hash),
            Some(addr_id),
            "{addr_id:?} at {blocks}"
        );
        read!(
            engine.balance_of(addr_id),
            wanted.last().map_or(0, |row| row.2),
            "{addr_id:?} at {blocks}"
        );
        read!(
            engine.rows_of(addr_id).map(|rows| rows
                .into_iter()
                .map(|(key, value)| (key.height.0, key.tx_index.0, value.balance))
                .collect::<Vec<_>>()),
            wanted,
            "{addr_id:?} at {blocks}"
        );
    }

    let mut unspent = HashMap::new();
    let mut made = Vec::new();
    for coins in &chain_of.block_coins {
        unspent.extend(coins.created.iter().copied());
        made.extend(coins.created.iter().map(|&(key, _)| key));
        for (key, _) in &coins.spent {
            unspent.remove(key);
        }
    }
    for key in &made {
        read!(
            engine.coin_of(key),
            unspent.get(key).copied(),
            "at {blocks}"
        );
    }

    for (height, block) in (0..).zip(&chain_of.blocks) {
        let height = Height(height);
        read!(engine.hash_at(height), Some(block.hash), "{height:?}");
        for (tx_index, row) in (0..).zip(&block.links) {
            read!(
                engine.links_of(height, TxIndex(tx_index)),
                Some(row.clone()),
                "{height:?}"
            );
        }
    }
}

/// The tip and the next `addr_id` are those of `chain`.
fn check_counts(engine: &impl Reads, chain: &[Block]) {
    let blocks = engine.blocks().unwrap() as usize;
    assert_eq!(blocks, chain.len(), "the tip");
    let addresses = engine.addresses().unwrap() as usize;
    assert_eq!(
        addresses,
        Expected::of(chain).addresses.len(),
        "at {blocks}"
    );
}

/// Every read answers as `chain`.
fn check_all(engine: &impl Reads, chain: &[Block]) {
    check(engine, chain, |_| false);
    check_counts(engine, chain);
}

/// The days the folder holds are whole and as `chain` has them. With `all`,
/// every day that has closed is there; without, the last ones may be missing.
/// A reorg may have left a day that closed on the longer chain before it.
fn check_days(dir: &Path, chain: &[Block], all: bool) {
    let reader = Reader::open(dir, AMPLE).unwrap();
    let chain = Expected::of(chain);
    let tip = u32::try_from(chain.blocks.len() - 1).unwrap();
    let rows = chain.rollups(tip);
    let links = chain.edges(tip);
    assert!(links.big.is_empty(), "the chains have no big transaction");

    // The last day that has closed on this chain, and the one still open.
    let closed = chain
        .closed()
        .map(|height| chain.blocks[height as usize].day);
    let open = chain.blocks.last().unwrap().day;
    // The last day the folder holds, and the last block of it.
    let mut held = None;
    let mut missing = false;
    for day in chain.blocks[0].day..=open {
        let got: Vec<_> = reader
            .bucket(Level::Day, Day(day))
            .unwrap()
            .rows
            .iter()
            .map(|&(id, row)| (id.0, (row.as_input, row.as_output)))
            .collect();
        let wanted: Vec<_> = rows
            .range((day, 0)..(day + 1, 0))
            .map(|(&(_, id), &counts)| (id, counts))
            .collect();
        let got_links: Vec<_> = reader
            .edges(Level::Day, Day(day))
            .unwrap()
            .rows
            .iter()
            .map(|&((from, to), count)| ((from.0, to.0), count))
            .collect();
        let wanted_links: Vec<_> = links
            .counts
            .range((day, 0, 0)..(day + 1, 0, 0))
            .map(|(&(_, from, to), &count)| ((from, to), count))
            .collect();

        if got.is_empty() && got_links.is_empty() {
            if !wanted.is_empty() {
                assert!(
                    !all || Some(day) > closed,
                    "day {day} is missing, {closed:?} closed"
                );
                missing = true;
            }
            continue;
        }
        assert!(!missing, "a day before {day} is missing");
        assert!(day < open, "day {day} is still open");
        assert_eq!(got, wanted, "day {day}");
        assert_eq!(got_links, wanted_links, "the links of day {day}");
        held = Some(day);
    }

    let miners = held.map_or_else(Default::default, |day| {
        let height = (0..).zip(&chain.blocks).take_while(|(_, b)| b.day <= day);
        chain.miners(height.last().unwrap().0)
    });
    for (addr_id, _) in (0..).zip(&chain.addresses) {
        assert_eq!(
            reader.is_miner(AddrId(addr_id)).unwrap(),
            miners.contains(&addr_id),
            "address {addr_id}"
        );
    }
}

/// The height of the last block once `depth` blocks are off a chain of
/// `blocks`.
fn last_without(blocks: usize, depth: usize) -> Height {
    Height(u32::try_from(blocks - 1 - depth).unwrap())
}

/// Does the ops, saying on standard output after which of them the chain is
/// durable: op number `n` leaves state number `n + 1`. `done` is the state
/// reached.
fn run(engine: &mut Engine, scenario: &Scenario, done: &mut usize) -> Result<(), Error> {
    let mut saving = None;
    // What the blocks to append should give, made once for each stretch
    // without a reorg.
    let mut expected: Option<(usize, Expected)> = None;

    for (number, op) in scenario.ops.iter().enumerate() {
        let state = number + 1;
        let chain = &scenario.states[state];
        match op {
            Op::Append => {
                if expected.as_ref().is_none_or(|&(end, _)| end < state) {
                    let end = scenario.ops[state..]
                        .iter()
                        .position(|op| matches!(op, Op::Cut(_)))
                        .map_or(scenario.ops.len(), |next| state + next);
                    expected = Some((end, Expected::of(&scenario.states[end])));
                }
                append(engine, &expected.as_ref().unwrap().1, chain.len() - 1)?;
            }
            Op::StartSave => {
                engine.start_save()?;
                saving = Some(state);
            }
            Op::Wait => {
                engine.wait()?;
                if let Some(saved) = saving.take() {
                    println!("durable {saved}");
                }
            }
            Op::Save => {
                engine.save()?;
                println!("durable {state}");
            }
            Op::Cut(depth) => {
                engine.cut_to(last_without(chain.len() + depth, *depth))?;
                println!("durable {state}");
            }
            Op::Refused(depth) => match engine.cut_to(last_without(chain.len(), *depth)) {
                Ok(()) => panic!("a reorg of {depth} was taken"),
                Err(error) if injected(&error) => return Err(error),
                Err(_) => {}
            },
        }
        *done = state;
    }

    Ok(())
}

/// Whether an error comes from an injected fault: an input/output error or a
/// full disk.
fn injected(error: &Error) -> bool {
    let error = format!("{error:?}");

    error.contains("code: 5,") || error.contains("code: 28,")
}

/// What the engine answers once a child's ops are done, or one of its writes
/// `failed`: then every read refuses, the tip and the next `addr_id` too,
/// which would otherwise count a block half added.
fn check_after(engine: &Engine, chain: &[Block], failed: bool) {
    check(engine, chain, |_| failed);
    if failed {
        assert!(matches!(engine.tip(), Err(Error::Failed)), "the tip");
        assert!(
            matches!(engine.next_addr_id(), Err(Error::Failed)),
            "the next addr_id"
        );
    } else {
        check_counts(engine, chain);
    }
}

/// Run by the tests below, with faults injected.
#[test]
fn child_under_faults() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    // Nothing may hang, a paused engine whose save failed least of all.
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(120));
        eprintln!("the child hangs");
        std::process::exit(99);
    });
    let ram = std::env::var(RAM).unwrap().parse().unwrap();
    let scenario = Scenario::new(std::env::var_os(NONE_LATE).is_none());
    let mut engine = match Engine::open(Path::new(&dir), ram) {
        Err(error) if injected(&error) => return,
        engine => engine.unwrap(),
    };
    let mut done = 0;

    let failed = match run(&mut engine, &scenario, &mut done) {
        Ok(()) => false,
        Err(error) => {
            assert!(injected(&error), "{error:?}");
            true
        }
    };
    // Right after the failure, before anything is opened again. What was
    // refused is in no answer.
    check_after(&engine, &scenario.states[done], failed);
}

/// Every file under `dir`, with its path from there.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let bytes = fs::read(&path).unwrap();
                found.insert(path.strip_prefix(dir).unwrap().to_path_buf(), bytes);
            }
        }
    }

    found
}

fn copy(saved: &BTreeMap<PathBuf, Vec<u8>>) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in saved {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    dir
}

/// The folder the child starts from, saved often enough that the tables have
/// runs to merge.
fn start(scenario: &Scenario) -> BTreeMap<PathBuf, Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
    let expected = Expected::of(&scenario.start);
    for height in 0..scenario.start.len() {
        append(&mut engine, &expected, height).unwrap();
        // The last saves have blocks for the files.
        if height % 3 == 2 {
            engine.save().unwrap();
        }
    }
    engine.save().unwrap();
    drop(engine);

    files(dir.path())
}

/// Runs the child on `dir` with a fault.
fn child(dir: &Path, fault: Fault, ram: u64, late: bool) -> faults::Run {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "child_under_faults", "--nocapture"]);
    command.env(DIR, dir).env(RAM, ram.to_string());
    if !late {
        command.env(NONE_LATE, "1");
    }

    let run = faults::run(dir, fault, &mut command);
    assert!(
        run.status.success() || run.stopped(),
        "{fault:?}: {}",
        run.output
    );

    run
}

/// Runs the child on a copy of `saved` with a fault.
fn faulty(
    saved: &BTreeMap<PathBuf, Vec<u8>>,
    fault: Fault,
    ram: u64,
    late: bool,
) -> (TempDir, faults::Run) {
    let dir = copy(saved);
    let run = child(dir.path(), fault, ram, late);

    (dir, run)
}

/// The state the folder opens on: it was committed no earlier than the last
/// one said to be durable. With saves that begin on their own, any state from
/// there on may have been, at any length.
fn recovered<'a>(
    engine: &Engine,
    scenario: &'a Scenario,
    durable: usize,
    own_saves: bool,
) -> Option<&'a [Block]> {
    let blocks = engine.blocks().unwrap() as usize;
    let tip = engine.block(last_without(blocks, 0)).unwrap().unwrap().hash;

    (durable..scenario.states.len())
        .filter(|&state| {
            own_saves
                || state == durable
                || matches!(
                    scenario.ops[state - 1],
                    Op::StartSave | Op::Save | Op::Cut(_)
                )
        })
        .map(|state| scenario.states[state].as_slice())
        .filter(|chain| chain.len() == blocks || own_saves && chain.len() > blocks)
        .find(|chain| chain[blocks - 1].block_hash().to_byte_array() == tip)
        .map(|chain| &chain[..blocks])
}

/// Opens what the child left and checks it, then reorgs again and takes the
/// rest of the chain. `watch` is called after each thing it does.
fn recover(
    dir: &Path,
    run: &faults::Run,
    scenario: &Scenario,
    own_saves: bool,
    what: Fault,
    watch: &mut dyn FnMut(),
) {
    let durable = run
        .output
        .lines()
        .filter_map(|line| line.split_once("durable ")?.1.parse().ok())
        .max()
        .unwrap_or(0);
    let mut engine = Engine::open(dir, AMPLE).unwrap_or_else(|error| panic!("{what:?}: {error}"));
    let chain = recovered(&engine, scenario, durable, own_saves).unwrap_or_else(|| {
        panic!(
            "{what:?}: the {:?} blocks are no state from {durable} on",
            engine.tip().unwrap()
        )
    });
    check_all(&engine, chain);
    check_days(dir, chain, false);
    watch();

    // A reorg over to the chain the child ends with, or else of two blocks.
    let last = scenario.states.last().unwrap();
    let common = chain
        .iter()
        .zip(last)
        .take_while(|(one, other)| one == other)
        .count();
    let kept = if common < chain.len() {
        common
    } else {
        chain.len() - 2
    };
    let mut chain = chain.to_vec();
    match engine.cut_to(last_without(kept, 0)) {
        Ok(()) => {
            check_all(&engine, &chain[..kept]);
            watch();
            if common < chain.len() {
                chain.clone_from(last);
            }
            extend(&mut engine, &chain, kept).unwrap();
        }
        // The coins have those blocks already.
        Err(Error::Settled { .. }) => {}
        Err(error) => panic!("{what:?}: {error}"),
    }
    let from = chain.len();
    if last.starts_with(&chain) {
        chain.clone_from(last);
    }
    extend(&mut engine, &chain, from).unwrap();
    engine.finish_days().unwrap();
    engine.save().unwrap();
    drop(engine);
    watch();
    check_all(&Engine::open(dir, AMPLE).unwrap(), &chain);
    check_days(dir, &chain, true);
}

/// The least RAM limit the engine opens the folder with, and a little, so
/// that buffers fill, saves begin on their own and the blocks wait for them.
fn tight(saved: &BTreeMap<PathBuf, Vec<u8>>) -> u64 {
    let dir = copy(saved);
    let (mut refused, mut taken) = (0, AMPLE);
    while taken - refused > 4096 {
        let middle = refused + (taken - refused) / 2;
        match Engine::open(dir.path(), middle) {
            Ok(_) => taken = middle,
            Err(_) => refused = middle,
        }
    }

    // The need grows with the data: room for the blocks the child appends.
    taken + (1 << 20)
}

/// Runs `one` with 0, 1, 2 and so on, several at once, until one of them says
/// its fault came too late to be seen. Gives how many did see theirs. The
/// tests run beside each other, so each takes a quarter of the cores.
fn series(one: impl Fn(u64) -> bool + Sync) -> u64 {
    let next = AtomicU64::new(0);
    let past = AtomicU64::new(u64::MAX);
    thread::scope(|scope| {
        for _ in 0..thread::available_parallelism().map_or(1, |cores| cores.get().div_ceil(4)) {
            scope.spawn(|| {
                loop {
                    let number = next.fetch_add(1, Relaxed);
                    if number >= past.load(Relaxed) {
                        break;
                    }
                    if !one(number) {
                        past.fetch_min(number, Relaxed);
                    }
                }
            });
        }
    });

    past.into_inner()
}

/// Injects each fault of a series in turn, until one comes too late to be
/// seen.
fn each(own_saves: bool, fault: impl Fn(u64) -> Fault + Sync, seen: fn(&faults::Run) -> bool) {
    let scenario = Scenario::new(true);
    let saved = start(&scenario);
    let ram = if own_saves { tight(&saved) } else { AMPLE };

    let faults = series(|number| {
        let fault = fault(number + 1);
        let (dir, run) = faulty(&saved, fault, ram, true);
        recover(dir.path(), &run, &scenario, own_saves, fault, &mut || {});
        seen(&run)
    });
    assert!(faults > 50, "only {faults} faults");
}

#[test]
fn stopped_before_any_disk_change_the_engine_holds_what_was_durable() {
    each(false, Fault::StopBefore, faults::Run::stopped);
}

#[test]
fn stopped_while_saves_begin_on_their_own() {
    each(true, Fault::StopBefore, faults::Run::stopped);
}

#[test]
fn a_refused_disk_change_gives_no_wrong_answer() {
    each(false, Fault::Refuse, |run| {
        run.changes.contains(&Change::Refused)
    });
}

#[test]
fn a_refused_disk_change_ends_a_paused_engine_with_an_error() {
    each(true, Fault::Refuse, |run| {
        run.changes.contains(&Change::Refused)
    });
}

#[test]
fn a_disk_that_fills_gives_no_wrong_answer() {
    let scenario = Scenario::new(true);
    let saved = start(&scenario);

    for (ram, own_saves) in [(AMPLE, false), (tight(&saved), true)] {
        // Every byte near the start, then wider steps.
        let room = |number| (0..number).fold(0, |room: u64, _| room.saturating_add(room / 16 + 13));
        series(|number| {
            let fault = Fault::DiskFull(room(number));
            let (dir, run) = faulty(&saved, fault, ram, true);
            recover(dir.path(), &run, &scenario, own_saves, fault, &mut || {});
            run.changes.contains(&Change::Full)
        });
    }
}

/// The table files the list names, as paths from the engine's folder
/// (sections 2.1, 3.2 and 4 of `docs/engine-file-formats.md`).
fn table_files(list: &[u8]) -> Vec<PathBuf> {
    /// Takes `n` bytes off the front, as a number.
    fn number(bytes: &mut &[u8], n: usize) -> u64 {
        let (first, rest) = bytes.split_at(n);
        *bytes = rest;
        first
            .iter()
            .fold(0, |sum, &byte| sum << 8 | u64::from(byte))
    }
    fn part<'a>(bytes: &mut &'a [u8]) -> &'a [u8] {
        let len = usize::try_from(number(bytes, 4)).unwrap();
        let (first, rest) = bytes.split_at(len);
        *bytes = rest;
        first
    }
    fn table(mut section: &[u8], folder: &str, files: &mut Vec<PathBuf>) {
        if section.is_empty() {
            return;
        }
        let section = &mut section;
        // Version, shift and the next number.
        number(section, 13);
        for _ in 0..number(section, 4) {
            number(section, 4);
            for _ in 0..number(section, 4) {
                number(section, 4);
                for _ in 0..number(section, 4) {
                    let file = number(section, 8);
                    files.push(format!("tables/{folder}/{file:016x}.sorted").into());
                    number(section, 12);
                }
            }
        }
    }

    let mut list = &list[64..];
    let mut files = Vec::new();
    for _ in 0..number(&mut list, 4) {
        let id = number(&mut list, 1);
        // replay_from, and whether there is a keep_id, and it.
        number(&mut list, 9);
        let mut section = part(&mut list);
        match id {
            1 => table(section, "history", &mut files),
            2 => table(section, "addresses", &mut files),
            3 => {
                table(part(&mut section), "coins", &mut files);
                table(section, "balances", &mut files);
            }
            _ => panic!("part {id}"),
        }
    }

    files
}

#[test]
fn a_save_and_a_reorg_sync_in_the_order_a_power_cut_needs() {
    let scenario = Scenario::new(false);
    let (dir, run) = faulty(&start(&scenario), Fault::None, AMPLE, false);

    assert!(
        run.changes
            .iter()
            .any(|change| matches!(change, Change::Write(path) if path.ends_with("days.log"))),
        "no day was written"
    );
    // A day may be written while a save runs: the list names how much of
    // `days.log` it holds, at offset 56. A merge may be writing its file
    // too, which is no part of the commit until the list names it.
    run.assert_synced_around_listed("list", |list, path| {
        if path.ends_with("days.log") {
            return Some(u64::from_be_bytes(list[56..64].try_into().unwrap()));
        }
        let end = path.extension();
        let merged = end.is_some_and(|end| end == "sorted")
            && !table_files(list).iter().any(|file| path.ends_with(file));
        (merged || end.is_some_and(|end| end == "tmp")).then_some(0)
    });
    // The names were read right: the last list's files are all there.
    let named = table_files(&fs::read(dir.path().join("list")).unwrap());
    assert!(!named.is_empty(), "the list names no table file");
    for file in named {
        assert!(dir.path().join(&file).is_file(), "{}", file.display());
    }
    recover(dir.path(), &run, &scenario, false, Fault::None, &mut || {});
}

/// What a reader has to answer as: a chain that was saved, or nothing that
/// is wrong until it is refreshed.
fn check_reader(reader: &Reader, scenario: &Scenario, strays: &[[u8; 32]]) {
    let stale = |error: &Error| matches!(error, Error::Logs(LogError::Reorged));
    let tip = reader.tip().and_then(|tip| match tip {
        Some(tip) => Ok((tip.0 as usize, reader.block(tip)?.unwrap().hash)),
        None => panic!("a reader with no block"),
    });
    let (tip, hash) = match tip {
        Ok(tip) => tip,
        Err(error) => return assert!(stale(&error), "{error:?}"),
    };
    let chain = scenario
        .states
        .iter()
        .find(|chain| {
            chain
                .get(tip)
                .is_some_and(|block| block.block_hash().to_byte_array() == hash)
        })
        .unwrap_or_else(|| panic!("no chain has this block at {tip}"));
    let chain = &chain[..=tip];
    check(reader, chain, stale);
    match reader.next_addr_id() {
        Ok(got) => assert_eq!(got.0 as usize, Expected::of(chain).addresses.len()),
        Err(error) => assert!(stale(&error), "{error:?}"),
    }

    // Nothing from after its save.
    let known = Expected::of(chain).addresses;
    for script_hash in strays.iter().filter(|hash| !known.contains(hash)) {
        match reader.addr_id(script_hash) {
            Ok(got) => assert_eq!(got, None, "an address from after block {tip}"),
            Err(error) => assert!(stale(&error), "{error:?}"),
        }
    }
}

#[test]
fn a_reader_left_open_shows_a_whole_save_while_the_writer_stops_and_reopens() {
    let scenario = Scenario::new(true);
    let saved = start(&scenario);
    let strays = Expected::of(scenario.states.last().unwrap()).addresses;

    let faults = series(|number| {
        let fault = Fault::StopBefore(number + 1);
        let dir = copy(&saved);
        let mut reader = Reader::open(dir.path(), AMPLE).unwrap();
        // Once as it was, then as the writer has saved since.
        let mut watch = || {
            check_reader(&reader, &scenario, &strays);
            reader.refresh().unwrap();
            check_reader(&reader, &scenario, &strays);
        };
        let run = thread::scope(|scope| {
            let writer = scope.spawn(|| child(dir.path(), fault, AMPLE, true));
            while !writer.is_finished() {
                watch();
            }
            writer.join().unwrap()
        });
        recover(dir.path(), &run, &scenario, false, fault, &mut watch);
        run.stopped()
    });
    assert!(faults > 50, "only {faults} faults");
}
