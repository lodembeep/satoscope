//! What runs beside the blocks: a save on one thread, a merge on another.

use std::thread::{self, JoinHandle};

use logs::{Commit, Committed, Section};
use sorted::{AddrDict, History};

use crate::Error;
use crate::tables::Write;
use crate::unspent::{self, COINS};

/// A save under way, which the thread gives back written and committed.
pub(crate) struct Saving {
    pub(crate) tables: Write,
    pub(crate) coins: unspent::Save,
    pub(crate) committed: Committed,
}

/// Writes every part, renames the list, then deletes what was replaced.
fn save(mut tables: Write, mut coins: unspent::Save, commit: Commit) -> Result<Saving, Error> {
    let [history, addresses] = tables.run()?;
    coins.write()?;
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
        committed,
    })
}

/// A merge that is picked and not yet run.
pub(crate) enum Merge {
    History(sorted::Merge<History>),
    Addresses(sorted::Merge<AddrDict>),
    Coins(coins::Merge<coins::CoinsOnDisk, coins::BalancesOnDisk>),
}

/// A merge that has run and is to be installed.
pub(crate) enum Merged {
    History(sorted::Merged<History>),
    Addresses(sorted::Merged<AddrDict>),
    Coins(coins::Merged<coins::CoinsOnDisk, coins::BalancesOnDisk>),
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

pub(crate) fn start_save(tables: Write, coins: unspent::Save, commit: Commit) -> Job<Saving> {
    Job::start(move || save(tables, coins, commit))
}

pub(crate) fn start_merge(merge: Merge) -> Job<Merged> {
    Job::start(move || merge.run())
}
