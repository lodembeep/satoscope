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
//!
//! A second child groups the addresses again while it appends. Whatever stops
//! it, the folder then lists one whole grouping, the old one or the new. One
//! pass groups while blocks come, another finishes the grouping first, so that
//! no block lands beside it. The days are still written on their own thread,
//! so a fault number may come at another change from one run to the next.
//!
//! A third child does appends, reorgs, saves, groupings and reopens in an
//! order drawn from a printed seed, under a fault drawn from it too, session
//! after session on one folder. Its groupings are made at one of a few
//! `CoinJoin` limits, and now and then another limit is asked for while one
//! runs. `cargo test` takes two seeds; with
//! `--ignored` it takes many more, from a seed of the clock.
//! `SATOSCOPE_ENGINE_RANDOM_SEED` sets the first seed of either.
//!
//! An address or a coin that any chain of a scenario had, and that the chain
//! now checked lacks or has spent, must answer nothing.
//!
//! The series of faults take every eighth fault number, which takes a few
//! minutes. With `SATOSCOPE_ENGINE_FAULTS_ALL` set they take every one,
//! which takes far longer, and fails if a kind of change that a run without
//! faults makes was never hit. Each series prints what it hit.

// It loads a library in front of the C library, which only Linux can.
#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bitcoin::hashes::Hash;
use bitcoin::{Block, BlockHash};
use codec::coinjoin::{DEFAULT_COINJOIN_MIN, FILTER_VERSION};
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksEntry, LinksKey, LinksValue};
use codec::records::sources::Source;
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::records::utxo::{UtxoKey, UtxoValue};
use engine::days::{Day, Level};
use engine::{Engine, Error, Preparation, Reader};
use faults::{Change, Fault};
use logs::LogError;
use tempfile::TempDir;
use testkit::chain::{Expected, Step, coinjoins, generate};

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
/// Takes every fault number of each series, not every eighth.
const ALL: &str = "SATOSCOPE_ENGINE_FAULTS_ALL";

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

    /// What any of its chains had: a chain that the next one does not extend
    /// has blocks no other may have.
    fn ever(&self) -> Ever {
        let taken_off = self
            .states
            .windows(2)
            .filter(|two| !two[1].starts_with(&two[0]));
        let last = self.states.last().unwrap();

        Ever::of(
            taken_off
                .map(|two| two[0].as_slice())
                .chain([last.as_slice()]),
        )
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
        sources: &coins.sources,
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
    fn sources_of(&self, height: Height, tx: TxIndex) -> Result<Option<Vec<Source>>, Error>;
    fn spends_of(
        &self,
        addr_id: AddrId,
        height: Height,
        tx: TxIndex,
    ) -> Result<Vec<(u32, LinksKey)>, Error>;
}

/// A reader reads the sources of a batch: here of one.
fn reader_sources(
    reader: &Reader,
    height: Height,
    tx: TxIndex,
) -> Result<Option<Vec<Source>>, Error> {
    let mut rows = reader.sources_each([(height, tx)], |row| row)?;
    Ok(rows.pop().flatten())
}

macro_rules! reads {
    ($of:ty, $sources:path) => {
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
            fn sources_of(
                &self,
                height: Height,
                tx: TxIndex,
            ) -> Result<Option<Vec<Source>>, Error> {
                $sources(self, height, tx)
            }
            fn spends_of(
                &self,
                addr_id: AddrId,
                height: Height,
                tx: TxIndex,
            ) -> Result<Vec<(u32, LinksKey)>, Error> {
                self.spends(addr_id, height, tx)
            }
        }
    };
}

reads!(Engine, Engine::sources);
reads!(Reader, reader_sources);

/// Every address and coin that any chain of a scenario had.
struct Ever {
    addresses: HashSet<[u8; 32]>,
    coins: HashSet<UtxoKey>,
    /// (`addr_id`, height, `tx_index`) of each transaction that made a coin
    /// for an address.
    made: BTreeSet<(u32, u32, u32)>,
}

impl Ever {
    fn of<'a>(chains: impl IntoIterator<Item = &'a [Block]>) -> Self {
        let mut ever = Self {
            addresses: HashSet::new(),
            coins: HashSet::new(),
            made: BTreeSet::new(),
        };
        for chain in chains {
            let chain = Expected::of(chain);
            ever.addresses.extend(chain.addresses.iter().copied());
            let coins = chain.block_coins.iter().flat_map(|block| &block.created);
            for &(key, coin) in coins {
                ever.coins.insert(key);
                let made = coin.made;
                ever.made
                    .insert((coin.addr_id.0, made.height.0, made.tx_index.0));
            }
            let spent = chain.spends.keys();
            ever.made
                .extend(spent.map(|&(addr_id, height, tx, _)| (addr_id, height, tx)));
        }

        ever
    }
}

