//! What runs beside the blocks: a save on one thread, and merges on others,
//! as many as are due and fit in memory.

use std::path::PathBuf;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use logs::{Commit, Committed, Section};
use sorted::{AddrDict, History};

use crate::grouping::Named;
use crate::tables::{Spends, Stores, Write};
use crate::unspent::{self, COINS};
use crate::{Error, Height, Saved, Waits};

/// A save under way, which the thread gives back written and committed.
pub(crate) struct Saving {
    pub(crate) tables: Write,
    pub(crate) coins: unspent::Save,
    pub(crate) merger: Merger,
    pub(crate) committed: Committed,
    pub(crate) saved: Saved,
}

/// Writes every part, renames the list, then deletes what was replaced.
/// Between the parts it looks after the merges, which would otherwise wait
/// for it.
fn save(
    mut tables: Write,
    mut coins: unspent::Save,
    mut merger: Merger,
    commit: Commit,
    named: Option<Named>,
    tip: Option<Height>,
) -> Result<Saving, Error> {
    #[cfg(test)]
    {
        thread::sleep(merger.slow_save);
        pass(merger.save_gate.as_deref());
    }
    let mut start = Instant::now();
    let mut lap = || {
        let part = start.elapsed();
        start = Instant::now();
        part
    };
    merger.step(tables.stores(), &mut coins)?;
    tables.flush_history()?;
    merger.step(tables.stores(), &mut coins)?;
    tables.flush_addresses()?;
    merger.step(tables.stores(), &mut coins)?;
    tables.flush_spends()?;
    merger.step(tables.stores(), &mut coins)?;
    let table_time = lap();
    coins.write()?;
    merger.step(tables.stores(), &mut coins)?;
    let coin_time = lap();

    // Taken after the last merge went in, so that they name its files.
    let [history, addresses, spends] = tables.sections();
    let section = coins.section()?;
    let mut sections = vec![
        history,
        addresses,
        spends,
        Section {
            part: COINS,
            replay_from: section.replay_from.0,
            keep_id: None,
            bytes: section.to_bytes(),
        },
    ];
    sections.extend(
        named
            .as_ref()
            .map(|named| named.section(section.replay_from.0)),
    );
    // What is installed from here on is not in the lists just taken.
    merger.installed = false;
    let committed = commit.run(&sections)?;
    tables.committed(&sections)?;
    coins.committed(&section)?;
    if let Some(named) = named {
        named.delete_replaced()?;
    }

    Ok(Saving {
        tables,
        coins,
        merger,
        committed,
        saved: Saved {
            tip,
            tables: table_time,
            coins: coin_time,
            commit: lap(),
            // Filled in when the save is told of.
            waits: Waits::default(),
        },
    })
}

/// Shut until a test sets it.
#[cfg(test)]
pub(crate) type Gate = std::sync::Arc<std::sync::atomic::AtomicBool>;

