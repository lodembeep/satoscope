//! Everything an address, or a group of them, ever did, in chain order (#31).

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet, VecDeque};

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksEntry;
use codec::records::rollups::{Day, DayRollupValue, Level};
use codec::records::threads::{ThreadsKey, ThreadsValue};
use engine::{Error, Reader};

use crate::{QueryError, groups, members};

/// The most addresses of a group whose histories are read side by side. Each
/// takes a block of its history in memory.
pub const MOST_MEMBERS: usize = 1_000;

/// The transactions read at a time. Only their amounts are held.
const BATCH: usize = 64;

/// A transaction that an address, or a group, was in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Appearance {
    /// The block.
    pub height: Height,

    /// The transaction in it.
    pub tx_index: TxIndex,

    /// What it spent, in satoshis, or `None` if it was not an input.
    pub sent: Option<u64>,

    /// What it was paid, in satoshis, or `None` if it was not an output.
    pub received: Option<u64>,

    /// What it held after the transaction.
    pub balance: u64,
}

/// The transactions of an address, oldest first, read as they are asked for:
/// a long history takes no more memory than a short one.
///
/// # Errors
///
/// Returns an error if the index cannot be read, here or from the iterator,
/// which ends after it.
pub fn lifeline(
    reader: &Reader,
    addr_id: AddrId,
) -> Result<impl Iterator<Item = Result<Appearance, QueryError>> + '_, QueryError> {
    merged(reader, vec![addr_id])
}

/// The transactions of the group that `addr_id` is in, oldest first, each
/// once however many of its addresses are in it, with what the whole group
/// sent, was paid and held.
///
/// # Errors
///
/// As [`lifeline`], and [`QueryError::NotGrouped`] if the index has no groups.
/// [`QueryError::LargeGroup`] says that the group has more than
/// [`MOST_MEMBERS`] addresses: [`group_counts`] answers for those.
pub fn group_lifeline(
    reader: &Reader,
    addr_id: AddrId,
) -> Result<impl Iterator<Item = Result<Appearance, QueryError>> + '_, QueryError> {
    let groups = groups(reader)?;
    let members: Vec<AddrId> = members(groups, addr_id)?
        .take(MOST_MEMBERS + 1)
        .collect::<Result<_, _>>()?;
    if members.len() > MOST_MEMBERS {
        return Err(QueryError::LargeGroup {
            group: groups.group_of(addr_id)?.0,
            most: MOST_MEMBERS,
        });
    }

    merged(reader, members)
}

/// In how many transactions the group that `addr_id` is in spent and was paid,
/// for each bucket of `level` where it did either, with the first day of the
/// bucket. It works for a group of any size, up to the last day that is
/// counted.
///
/// # Errors
///
/// Returns an error if the index cannot be read, and
/// [`QueryError::NotGrouped`] if it has no groups.
pub fn group_counts(
    reader: &mut Reader,
    addr_id: AddrId,
    level: Level,
) -> Result<Vec<(Day, DayRollupValue)>, QueryError> {
    let groups = groups(reader)?;
    let group = groups.group_of(addr_id)?;
    let covered = groups.files().covered;
    let (Some(first), Some(covered)) = (reader.logs().day_of(Height(0)), covered) else {
        return Ok(Vec::new());
    };

    let mut counts = Vec::new();
    let mut day = level.start(first);
    while day <= covered {
        let rows = reader.group_bucket(level, day)?;
        // They come in the order of the ids.
        for row in rows.ok_or(QueryError::NotGrouped)? {
            let (id, value) = row?;
            if id == group {
                counts.push((day, value));
            }
            if id >= group {
                break;
            }
        }
        day = level.next(day);
    }

    Ok(counts)
}

/// The histories of some addresses, merged.
struct Lifeline<'a, I> {
    reader: &'a Reader,
    members: HashSet<AddrId>,
    /// The rest of each member's history.
    scans: Vec<I>,
    /// The next transaction of each scan that has one, with its number.
    next: BinaryHeap<Reverse<(Height, TxIndex, usize)>>,
    ready: VecDeque<Appearance>,
    balance: u64,
}

impl<I> Lifeline<'_, I>
where
    I: Iterator<Item = Result<(ThreadsKey, ThreadsValue), Error>>,
{
    /// Moves a scan on.
    fn advance(&mut self, scan: usize) -> Result<(), QueryError> {
        if let Some(row) = self.scans[scan].next() {
            let (key, _) = row?;
            self.next.push(Reverse((key.height, key.tx_index, scan)));
        }

        Ok(())
    }

    /// Reads the next transactions. None are left if `ready` stays empty.
    fn fill(&mut self) -> Result<(), QueryError> {
        let mut txs: Vec<(Height, TxIndex)> = Vec::with_capacity(BATCH);
        while let Some(&Reverse((height, tx_index, scan))) = self.next.peek() {
            // Two members can be in one transaction.
            if txs.last() != Some(&(height, tx_index)) {
                if txs.len() == BATCH {
                    break;
                }
                txs.push((height, tx_index));
            }
            self.next.pop();
            self.advance(scan)?;
        }

        let sides = self.reader.links_each(txs.iter().copied(), |row| {
            (self.total(&row.inputs), self.total(&row.outputs))
        })?;
        for ((height, tx_index), sides) in txs.into_iter().zip(sides) {
            let mismatch = || QueryError::Mismatch { height, tx_index };
            let (sent, received) = sides.ok_or_else(mismatch)?;
            let (sent, received) = (
                sent.map_err(|_| mismatch())?,
                received.map_err(|_| mismatch())?,
            );
            if sent.is_none() && received.is_none() {
                return Err(mismatch());
            }
            self.balance = self
                .balance
                .checked_add(received.unwrap_or(0))
                .and_then(|sum| sum.checked_sub(sent.unwrap_or(0)))
                .ok_or_else(mismatch)?;
            self.ready.push_back(Appearance {
                height,
                tx_index,
                sent,
                received,
                balance: self.balance,
            });
        }

        Ok(())
    }

    /// What the members have on one side of a transaction, or `None` if none
    /// is there. It fails if the sum is too large.
    fn total(&self, side: &[LinksEntry]) -> Result<Option<u64>, TooLarge> {
        side.iter()
            .filter(|entry| self.members.contains(&entry.addr_id))
            .try_fold(None, |sum: Option<u64>, entry| {
                let sum = sum.unwrap_or(0).checked_add(entry.amount);
                sum.map(Some).ok_or(TooLarge)
            })
    }
}

/// A sum does not fit in a u64.
struct TooLarge;

/// Over the histories of `members`, each given once.
pub(crate) fn merged(
    reader: &Reader,
    members: Vec<AddrId>,
) -> Result<impl Iterator<Item = Result<Appearance, QueryError>> + '_, QueryError> {
    let scans = members
        .iter()
        .map(|&member| reader.history_iter(member))
        .collect::<Result<Vec<_>, _>>()?;
    let mut life = Lifeline {
        reader,
        members: members.into_iter().collect(),
        scans,
        next: BinaryHeap::new(),
        ready: VecDeque::new(),
        balance: 0,
    };
    for scan in 0..life.scans.len() {
        life.advance(scan)?;
    }

    let mut failed = false;
    Ok(std::iter::from_fn(move || {
        if life.ready.is_empty()
            && !failed
            && let Err(error) = life.fill()
        {
            // What came before the error is not given: it is not whole.
            life.ready.clear();
            failed = true;
            return Some(Err(error));
        }
        life.ready.pop_front().map(Ok)
    }))
}