/// Every read answers as `chain`, or with an error that `may` allows. What of
/// `ever` the chain lacks, or has spent, answers nothing.
fn check(engine: &impl Reads, chain: &[Block], ever: &Ever, may: impl Fn(&Error) -> bool) {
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

    // Those a reorg or a cut took off the chain.
    let known: HashSet<_> = chain_of.addresses.iter().collect();
    for script_hash in ever.addresses.iter().filter(|hash| !known.contains(hash)) {
        read!(
            engine.id_of(script_hash),
            None,
            "an address that is gone at {blocks}"
        );
    }

    let mut unspent = HashMap::new();
    for coins in &chain_of.block_coins {
        unspent.extend(coins.created.iter().copied());
        for (key, _) in &coins.spent {
            unspent.remove(key);
        }
    }
    // The spent ones and those that are gone answer nothing.
    for key in &ever.coins {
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

    check_walks(engine, &chain_of, ever, may);
}

/// The coins each transaction of `chain` spends, and the transactions that
/// spent the coins each one made. A coin that a reorg or a cut gave back, or
/// took off the chain, has no spender, also where the next chain has another
/// transaction in the same place.
fn check_walks(engine: &impl Reads, chain: &Expected, ever: &Ever, may: impl Fn(&Error) -> bool) {
    macro_rules! read {
        ($read:expr, $wanted:expr, $($what:tt)*) => {
            match $read {
                Ok(got) => assert_eq!(got, $wanted, $($what)*),
                Err(error) => assert!(may(&error), "{error:?}"),
            }
        };
    }

    let blocks = u32::try_from(chain.block_coins.len()).unwrap();
    for (height, block) in (0..).zip(&chain.block_coins) {
        for (tx_index, row) in (0..).zip(&block.sources) {
            read!(
                engine.sources_of(Height(height), TxIndex(tx_index)),
                Some(row.clone()),
                "block {height}, tx {tx_index} at {blocks}"
            );
        }
    }
    read!(
        engine.sources_of(Height(blocks), TxIndex(0)),
        None,
        "past the tip at {blocks}"
    );

    for &(addr_id, height, tx_index) in &ever.made {
        let all = (addr_id, height, tx_index, 0)..=(addr_id, height, tx_index, u32::MAX);
        let wanted: Vec<_> = chain
            .spends
            .range(all)
            .map(|(coin, &(height, tx_index))| {
                let spender = LinksKey {
                    height: Height(height),
                    tx_index: TxIndex(tx_index),
                };
                (coin.3, spender)
            })
            .collect();
        read!(
            engine.spends_of(AddrId(addr_id), Height(height), TxIndex(tx_index)),
            wanted,
            "coins of {addr_id} made by tx {tx_index} of block {height} at {blocks}"
        );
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
fn check_all(engine: &impl Reads, chain: &[Block], ever: &Ever) {
    check(engine, chain, ever, |_| false);
    check_counts(engine, chain);
}

/// The days the folder holds are whole and as `chain` has them. With `all`,
/// every day that has closed is there; without, the last ones may be missing.
/// A reorg may have left a day that closed on the longer chain before it.
fn check_days(dir: &Path, chain: &[Block], all: bool) {
    let mut reader = Reader::open(dir, AMPLE).unwrap();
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
            .map(Result::unwrap)
            .map(|(id, row)| (id.0, (row.as_input, row.as_output)))
            .collect();
        let wanted: Vec<_> = rows
            .range((day, 0)..(day + 1, 0))
            .map(|(&(_, id), &counts)| (id, counts))
            .collect();
        let got_links: Vec<_> = reader
            .edges(Level::Day, Day(day))
            .unwrap()
            .map(Result::unwrap)
            .map(|((from, to), count)| ((from.0, to.0), count))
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
                if engine.start_save()? {
                    saving = Some(state);
                } else {
                    // It begins at some later block.
                    println!("queued");
                }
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
fn check_after(engine: &Engine, chain: &[Block], ever: &Ever, failed: bool) {
    check(engine, chain, ever, |_| failed);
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

/// Nothing may hang, a paused engine whose save failed least of all.
fn watch_for_a_hang() {
    thread::spawn(|| {
        thread::sleep(Duration::from_secs(120));
        eprintln!("the child hangs");
        std::process::exit(99);
    });
}

/// Run by the tests below, with faults injected.
#[test]
fn child_under_faults() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    watch_for_a_hang();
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
    check_after(&engine, &scenario.states[done], &scenario.ever(), failed);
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
    child_of("child_under_faults", dir, fault, ram, late)
}

/// Runs the child of this name on `dir` with a fault.
fn child_of(name: &str, dir: &Path, fault: Fault, ram: u64, late: bool) -> faults::Run {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", name, "--nocapture"]);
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
    // A save that was queued can leave any state from the last durable on.
    let own_saves = own_saves || run.output.lines().any(|line| line.ends_with("queued"));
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
    let ever = scenario.ever();
    check_all(&engine, chain, &ever);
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
            check_all(&engine, &chain[..kept], &ever);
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
    check_all(&Engine::open(dir, AMPLE).unwrap(), &chain, &ever);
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

/// How many fault numbers a series moves on by.
fn stride() -> u64 {
    if std::env::var_os(ALL).is_some() {
        1
    } else {
        8
    }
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

/// A call and the kind of file it changes: the file's path from the folder,
/// its number as `*`.
type Kind = (String, String);

fn kind(dir: &Path, call: &str, file: &Path) -> Kind {
    let dir = dir.canonicalize().unwrap();
    let parts: Vec<_> = file
        .strip_prefix(dir)
        .unwrap_or(file)
        .components()
        .map(|part| {
            let part = part.as_os_str().to_str().unwrap();
            let (stem, rest) = part.split_at(part.find('.').unwrap_or(part.len()));
            if !stem.is_empty() && stem.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                format!("*{rest}")
            } else {
                part.to_owned()
            }
        })
        .collect();

    (call.to_owned(), parts.join("/"))
}

/// Says which fault a check failed under, on the way out of it.
struct Under(Fault);

impl Drop for Under {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!("failed under {:?}", self.0);
        }
    }
}

/// What the faults of a series came at.
#[derive(Default)]
struct Hits(Mutex<BTreeMap<Kind, u32>>);

impl Hits {
    fn add(&self, dir: &Path, run: &faults::Run) {
        if let Some((call, file)) = &run.hit {
            let mut hits = self.0.lock().unwrap();
            *hits.entry(kind(dir, call, file)).or_default() += 1;
        }
    }

    /// Prints what was hit. With every fault number taken, panics unless each
    /// kind of change of `whole`, a run of the same child without faults in
    /// `dir`, was hit: of its writes only, if `writes`.
    fn check(self, series: &str, dir: &Path, whole: &faults::Run, writes: bool) {
        let hits = self.0.into_inner().unwrap();
        println!("{series} hit: {hits:?}");
        if std::env::var_os(ALL).is_none() {
            return;
        }
        let missed: BTreeSet<Kind> = whole
            .changes
            .iter()
            .filter_map(faults::Change::call)
            .filter(|&(call, _)| !writes || call == "write")
            .map(|(call, file)| kind(dir, call, file))
            .filter(|kind| !hits.contains_key(kind))
            .collect();
        assert!(missed.is_empty(), "{series} never hit {missed:?}");
    }
}

/// Injects each fault of a series in turn, until one comes too late to be
/// seen.
fn each(own_saves: bool, fault: impl Fn(u64) -> Fault + Sync, seen: fn(&faults::Run) -> bool) {
    let scenario = Scenario::new(true);
    let saved = start(&scenario);
    let ram = if own_saves { tight(&saved) } else { AMPLE };
    let (whole_dir, whole) = faulty(&saved, Fault::None, ram, true);
    let hits = Hits::default();

    let faults = series(|number| {
        let fault = fault(number * stride() + 1);
        let _under = Under(fault);
        let (dir, run) = faulty(&saved, fault, ram, true);
        hits.add(dir.path(), &run);
        recover(dir.path(), &run, &scenario, own_saves, fault, &mut || {});
        seen(&run)
    });
    assert!(faults * stride() > 50, "only {faults} faults");
    let name = format!("{:?}, own saves {own_saves}", fault(1));
    hits.check(&name, whole_dir.path(), &whole, false);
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
        let (whole_dir, whole) = faulty(&saved, Fault::None, ram, true);
        let hits = Hits::default();
        series(|number| {
            let fault = Fault::DiskFull(room(number * stride()));
            let _under = Under(fault);
            let (dir, run) = faulty(&saved, fault, ram, true);
            hits.add(dir.path(), &run);
            recover(dir.path(), &run, &scenario, own_saves, fault, &mut || {});
            run.changes.contains(&Change::Full)
        });
        let name = format!("a full disk, own saves {own_saves}");
        hits.check(&name, whole_dir.path(), &whole, true);
    }
}

/// Takes `n` bytes off the front, as a number.
fn number(bytes: &mut &[u8], n: usize) -> u64 {
    let (first, rest) = bytes.split_at(n);
    *bytes = rest;
    first
        .iter()
        .fold(0, |sum, &byte| sum << 8 | u64::from(byte))
}

/// Takes off the front a run of bytes that its length leads.
fn part<'a>(bytes: &mut &'a [u8]) -> &'a [u8] {
    let len = usize::try_from(number(bytes, 4)).unwrap();
    let (first, rest) = bytes.split_at(len);
    *bytes = rest;
    first
}

