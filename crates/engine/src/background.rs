//! What runs beside the blocks: a save on one thread, and merges on others,
//! as many as are due and fit in memory.

use std::thread::{self, JoinHandle};

use logs::{Commit, Committed, Section};
use sorted::{AddrDict, History};

use crate::Error;
use crate::tables::{Stores, Write};
use crate::unspent::{self, COINS};

/// A save under way, which the thread gives back written and committed.
pub(crate) struct Saving {
    pub(crate) tables: Write,
    pub(crate) coins: unspent::Save,
    pub(crate) merger: Merger,
    pub(crate) committed: Committed,
}

/// Writes every part, renames the list, then deletes what was replaced.
/// Between the parts it looks after the merges, which would otherwise wait
/// for it.
fn save(
    mut tables: Write,
    mut coins: unspent::Save,
    mut merger: Merger,
    commit: Commit,
) -> Result<Saving, Error> {
    merger.step(tables.stores(), &mut coins)?;
    tables.flush_history()?;
    merger.step(tables.stores(), &mut coins)?;
    tables.flush_addresses()?;
    merger.step(tables.stores(), &mut coins)?;
    coins.write()?;
    merger.step(tables.stores(), &mut coins)?;

    // Taken after the last merge went in, so that they name its files.
    let [history, addresses] = tables.sections();
    let section = coins.section()?;
    let sections = [
        history,
        addresses,
        Section {
            part: COINS,
            replay_from: section.replay_from.0,
            keep_id: None,
            bytes: section.to_bytes(),
        },
    ];
    let committed = commit.run(&sections)?;
    tables.committed(&sections)?;
    coins.committed(&section)?;

    Ok(Saving {
        tables,
        coins,
        merger,
        committed,
    })
}

type CoinMerge = coins::Merge<coins::CoinsOnDisk, coins::BalancesOnDisk>;
type CoinMerged = coins::Merged<coins::CoinsOnDisk, coins::BalancesOnDisk>;

/// Where the merges of the coins and balances are picked and installed: the
/// store, or the save that has its tables.
pub(crate) trait CoinMerges {
    fn pick(&mut self) -> Result<Option<CoinMerge>, coins::Error>;
    fn put(&mut self, merged: CoinMerged) -> Result<(), coins::Error>;
}

impl CoinMerges for unspent::Coins {
    fn pick(&mut self) -> Result<Option<CoinMerge>, coins::Error> {
        self.prepare_merge()
    }

    fn put(&mut self, merged: CoinMerged) -> Result<(), coins::Error> {
        self.install(merged)
    }
}

impl CoinMerges for unspent::Save {
    fn pick(&mut self) -> Result<Option<CoinMerge>, coins::Error> {
        self.prepare_merge()
    }

    fn put(&mut self, merged: CoinMerged) -> Result<(), coins::Error> {
        self.install(merged)
    }
}

/// A merge that is picked and not yet run.
enum Merge {
    History(sorted::Merge<History>),
    Addresses(sorted::Merge<AddrDict>),
    Coins(CoinMerge),
}

/// A merge that has run and is to be installed.
enum Merged {
    History(sorted::Merged<History>),
    Addresses(sorted::Merged<AddrDict>),
    Coins(CoinMerged),
}

impl Merge {
    fn run(self) -> Result<Merged, Error> {
        Ok(match self {
            Self::History(merge) => Merged::History(merge.run()?),
            Self::Addresses(merge) => Merged::Addresses(merge.run()?),
            Self::Coins(merge) => Merged::Coins(merge.run()?),
        })
    }
}

/// Picks the next merge of a part, or `None` if it has none to start. One
/// that finds no memory now is left for later.
fn pick(
    part: usize,
    tables: &mut Stores,
    coins: &mut impl CoinMerges,
) -> Result<Option<Merge>, Error> {
    let later = |error: &sorted::Error| matches!(error, sorted::Error::Share { .. });

    Ok(match part {
        0 => match tables.history.prepare_merge() {
            Err(error) if later(&error) => None,
            merge => merge?.map(Merge::History),
        },
        1 => match tables.addresses.prepare_merge() {
            Err(error) if later(&error) => None,
            merge => merge?.map(Merge::Addresses),
        },
        _ => match coins.pick() {
            Err(coins::Error::BudgetTooSmall { .. }) => None,
            Err(coins::Error::Table(error)) if later(&error) => None,
            merge => merge?.map(Merge::Coins),
        },
    })
}

/// The merges that run. It goes to the thread of a save with the tables, so
/// that they are looked after there too.
#[derive(Default)]
pub(crate) struct Merger {
    running: Vec<Job<Merged>>,
    /// Starts no merge unless asked to.
    #[cfg(test)]
    pub(crate) hold: bool,
}

impl Merger {
    pub(crate) fn is_idle(&self) -> bool {
        self.running.is_empty()
    }

    /// Takes the merges, to go to another thread.
    pub(crate) fn take(&mut self) -> Self {
        Self {
            running: std::mem::take(&mut self.running),
            #[cfg(test)]
            hold: self.hold,
        }
    }

    /// Installs the merges that are done and starts every one that is due.
    /// Says whether any was installed.
    pub(crate) fn step(
        &mut self,
        tables: &mut Stores,
        coins: &mut impl CoinMerges,
    ) -> Result<bool, Error> {
        let mut installed = false;
        while let Some(done) = self.running.iter().position(Job::is_done) {
            let merged = self.running.swap_remove(done).wait()?;
            install(merged, tables, coins)?;
            installed = true;
        }
        #[cfg(test)]
        if self.hold {
            return Ok(installed);
        }
        self.start(tables, coins)?;

        Ok(installed)
    }

    /// Starts every merge that is due and fits in memory, the parts taking
    /// turns so that none is last to get it.
    pub(crate) fn start(
        &mut self,
        tables: &mut Stores,
        coins: &mut impl CoinMerges,
    ) -> Result<(), Error> {
        let mut more = [true; 3];
        while more.contains(&true) {
            for (part, more) in more.iter_mut().enumerate() {
                if !*more {
                    continue;
                }
                match pick(part, tables, coins)? {
                    Some(merge) => self.running.push(Job::start(move || merge.run())),
                    None => *more = false,
                }
            }
        }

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
        let merged = self.running.remove(0).wait()?;
        install(merged, tables, coins)
    }
}

fn install(merged: Merged, tables: &mut Stores, coins: &mut impl CoinMerges) -> Result<(), Error> {
    match merged {
        Merged::History(merged) => tables.history.install(merged)?,
        Merged::Addresses(merged) => tables.addresses.install(merged)?,
        Merged::Coins(merged) => coins.put(merged)?,
    }

    Ok(())
}

/// A thread and what it will give. Dropping it waits for the thread, so no
/// file is written to after the folder is let go.
pub(crate) struct Job<T>(Option<JoinHandle<Result<T, Error>>>);

impl<T: Send + 'static> Job<T> {
    fn start(work: impl FnOnce() -> Result<T, Error> + Send + 'static) -> Self {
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
) -> Job<Saving> {
    Job::start(move || save(tables, coins, merger, commit))
}