/// Holds a thread until the gate is opened, and after a minute without
/// that lets it go, so that a failing test ends.
#[cfg(test)]
fn pass(gate: Option<&std::sync::atomic::AtomicBool>) {
    let Some(gate) = gate else {
        return;
    };
    let from = Instant::now();
    while !gate.load(std::sync::atomic::Ordering::Acquire) && from.elapsed().as_secs() < 60 {
        thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// The most merges that run at once: one a core.
fn most_merges() -> usize {
    thread::available_parallelism().map_or(4, std::num::NonZero::get)
}

type CoinMerge = coins::Merge<coins::CoinsOnDisk, coins::BalancesOnDisk>;
type CoinMerged = coins::Merged<coins::CoinsOnDisk, coins::BalancesOnDisk>;

/// Where the merges of the coins and balances are picked and installed: the
/// store, or the save that has its tables.
pub(crate) trait CoinMerges {
    fn pick(
        &mut self,
        accept: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Option<CoinMerge>, coins::Error>;
    fn put(&mut self, merged: CoinMerged) -> Result<(), coins::Error>;
}

impl CoinMerges for unspent::Coins {
    fn pick(
        &mut self,
        accept: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Option<CoinMerge>, coins::Error> {
        self.prepare_merge_if(accept)
    }

    fn put(&mut self, merged: CoinMerged) -> Result<(), coins::Error> {
        self.install(merged)
    }
}

impl CoinMerges for unspent::Save {
    fn pick(
        &mut self,
        accept: &mut dyn FnMut(u64) -> bool,
    ) -> Result<Option<CoinMerge>, coins::Error> {
        self.prepare_merge_if(accept)
    }

    fn put(&mut self, merged: CoinMerged) -> Result<(), coins::Error> {
        self.install(merged)
    }
}

/// A merge that is picked and not yet run.
enum Merge {
    History(sorted::Merge<History>),
    Addresses(sorted::Merge<AddrDict>),
    Spends(sorted::Merge<Spends>),
    Coins(CoinMerge),
}

/// A merge that has run and is to be installed.
enum Merged {
    History(sorted::Merged<History>),
    Addresses(sorted::Merged<AddrDict>),
    Spends(sorted::Merged<Spends>),
    Coins(CoinMerged),
}

impl Merge {
    fn bytes(&self) -> u64 {
        match self {
            Self::History(merge) => merge.input_bytes(),
            Self::Addresses(merge) => merge.input_bytes(),
            Self::Spends(merge) => merge.input_bytes(),
            Self::Coins(merge) => merge.bytes(),
        }
    }

    fn run(self) -> Result<Merged, Error> {
        Ok(match self {
            Self::History(merge) => Merged::History(merge.run()?),
            Self::Addresses(merge) => Merged::Addresses(merge.run()?),
            Self::Spends(merge) => Merged::Spends(merge.run()?),
            Self::Coins(merge) => Merged::Coins(merge.run()?),
        })
    }
}

/// Picks the next merge of a part, or `None` if it has none to start. One
/// that finds no memory now, or none beside a save of `save_rows` rows, is
/// left for later, and so is one whose disk space `accept` does not take.
fn pick(
    part: usize,
    tables: &mut Stores,
    coins: &mut impl CoinMerges,
    save_rows: u64,
    accept: &mut dyn FnMut(u64) -> bool,
) -> Result<Option<Merge>, Error> {
    let later = |error: &sorted::Error| matches!(error, sorted::Error::Share { .. });

    Ok(match part {
        0 => match tables.history.prepare_merge_beside(save_rows) {
            Err(error) if later(&error) => None,
            merge => merge?
                .filter(|merge| accept(merge.input_bytes()))
                .map(Merge::History),
        },
        1 => match tables.addresses.prepare_merge_beside(save_rows) {
            Err(error) if later(&error) => None,
            merge => merge?
                .filter(|merge| accept(merge.input_bytes()))
                .map(Merge::Addresses),
        },
        2 => match tables.spends.prepare_merge_beside(save_rows) {
            Err(error) if later(&error) => None,
            merge => merge?
                .filter(|merge| accept(merge.input_bytes()))
                .map(Merge::Spends),
        },
        _ => match coins.pick(accept) {
            Err(coins::Error::BudgetTooSmall { .. }) => None,
            Err(coins::Error::Table(error)) if later(&error) => None,
            merge => merge?.map(Merge::Coins),
        },
    })
}

/// The merges that run. It goes to the thread of a save with the tables, so
/// that they are looked after there too.
pub(crate) struct Merger {
    /// Each with the disk space it may take.
    running: Vec<(Job<Merged>, u64)>,
    /// The folder the merges write to.
    dir: PathBuf,
    /// Free disk space that merges leave alone.
    pub(crate) keep_free: u64,
    /// The rows of the next save, which merges leave memory for.
    pub(crate) save_rows: u64,
    /// The part whose turn it is to pick first.
    turn: usize,
    /// The disk space of a merge that was due and did not fit, if one did
    /// not the last time they were looked at.
    pub(crate) short: Option<u64>,
    /// A merge was installed since the last save took its lists, so its old
    /// files stay on the disk until the next one.
    installed: bool,
    /// As if the merges that run finished only after the next save took its
    /// lists: none is installed until that save is done.
    #[cfg(test)]
    pub(crate) late: bool,
    /// Makes each merge started take this much longer.
    #[cfg(test)]
    pub(crate) slow: std::time::Duration,
    /// Makes each save take this much longer.
    #[cfg(test)]
    pub(crate) slow_save: std::time::Duration,
    /// Holds each merge started, and each save, until its gate is opened.
    #[cfg(test)]
    pub(crate) merge_gate: Option<Gate>,
    #[cfg(test)]
    pub(crate) save_gate: Option<Gate>,
    /// Starts no merge unless asked to.
    #[cfg(test)]
    pub(crate) hold: bool,
    /// Stands in for the free space of the disk.
    #[cfg(test)]
    pub(crate) free_disk: Option<u64>,
}

impl Merger {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            running: Vec::new(),
            dir,
            keep_free: 0,
            save_rows: 0,
            turn: 0,
            short: None,
            installed: false,
            #[cfg(test)]
            late: false,
            #[cfg(test)]
            slow: std::time::Duration::ZERO,
            #[cfg(test)]
            slow_save: std::time::Duration::ZERO,
            #[cfg(test)]
            merge_gate: None,
            #[cfg(test)]
            save_gate: None,
            #[cfg(test)]
            hold: false,
            #[cfg(test)]
            free_disk: None,
        }
    }

    /// The bytes free for the folder's disk.
    pub(crate) fn free_bytes(&self) -> Result<u64, Error> {
        #[cfg(test)]
        if let Some(free) = self.free_disk {
            return Ok(free);
        }

        Ok(os::free_bytes(&self.dir)?)
    }

    /// The disk space the running merges may still take.
    fn taken(&self) -> u64 {
        self.running.iter().map(|&(_, bytes)| bytes).sum()
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.running.is_empty()
    }

    /// Whether a merge is done whose old files the next save would delete.
    pub(crate) fn owes_space(&self) -> bool {
        self.installed || self.running.iter().any(|(job, _)| job.is_done())
    }

    /// Whether every merge that was started is done, installed or not.
    #[cfg(test)]
    pub(crate) fn all_done(&self) -> bool {
        self.running.iter().all(|(job, _)| job.is_done())
    }

    /// Whether the merges that run hold `bytes` of disk between them, which
    /// they give back once they are done and a save deletes what they read.
    pub(crate) fn holds(&self, bytes: u64) -> bool {
        !self.is_idle() && self.taken() >= bytes
    }

    /// Takes the merges, to go to another thread.
    pub(crate) fn take(&mut self) -> Self {
        Self {
            running: std::mem::take(&mut self.running),
            dir: self.dir.clone(),
            #[cfg(test)]
            merge_gate: self.merge_gate.clone(),
            #[cfg(test)]
            save_gate: self.save_gate.clone(),
            ..*self
        }
    }

    /// Installs the merges that are done and starts every one that is due.
    /// Says whether any was installed.
    pub(crate) fn step(
        &mut self,
        tables: &mut Stores,
        coins: &mut impl CoinMerges,
    ) -> Result<bool, Error> {
        #[cfg(test)]
        if self.late {
            return Ok(false);
        }
        let mut installed = false;
        while let Some(done) = self.running.iter().position(|(job, _)| job.is_done()) {
            let merged = self.running.swap_remove(done).0.wait()?;
            install(merged, tables, coins)?;
            installed = true;
            self.installed = true;
        }
        #[cfg(test)]
        if self.hold {
            return Ok(installed);
        }
        self.start(tables, coins)?;

        Ok(installed)
    }

    /// Starts the merges that are due and fit in memory and on the disk, one
    /// a core at most, the parts taking turns so that none is last to get
    /// them.
    pub(crate) fn start(
        &mut self,
        tables: &mut Stores,
        coins: &mut impl CoinMerges,
    ) -> Result<(), Error> {
        // Each running merge may take as much as it reads.
        let mut spare = self
            .free_bytes()?
            .saturating_sub(self.keep_free.saturating_add(self.taken()));
        let mut short = None;
        let mut more = [true; 4];
        while more.contains(&true) && self.running.len() < most_merges() {
            let part = self.turn % more.len();
            self.turn = part + 1;
            if !more[part] {
                continue;
            }
            let mut fits = |bytes| {
                let fits = bytes <= spare;
                if !fits {
                    short = Some(bytes);
                }
                fits
            };
            let Some(merge) = pick(part, tables, coins, self.save_rows, &mut fits)? else {
                more[part] = false;
                continue;
            };
            let bytes = merge.bytes();
            spare = spare.saturating_sub(bytes);
            #[cfg(test)]
            let slow = self.slow;
            #[cfg(test)]
            let gate = self.merge_gate.clone();
            let job = Job::start(move || {
                #[cfg(test)]
                {
                    thread::sleep(slow);
                    pass(gate.as_deref());
                }
                merge.run()
            });
            self.running.push((job, bytes));
        }
        self.short = short;

        Ok(())
    }

    /// Waits for one merge, the one that runs longest, and installs it.
    pub(crate) fn wait_one(
        &mut self,
        tables: &mut Stores,
        coins: &mut impl CoinMerges,
    ) -> Result<(), Error> {
        if self.running.is_empty() {
            return Ok(());
        }
        let merged = self.running.remove(0).0.wait()?;
        install(merged, tables, coins)?;
        self.installed = true;

        Ok(())
    }
}

fn install(merged: Merged, tables: &mut Stores, coins: &mut impl CoinMerges) -> Result<(), Error> {
    match merged {
        Merged::History(merged) => tables.history.install(merged)?,
        Merged::Addresses(merged) => tables.addresses.install(merged)?,
        Merged::Spends(merged) => tables.spends.install(merged)?,
        Merged::Coins(merged) => coins.put(merged)?,
    }

    Ok(())
}

/// A thread and what it will give. Dropping it waits for the thread, so no
/// file is written to after the folder is let go.
pub(crate) struct Job<T>(Option<JoinHandle<Result<T, Error>>>);

impl<T: Send + 'static> Job<T> {
    pub(crate) fn start(work: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Self {
        Self(Some(thread::spawn(work)))
    }

    /// Says whether [`Job::wait`] would return at once.
    pub(crate) fn is_done(&self) -> bool {
        self.0.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Waits for the thread. One that panicked gives an error, too.
    pub(crate) fn wait(mut self) -> Result<T, Error> {
        match self.0.take().map(JoinHandle::join) {
            Some(Ok(result)) => result,
            _ => Err(Error::Stopped),
        }
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            // Nobody is left to tell.
            drop(thread.join());
        }
    }
}

pub(crate) fn start_save(
    tables: Write,
    coins: unspent::Save,
    merger: Merger,
    commit: Commit,
    named: Option<Named>,
    tip: Option<Height>,
) -> Job<Saving> {
    Job::start(move || save(tables, coins, merger, commit, named, tip))
}