/// The sections of a list: the part each is of, and its bytes (section 2.1 of
/// `docs/engine-file-formats.md`).
fn sections(list: &[u8]) -> Vec<(u64, &[u8])> {
    let mut list = &list[72..];
    (0..number(&mut list, 4))
        .map(|_| {
            let id = number(&mut list, 1);
            // replay_from, and whether there is a keep_id, and it.
            number(&mut list, 9);
            (id, part(&mut list))
        })
        .collect()
}

/// The table files the list names, as paths from the engine's folder
/// (sections 3.2 and 4 of the document).
fn table_files(list: &[u8]) -> Vec<PathBuf> {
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

    let mut files = Vec::new();
    for (id, mut section) in sections(list) {
        match id {
            1 => table(section, "history", &mut files),
            2 => table(section, "addresses", &mut files),
            3 => {
                table(part(&mut section), "coins", &mut files);
                table(section, "balances", &mut files);
            }
            // The grouping has no table.
            4 => {}
            5 => table(section, "spends", &mut files),
            _ => panic!("part {id}"),
        }
    }

    files
}

/// The number of the grouping the list names, which its section starts with.
fn grouping_number(list: &[u8]) -> Option<u64> {
    let (_, mut bytes) = sections(list).into_iter().find(|&(id, _)| id == 4)?;

    Some(number(&mut bytes, 8))
}

/// The group of each address the blocks up to `through` name, as its
/// smallest `addr_id`: the inputs of a transaction are one group, except in
/// coinbases and where `limit` or more of them meet `limit` or more equal
/// outputs.
fn model_groups(chain: &Expected, through: usize, limit: usize) -> Vec<u32> {
    fn root(group: &mut [u32], mut id: u32) -> u32 {
        while group[id as usize] != id {
            group[id as usize] = group[group[id as usize] as usize];
            id = group[id as usize];
        }
        id
    }

    let addresses = u32::try_from(addresses_before(chain, through + 1)).unwrap();
    let mut group: Vec<u32> = (0..addresses).collect();
    for block in &chain.blocks[..=through] {
        for row in &block.links[1..] {
            let equal = row.outputs.iter().any(|one| {
                row.outputs
                    .iter()
                    .filter(|other| other.amount == one.amount)
                    .count()
                    >= limit
            });
            if row.inputs.len() >= limit && equal {
                continue;
            }
            for other in row.inputs.iter().skip(1) {
                let a = root(&mut group, row.inputs[0].addr_id.0);
                let b = root(&mut group, other.addr_id.0);
                group[a.max(b) as usize] = a.min(b);
            }
        }
    }

    (0..addresses).map(|id| root(&mut group, id)).collect()
}

/// Panics unless the folder lists one grouping, made at one of `limits`,
/// whole and as `chain` has it, and holds no other. Returns its number and
/// the last block it takes.
fn check_grouping(dir: &Path, chain: &Expected, limits: &[u32]) -> (u64, u32) {
    let mut reader = Reader::open(dir, AMPLE).unwrap();
    let (listed, groups) = reader.grouping().unwrap().expect("no grouping is listed");
    let (through, files) = (listed.through.0, listed.files);
    assert_eq!(listed.rule, FILTER_VERSION);

    let limit = listed.coinjoin_min;
    assert!(limits.contains(&limit), "grouped at a limit of {limit}");
    let model = model_groups(chain, through as usize, limit as usize);
    assert_eq!(files.addresses as usize, model.len(), "through {through}");
    let mut wanted = BTreeMap::<u32, Vec<u32>>::new();
    for (id, &group) in (0..).zip(&model) {
        wanted.entry(group).or_default().push(id);
    }
    wanted.retain(|_, ids| ids.len() > 1);

    for (id, &group) in (0..).zip(&model) {
        let got = groups.group_of(AddrId(id)).unwrap();
        assert_eq!(got.0, group, "address {id}, through {through}");
        let members: Vec<u32> = groups
            .members(AddrId(id))
            .unwrap()
            .map(|member| member.unwrap().0)
            .collect();
        let ids = wanted.get(&id).map_or(&[][..], Vec::as_slice);
        assert_eq!(members, ids, "group {id}, through {through}");
    }
    let held: usize = wanted.values().map(Vec::len).sum();
    assert_eq!(files.members as usize, held);

    // What each group did each day, up to the last day counted: the one
    // before the day of the first block left out, as every day that had
    // closed was written when the grouping was made. While that block is of
    // the first day, no day is counted, and none may be named: before any
    // day is written there is no day to go by.
    let covered = files.covered.map(|day| day.0);
    let left_out = chain.blocks[through as usize + 1].day;
    match covered {
        Some(covered) => assert_eq!(covered, left_out - 1, "through {through}"),
        None => assert_eq!(left_out, chain.blocks[0].day, "through {through}"),
    }
    let group_of = |entry: &LinksEntry| {
        let id = entry.addr_id.0;
        model.get(id as usize).copied().unwrap_or(id)
    };
    for day in chain.blocks[0].day..=chain.blocks.last().unwrap().day {
        let mut wanted = BTreeMap::<u32, (u32, u32)>::new();
        let of_day = chain.blocks.iter().filter(|block| block.day == day);
        for block in of_day.filter(|_| covered.is_some_and(|covered| day <= covered)) {
            for (tx_index, row) in block.links.iter().enumerate() {
                if tx_index != 0 {
                    for group in row.inputs.iter().map(group_of).collect::<BTreeSet<_>>() {
                        wanted.entry(group).or_default().0 += 1;
                    }
                }
                for group in row.outputs.iter().map(group_of).collect::<BTreeSet<_>>() {
                    wanted.entry(group).or_default().1 += 1;
                }
            }
        }
        let got = reader.group_bucket(Level::Day, Day(day)).unwrap().unwrap();
        let got: Vec<_> = got
            .map(Result::unwrap)
            .map(|(id, row)| (id.0, (row.as_input, row.as_output)))
            .collect();
        let wanted: Vec<_> = wanted.into_iter().collect();
        assert_eq!(got, wanted, "day {day}, counted up to {covered:?}");
    }

    let folders: Vec<_> = fs::read_dir(dir.join("clusters"))
        .unwrap()
        .map(|folder| folder.unwrap().file_name())
        .collect();
    assert_eq!(folders, [files.number.to_string().as_str()]);

    (files.number, through)
}

/// The blocks of the folder the grouping child starts from, grouped already,
/// and those it has once it saves before it groups again.
const GROUPED: usize = 150;
const SAVED: usize = 165;

/// Saves, with every day that has closed, which a grouping counts.
fn save_days(engine: &mut Engine) -> Result<(), Error> {
    engine.finish_days()?;
    engine.save()
}

/// Groups what is saved, and returns once the grouping is built.
fn group(engine: &mut Engine) -> Result<(), Error> {
    engine.prepare_grouping(DEFAULT_COINJOIN_MIN)?;
    engine.start_grouping(0)?;
    engine.finish_grouping()?;

    Ok(())
}

/// The folder the grouping child starts from.
fn grouped_start(chain: &Expected) -> BTreeMap<PathBuf, Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
    for height in 0..GROUPED {
        append(&mut engine, chain, height).unwrap();
    }
    save_days(&mut engine).unwrap();
    group(&mut engine).unwrap();
    engine.save().unwrap();
    drop(engine);
    assert_eq!(
        check_grouping(dir.path(), chain, &[DEFAULT_COINJOIN_MIN]).0,
        1
    );

    files(dir.path())
}

/// Waits for the grouping that is being built. One that fails leaves the old
/// grouping, and the blocks go on. Says whether it was built.
fn built(engine: &mut Engine) -> Result<bool, Error> {
    match engine.finish_grouping() {
        Ok(_) => Ok(true),
        Err(error) if injected(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// What the grouping child does: it groups again, and saves to switch over.
/// With `late`, blocks come while it groups; without, after. `blocks` counts
/// the blocks appended.
fn regroup(
    engine: &mut Engine,
    chain: &Expected,
    blocks: &mut usize,
    late: bool,
) -> Result<(), Error> {
    for height in *blocks..SAVED {
        append(engine, chain, height)?;
        *blocks += 1;
    }
    save_days(engine)?;
    engine.prepare_grouping(DEFAULT_COINJOIN_MIN)?;
    engine.start_grouping(0)?;
    let early = if late { None } else { Some(built(engine)?) };
    for height in *blocks..chain.blocks.len() {
        append(engine, chain, height)?;
        *blocks += 1;
    }
    let switched = match early {
        Some(switched) => switched,
        None => built(engine)?,
    };
    engine.save()?;
    if switched {
        println!("switched");
    }

    Ok(())
}

/// Run by the grouping tests below, with faults injected.
#[test]
fn grouping_child_under_faults() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    watch_for_a_hang();
    let blocks = coinjoins().0;
    let chain = Expected::of(&blocks);
    let mut engine = match Engine::open(Path::new(&dir), AMPLE) {
        Err(error) if injected(&error) => return,
        engine => engine.unwrap(),
    };
    let mut appended = GROUPED;
    let late = std::env::var_os(NONE_LATE).is_none();
    let failed = match regroup(&mut engine, &chain, &mut appended, late) {
        Ok(()) => false,
        Err(error) => {
            assert!(injected(&error), "{error:?}");
            true
        }
    };
    let ever = Ever::of([&blocks[..]]);
    check_after(&engine, &blocks[..appended], &ever, failed);
}

/// Opens what the grouping child left: one grouping is listed, the new one if
/// the switch was said to be done. Then finishes the chain and groups it.
fn regrouped(dir: &Path, run: &faults::Run, blocks: &[Block], chain: &Expected, what: Fault) {
    let mut engine = Engine::open(dir, AMPLE).unwrap_or_else(|error| panic!("{what:?}: {error}"));
    let tip = engine.blocks().unwrap() as usize;
    assert!(tip >= GROUPED, "{what:?}: {tip} blocks");
    check_all(&engine, &blocks[..tip], &Ever::of([blocks]));
    let (number, through) = check_grouping(dir, chain, &[DEFAULT_COINJOIN_MIN]);
    assert!(number == 1 || number == 2, "{what:?}: grouping {number}");
    if run.output.lines().any(|line| line.ends_with("switched")) {
        assert_eq!(number, 2, "{what:?}: the switch was lost, {through}");
    }

    for height in tip..blocks.len() {
        append(&mut engine, chain, height).unwrap();
    }
    save_days(&mut engine).unwrap();
    group(&mut engine).unwrap();
    engine.save().unwrap();
    drop(engine);
    let through = check_grouping(dir, chain, &[DEFAULT_COINJOIN_MIN]).1;
    assert_eq!(through as usize, blocks.len() - 102, "{what:?}");
}

/// Runs the grouping child on a copy of `saved` with a fault.
fn grouping_child(
    saved: &BTreeMap<PathBuf, Vec<u8>>,
    fault: Fault,
    late: bool,
) -> (TempDir, faults::Run) {
    let dir = copy(saved);
    let run = child_of(
        "grouping_child_under_faults",
        dir.path(),
        fault,
        AMPLE,
        late,
    );

    (dir, run)
}

/// The numbers of the changes to the grouping's files and of the commits, as
/// a run without faults makes them, and those next to them.
fn around_the_grouping(changes: &[Change]) -> Vec<u64> {
    let grouping = |path: &Path| path.components().any(|part| part.as_os_str() == "clusters");
    let numbers: BTreeSet<u64> = (1..)
        .zip(changes)
        .filter(|(_, change)| match change {
            Change::Create(path)
            | Change::Mkdir(path)
            | Change::Write(path)
            | Change::Truncate(path)
            | Change::Sync(path)
            | Change::Delete(path) => grouping(path),
            Change::Rename(_, to) => to.ends_with("list"),
            _ => false,
        })
        .flat_map(|(number, _)| number - 1..=number + 1)
        .filter(|&number| number > 0)
        .collect();

    numbers.into_iter().collect()
}

#[test]
fn a_crash_or_a_refused_change_leaves_one_whole_grouping() {
    let blocks = coinjoins().0;
    let chain = Expected::of(&blocks);
    let saved = grouped_start(&chain);

    // Blocks beside the grouping, then none until it is built. With blocks
    // beside it the changes come in another order from run to run, so a kind
    // of change that is made once may be met by no fault: what was hit is
    // checked over both, against the quiet run.
    let wholes = [true, false].map(|late| (late, grouping_child(&saved, Fault::None, late)));
    let (_, (quiet_dir, quiet)) = &wholes[1];

    for fault in [Fault::StopBefore as fn(u64) -> Fault, Fault::Refuse] {
        let hits = Hits::default();
        for (late, (_, whole)) in &wholes {
            let near = around_the_grouping(&whole.changes);
            assert!(near.len() > 10, "only {near:?}");
            let one = |number| {
                let fault = fault(number);
                let _under = Under(fault);
                let (dir, run) = grouping_child(&saved, fault, *late);
                hits.add(dir.path(), &run);
                regrouped(dir.path(), &run, &blocks, &chain, fault);
                run.stopped() || run.changes.contains(&Change::Refused)
            };
            let faults = series(|number| one(number * stride() + 1));
            assert!(faults * stride() > 20, "only {faults} faults");
            series(|at| {
                let at = usize::try_from(at).unwrap();
                near.get(at).map(|&number| one(number)).is_some()
            });
        }
        let name = format!("a grouping, {:?}", fault(1));
        hits.check(&name, quiet_dir.path(), quiet, false);
    }
}

#[test]
fn a_disk_that_fills_leaves_one_whole_grouping() {
    let blocks = coinjoins().0;
    let chain = Expected::of(&blocks);
    let saved = grouped_start(&chain);
    let (quiet_dir, quiet) = grouping_child(&saved, Fault::None, false);
    let hits = Hits::default();
    let full = |room, late| {
        let fault = Fault::DiskFull(room);
        let _under = Under(fault);
        let (dir, run) = grouping_child(&saved, fault, late);
        hits.add(dir.path(), &run);
        regrouped(dir.path(), &run, &blocks, &chain, fault);
        run.changes.contains(&Change::Full)
    };

    let room = |number| (0..number).fold(0, |room: u64, _| room.saturating_add(room / 16 + 13));
    series(|number| full(room(number * stride()), true));
    // The steps of `room` grow, and can pass over a small write: then the
    // room at which each write of the quiet run has none.
    let step = usize::try_from(stride()).unwrap();
    let rooms: Vec<u64> = quiet.rooms().into_iter().step_by(step).collect();
    series(|at| {
        let room = rooms.get(usize::try_from(at).unwrap());
        room.map(|&room| full(room, false)).is_some()
    });
    hits.check("a grouping, a full disk", quiet_dir.path(), &quiet, true);
}

#[test]
fn a_switch_of_grouping_syncs_in_the_order_a_power_cut_needs() {
    let blocks = coinjoins().0;
    let chain = Expected::of(&blocks);
    let dir = copy(&grouped_start(&chain));
    let run = child_of(
        "grouping_child_under_faults",
        dir.path(),
        Fault::None,
        AMPLE,
        true,
    );

    assert!(
        run.changes
            .iter()
            .any(|change| matches!(change, Change::Delete(path) if path.ends_with("clusters/1"))),
        "the old grouping was not deleted"
    );
    assert_synced(&run);
    // Through the block 101 below the last one saved before it.
    let through = u32::try_from(SAVED).unwrap() - 102;
    assert_eq!(
        check_grouping(dir.path(), &chain, &[DEFAULT_COINJOIN_MIN]),
        (2, through)
    );
}

/// Checks the order of the syncs around each commit of a run: what the list
/// names is durable before it.
fn assert_synced(run: &faults::Run) {
    // A day may be written while a save runs: the list names how much of
    // `days.log` it holds, at offset 56. A merge or a grouping may be
    // writing its files too, which are no part of the commit until the list
    // names them.
    run.assert_synced_around_listed("list", |list, path| {
        if path.ends_with("days.log") {
            return Some(u64::from_be_bytes(list[56..64].try_into().unwrap()));
        }
        let end = path.extension();
        let merged = end.is_some_and(|end| end == "sorted")
            && !table_files(list).iter().any(|file| path.ends_with(file));
        let grouping = grouping_number(list).map(|number| number.to_string());
        // A file or folder of a grouping the list does not name.
        let other = path
            .components()
            .skip_while(|part| part.as_os_str() != "clusters")
            .nth(1)
            .is_some_and(|folder| grouping.as_deref() != folder.as_os_str().to_str());
        (merged || other || end.is_some_and(|end| end == "tmp")).then_some(0)
    });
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
    assert_synced(&run);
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
fn check_reader(reader: &Reader, scenario: &Scenario, ever: &Ever) {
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
    check(reader, chain, ever, stale);
    match reader.next_addr_id() {
        Ok(got) => assert_eq!(got.0 as usize, Expected::of(chain).addresses.len()),
        Err(error) => assert!(stale(&error), "{error:?}"),
    }
}

#[test]
fn a_reader_left_open_shows_a_whole_save_while_the_writer_stops_and_reopens() {
    let scenario = Scenario::new(true);
    let saved = start(&scenario);
    let ever = scenario.ever();

    let faults = series(|number| {
        let fault = Fault::StopBefore(number * stride() + 1);
        let _under = Under(fault);
        let dir = copy(&saved);
        let mut reader = Reader::open(dir.path(), AMPLE).unwrap();
        // Once as it was, then as the writer has saved since.
        let mut watch = || {
            check_reader(&reader, &scenario, &ever);
            reader.refresh().unwrap();
            check_reader(&reader, &scenario, &ever);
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
    assert!(faults * stride() > 50, "only {faults} faults");
}

/// The random child's seed, session and step, with commas between.
const SESSION: &str = "SATOSCOPE_ENGINE_RANDOM_SESSION";
/// The first seed of the random tests.
const FIRST_SEED: &str = "SATOSCOPE_ENGINE_RANDOM_SEED";

/// The `CoinJoin` limits the random sessions group at. The generated chains
/// have at most 2 inputs a transaction, so only 2 joins fewer of them.
const LIMITS: [u32; 3] = [2, 3, DEFAULT_COINJOIN_MIN];

/// `SplitMix64`.
struct Rng(u64);

impl Rng {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);

        (z ^ (z >> 31)) % limit
    }
}

fn any_limit(rng: &mut Rng) -> u32 {
    LIMITS[usize::try_from(rng.below(LIMITS.len() as u64)).unwrap()]
}

/// One of the limits that is not `limit`.
fn another_limit(rng: &mut Rng, limit: u32) -> u32 {
    loop {
        let other = any_limit(rng);
        if other != limit {
            return other;
        }
    }
}

/// The chain of a seed, step by step: what a random child follows.
struct Story {
    steps: Vec<Step>,
    /// The steps that make the chain the folder starts with, long enough to
    /// group.
    first: usize,
    /// Every block of every step, by its hash.
    blocks: HashMap<BlockHash, Block>,
}

impl Story {
    fn of(seed: u64) -> Self {
        let steps = generate(seed).0;
        let blocks = steps.iter().filter_map(|step| match step {
            Step::Block(block) => Some((block.block_hash(), block.clone())),
            _ => None,
        });
        let blocks = blocks.collect();
        let mut story = Self {
            steps,
            first: 0,
            blocks,
        };
        while story.target(0).len() < 105 {
            story.first += 1;
        }

        story
    }

    /// How many steps there are after the first chain.
    fn len(&self) -> usize {
        self.steps.len() - self.first
    }

    /// The chain after `step` steps past the first.
    fn target(&self, step: usize) -> Vec<Block> {
        let mut chain = Vec::new();
        for next in &self.steps[..self.first + step] {
            match next {
                Step::Block(block) => chain.push(block.clone()),
                Step::Reorg(depth) => chain.truncate(chain.len() - depth),
                Step::Refused(_) => {}
            }
        }

        chain
    }

    /// The chain after the last step from `step` on that only adds blocks to
    /// the one there.
    fn ahead(&self, step: usize) -> Vec<Block> {
        let more = self.steps[self.first + step..]
            .iter()
            .take_while(|next| !matches!(next, Step::Reorg(_)))
            .count();

        self.target(step + more)
    }

    /// The chain that ends with the block of this hash.
    fn chain_to(&self, mut tip: BlockHash) -> Vec<Block> {
        let mut chain = Vec::new();
        while let Some(block) = self.blocks.get(&tip) {
            chain.push(block.clone());
            tip = block.header.prev_blockhash;
        }
        chain.reverse();

        chain
    }

    /// The chain the engine holds.
    fn held(&self, engine: &Engine) -> Vec<Block> {
        let tip = engine.tip().unwrap().expect("a block");
        let hash = engine.block(tip).unwrap().unwrap().hash;
        let chain = self.chain_to(BlockHash::from_byte_array(hash));
        assert_eq!(chain.len(), tip.0 as usize + 1, "no chain ends so");

        chain
    }

    fn ever(&self) -> Ever {
        let mut chains = Vec::new();
        for step in 0..self.len() {
            if let Step::Reorg(_) = self.steps[self.first + step] {
                chains.push(self.target(step));
            }
        }
        chains.push(self.target(self.len()));

        Ever::of(chains.iter().map(Vec::as_slice))
    }
}

/// The tips the engine was about to have, in order, and the first of them
/// that it may still come back to. A child prints what it notes, and its
/// parent reads it.
#[derive(Default)]
struct Trail {
    tips: Vec<BlockHash>,
    durable: usize,
    /// The number of the last grouping that was saved.
    grouping: u64,
    step: usize,
}

impl Trail {
    fn tip(&mut self, chain: &[Block]) {
        let tip = chain.last().unwrap().block_hash();
        println!("tip {tip}");
        self.tips.push(tip);
    }

    fn durable(&mut self, at: usize) {
        println!("durable {at}");
        self.durable = self.durable.max(at);
    }

    fn now(&self) -> usize {
        self.tips.len() - 1
    }

    fn read(&mut self, output: &str) {
        let from = self.tips.len();
        for line in output.lines() {
            // The harness may print the test's name on the same line.
            let mut words = line.split_whitespace().rev();
            let (Some(value), Some(what)) = (words.next(), words.next()) else {
                continue;
            };
            match what {
                "tip" => self.tips.push(value.parse().unwrap()),
                "durable" => {
                    let at: usize = value.parse().unwrap();
                    self.durable = self.durable.max(from + at);
                }
                "grouped" => self.grouping = value.parse().unwrap(),
                "step" => self.step = value.parse().unwrap(),
                _ => {}
            }
        }
    }

    /// Panics unless `chain` is one the engine may have come back to.
    fn has(&self, chain: &[Block]) {
        let tip = chain.last().unwrap().block_hash();
        assert!(
            self.tips[self.durable..].contains(&tip),
            "{} blocks are no state from the last durable one on",
            chain.len()
        );
    }
}

/// What a random child has in hand.
struct Wander<'a> {
    story: &'a Story,
    ever: &'a Ever,
    dir: &'a Path,
    ram: u64,
    have: Vec<Block>,
    /// Made from a longer chain than `have`, or `have` itself.
    expected: Option<(Vec<Block>, Expected)>,
    trail: Trail,
    /// The tip when a save was last asked for.
    asked: Option<usize>,
    /// The `CoinJoin` limit of the grouping under way, if one is.
    grouping: Option<u32>,
}

impl Wander<'_> {
    /// One step towards the target: a cut off what it lacks, a block, or the
    /// next step of the story.
    fn follow(&mut self, engine: &mut Engine) -> Result<(), Error> {
        let target = self.story.target(self.trail.step);
        let common = self
            .have
            .iter()
            .zip(&target)
            .take_while(|(one, other)| one == other)
            .count();
        if common < self.have.len() {
            self.have.truncate(common);
            self.trail.tip(&self.have);
            engine.cut_to(last_without(common, 0))?;
            self.trail.durable(self.trail.now());
        } else if common < target.len() {
            if self
                .expected
                .as_ref()
                .is_none_or(|(chain, _)| !chain.starts_with(&target))
            {
                let ahead = self.story.ahead(self.trail.step);
                let expected = Expected::of(&ahead);
                self.expected = Some((ahead, expected));
            }
            self.have.push(target[common].clone());
            self.trail.tip(&self.have);
            append(engine, &self.expected.as_ref().unwrap().1, common)?;
        } else if self.trail.step < self.story.len() {
            self.trail.step += 1;
            println!("step {}", self.trail.step);
            if let Step::Refused(depth) = self.story.steps[self.story.first + self.trail.step - 1] {
                match engine.cut_to(last_without(self.have.len(), depth)) {
                    Ok(()) => panic!("a reorg of {depth} was taken"),
                    Err(error) if injected(&error) => return Err(error),
                    Err(_) => {}
                }
            }
        }

        Ok(())
    }

    fn save(&mut self, engine: &mut Engine) -> Result<(), Error> {
        engine.save()?;
        self.trail.durable(self.trail.now());

        Ok(())
    }

    /// Starts a grouping at `limit`, unless there is nothing to group or one
    /// is under way. Says whether it did.
    fn start(&mut self, engine: &mut Engine, limit: u32) -> Result<bool, Error> {
        let started = engine
            .prepare_grouping(limit)
            .and_then(|_| engine.start_grouping(0));
        match started {
            Ok(None) => Ok(false),
            Ok(Some(_)) => {
                self.grouping = Some(limit);
                Ok(true)
            }
            Err(error) => self.no_grouping(error).map(|()| false),
        }
    }

    /// Starts a grouping at one of the limits and leaves it running, switches
    /// to it at once, or asks for another limit while it runs: that is
    /// refused as busy, changes nothing, and is asked again after the switch.
    fn regroup(&mut self, engine: &mut Engine, rng: &mut Rng) -> Result<(), Error> {
        let limit = any_limit(rng);
        if !self.start(engine, limit)? {
            return Ok(());
        }
        match rng.below(3) {
            0 => {}
            1 => self.switch(engine)?,
            _ => {
                let other = another_limit(rng, limit);
                match engine.prepare_grouping(other) {
                    Ok(prepared) => {
                        assert_eq!(prepared, Preparation::Busy);
                        assert_eq!(engine.pending_coinjoin_min(), Some(limit));
                    }
                    Err(error) => self.no_grouping(error)?,
                }
                self.switch(engine)?;
                if self.start(engine, other)? {
                    self.switch(engine)?;
                }
            }
        }

        Ok(())
    }

    /// Switches to a grouping that was started, if it can be built.
    fn switch(&mut self, engine: &mut Engine) -> Result<(), Error> {
        let limit = self.grouping.take();
        match engine.finish_grouping() {
            Ok(built) => {
                self.save(engine)?;
                if let Some(built) = built {
                    assert_eq!(Some(engine.coinjoin_min()), limit);
                    println!("grouped {}", built.files.number);
                }
            }
            Err(error) => self.no_grouping(error)?,
        }

        Ok(())
    }

    /// A grouping that a fault or a small RAM limit kept from being made
    /// leaves the engine as it was. Any other error is one.
    fn no_grouping(&self, error: Error) -> Result<(), Error> {
        let expected = injected(&error) || self.ram < AMPLE;
        match error {
            Error::Grouping(_) if expected => Ok(()),
            error => Err(error),
        }
    }

    /// Does one thing drawn from `rng`. Gives the engine back, which a reopen
    /// replaces.
    fn one(&mut self, mut engine: Engine, rng: &mut Rng) -> Result<Engine, Error> {
        match rng.below(100) {
            0..55 => {
                for _ in 0..=rng.below(12) {
                    self.follow(&mut engine)?;
                }
            }
            55..62 => self.save(&mut engine)?,
            62..69 => {
                engine.start_save()?;
                self.asked = Some(self.trail.now());
            }
            69..74 => {
                engine.wait()?;
                if let Some(asked) = self.asked.take() {
                    self.trail.durable(asked);
                }
            }
            74..78 => engine.finish_days()?,
            78..90 => {
                engine.finish_days()?;
                self.save(&mut engine)?;
                self.regroup(&mut engine, rng)?;
            }
            90..94 if self.grouping.is_some() => self.switch(&mut engine)?,
            94..97 => {
                drop(engine);
                (self.asked, self.grouping) = (None, None);
                engine = Engine::open(self.dir, self.ram)?;
                let held = self.story.held(&engine);
                self.trail.has(&held);
                self.have = held;
                self.trail.tip(&self.have);
                self.trail.durable(self.trail.now());
            }
            _ => {
                let may = |error: &Error| injected(error) || matches!(error, Error::Failed);
                check(&engine, &self.have, self.ever, may);
            }
        }

        Ok(engine)
    }
}

/// Run by the random tests below, with faults injected.
#[test]
fn random_child_under_faults() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    watch_for_a_hang();
    let dir = PathBuf::from(dir);
    let ram = std::env::var(RAM).unwrap().parse().unwrap();
    let numbers: Vec<u64> = std::env::var(SESSION)
        .unwrap()
        .split(',')
        .map(|number| number.parse().unwrap())
        .collect();
    let &[seed, session, step] = numbers.as_slice() else {
        panic!("{numbers:?}");
    };

    let mut engine = match Engine::open(&dir, ram) {
        Err(error) if injected(&error) => return,
        engine => engine.unwrap(),
    };
    let story = Story::of(seed);
    let ever = story.ever();
    let mut wander = Wander {
        story: &story,
        ever: &ever,
        dir: &dir,
        ram,
        have: story.held(&engine),
        expected: None,
        trail: Trail {
            step: usize::try_from(step).unwrap(),
            ..Trail::default()
        },
        asked: None,
        grouping: None,
    };
    wander.trail.tip(&wander.have);

    let mut rng = Rng(seed << 32 | session);
    for _ in 0..30 {
        engine = match wander.one(engine, &mut rng) {
            Ok(engine) => engine,
            // The engine is gone with the error: what it answered before is
            // checked by the other children.
            Err(error) => {
                assert!(
                    injected(&error) || matches!(error, Error::Ram(_)),
                    "{error:?}"
                );
                return;
            }
        };
    }
    let ended = if wander.grouping.is_some() {
        wander.switch(&mut engine)
    } else {
        Ok(())
    };
    if let Err(error) = ended.and_then(|()| wander.save(&mut engine)) {
        assert!(
            injected(&error) || matches!(error, Error::Ram(_)),
            "{error:?}"
        );
        check(&engine, &wander.have, &ever, |_| true);
    }
}

/// Opens the folder after a session and checks all of it against the chain it
/// holds, which it gives.
fn check_session(dir: &Path, story: &Story, ever: &Ever, trail: &Trail) -> Vec<Block> {
    let engine = Engine::open(dir, AMPLE).unwrap_or_else(|error| panic!("{error}"));
    let chain = story.held(&engine);
    trail.has(&chain);
    check_all(&engine, &chain, ever);
    check_days(dir, &chain, false);
    let listed = Reader::open(dir, AMPLE)
        .unwrap()
        .grouping()
        .unwrap()
        .map_or(0, |(listed, _)| listed.files.number);
    assert!(
        listed >= trail.grouping,
        "grouping {} was saved, {listed} is listed",
        trail.grouping
    );
    if listed > 0 {
        check_grouping(dir, &Expected::of(&chain), &LIMITS);
    }

    chain
}

/// Says which seed and session a check failed in.
struct Within {
    seed: u64,
    session: u64,
    fault: Fault,
}

impl Drop for Within {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!(
                "failed with seed {}, session {}, {:?}",
                self.seed, self.session, self.fault
            );
        }
    }
}

/// The sessions of one seed on one folder, then the rest of its chain without
/// faults.
fn random(seed: u64, sessions: u64) {
    println!("seed {seed}");
    let story = Story::of(seed);
    let ever = story.ever();
    let dir = tempfile::tempdir().unwrap();
    let mut chain = story.target(0);
    let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
    extend(&mut engine, &chain, 0).unwrap();
    engine.save().unwrap();
    drop(engine);

    let mut rng = Rng(!seed);
    let mut step = 0;
    let mut grouping = 0;
    for session in 0..sessions {
        let fault = match rng.below(5) {
            0 => Fault::None,
            1 => Fault::Refuse(1 + rng.below(400)),
            2 => Fault::DiskFull(rng.below(1 << 18)),
            _ => Fault::StopBefore(1 + rng.below(400)),
        };
        let _within = Within {
            seed,
            session,
            fault,
        };
        let ram = if rng.below(3) == 0 {
            tight(&files(dir.path()))
        } else {
            AMPLE
        };

        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "random_child_under_faults", "--nocapture"]);
        command.env(DIR, dir.path()).env(RAM, ram.to_string());
        command.env(SESSION, format!("{seed},{session},{step}"));
        let run = faults::run(dir.path(), fault, &mut command);
        assert!(run.status.success() || run.stopped(), "{}", run.output);

        let mut trail = Trail {
            tips: vec![chain.last().unwrap().block_hash()],
            durable: 0,
            grouping,
            step,
        };
        trail.read(&run.output);
        chain = check_session(dir.path(), &story, &ever, &trail);
        (step, grouping) = (trail.step, trail.grouping);
    }

    let _within = Within {
        seed,
        session: sessions,
        fault: Fault::None,
    };
    let last = story.target(story.len());
    let common = chain
        .iter()
        .zip(&last)
        .take_while(|(one, other)| one == other)
        .count();
    let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
    engine.cut_to(last_without(common, 0)).unwrap();
    extend(&mut engine, &last, common).unwrap();
    save_days(&mut engine).unwrap();
    group(&mut engine).unwrap();
    engine.save().unwrap();
    drop(engine);
    check_all(&Engine::open(dir.path(), AMPLE).unwrap(), &last, &ever);
    check_days(dir.path(), &last, true);
    check_grouping(dir.path(), &Expected::of(&last), &[DEFAULT_COINJOIN_MIN]);
}

/// The first seed: the one set, or `otherwise`.
fn first_seed(otherwise: u64) -> u64 {
    std::env::var(FIRST_SEED).map_or(otherwise, |seed| seed.parse().unwrap())
}

#[test]
fn random_sessions_of_a_few_seeds_match_the_model() {
    let first = first_seed(1);
    for seed in first..first + 2 {
        random(seed, 8);
    }
}

#[test]
#[ignore = "takes hours"]
fn random_sessions_of_many_seeds_match_the_model() {
    let clock = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let first = first_seed(clock.as_secs());
    for seed in first..first + 200 {
        random(seed, 12);
    }
}
