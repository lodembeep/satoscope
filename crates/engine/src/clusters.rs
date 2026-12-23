//! The files of one grouping of the addresses spent together (#27): who is
//! in which group. A group is named by its smallest `addr_id`.
//!
//! [`build`] makes a grouping from the saved blocks: the input addresses of
//! each transaction are joined, except those of coinbases and of likely
//! `CoinJoin`s ([`codec::coinjoin`]). A grouping has a number, and its own
//! folder under that number, whose two files are written once and never
//! changed:
//!
//! - `roots`: for each address, by `addr_id`, the group it is in, which is
//!   itself if it is alone.
//! - `members`: (group, address) for every address of a group of two or
//!   more, in order.
//!
//! Entries are big-endian u32s, in pages of at most 4,096 bytes. A page
//! ends with the CRC32C of the grouping's number, the file, the page's
//! number and its entries, so no page is taken for another. [`Groups`]
//! checks each page it reads.
//!
//! Nothing here says which grouping is current: that is the list's, with
//! the [`GroupFiles`] that reading one takes.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use codec::checksum::crc32c;
use codec::coinjoin::{MIN_EQUAL_OUTPUTS, is_likely_coinjoin};
use codec::primitives::{AddrId, Height};
use codec::records::links::LinksValue;
use codec::records::undo::UNDO_BLOCKS;
use codec::union_find::UnionFind;
use logs::{LogError, Logs, Snapshot};

/// A file of a grouping.
#[derive(Debug, Clone, Copy)]
struct Kind {
    name: &'static str,
    /// Sets its checksums apart from the other file's.
    tag: u8,
    entry: u32,
    per_page: u32,
}

const ROOTS: Kind = Kind {
    name: "roots",
    tag: 1,
    entry: 4,
    per_page: 1023,
};

const MEMBERS: Kind = Kind {
    name: "members",
    tag: 2,
    entry: 8,
    per_page: 511,
};

const CHECKSUM: usize = 4;

/// Room for one block's rows as they are read and joined. The worst block
/// there can be, of as many transactions as fit, took 3.6 MB when measured
/// (`tests/cluster_memory.rs`).
const BLOCK_BYTES: u64 = 5_000_000;

/// The least memory for the members, which are written a slice at a time.
const SLICE_MIN: u64 = 1_000_000;

impl Kind {
    /// The bytes of a full page, its checksum included.
    fn page_bytes(self) -> u64 {
        u64::from(self.per_page * self.entry) + CHECKSUM as u64
    }

    /// The length of a file of `entries`.
    fn file_bytes(self, entries: u32) -> u64 {
        let pages = u64::from(entries.div_ceil(self.per_page));

        u64::from(entries) * u64::from(self.entry) + pages * CHECKSUM as u64
    }

    /// The bytes of the entries of a full page.
    fn payload(self) -> usize {
        (self.per_page * self.entry) as usize
    }

    fn sum(self, number: u64, page: u64, entries: &[u8]) -> [u8; CHECKSUM] {
        let mut crc = crc32c(0, &number.to_be_bytes());
        crc = crc32c(crc, &[self.tag]);
        crc = crc32c(crc, &page.to_be_bytes());

        crc32c(crc, entries).to_be_bytes()
    }
}

/// What it takes to read the files of a grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupFiles {
    /// The grouping's number.
    pub number: u64,

    /// Addresses grouped: those with an `addr_id` below this.
    pub addresses: u32,

    /// Addresses in a group of two or more.
    pub members: u32,
}

/// Why the files of a grouping cannot be written or read.
#[derive(Debug, thiserror::Error)]
pub enum GroupsError {
    /// A file is not there. A newer grouping has taken its place, or it was
    /// lost.
    #[error("the files of grouping {number} are gone")]
    Gone {
        /// The grouping.
        number: u64,
    },

    /// A file does not hold what was written.
    #[error("the {file} file of grouping {number} is damaged")]
    Damaged {
        /// The grouping.
        number: u64,
        /// The file's name.
        file: &'static str,
    },

    /// It was told to stop, and nothing of it is listed.
    #[error("the grouping was stopped before it was done")]
    Stopped,

    /// The sync's cache was not shrunk as far as it was told to.
    #[error(
        "the grouping waits for the address cache to be at most {most} bytes, and it holds {held}"
    )]
    CacheNotShrunk {
        /// What the cache holds.
        held: u64,
        /// What it may.
        most: u64,
    },

    /// Memory was set aside for a grouping that was never started.
    #[error("the grouping was prepared and never started")]
    NotStarted,

    /// The list's entry for the grouping is not one.
    #[error("the list's entry for the grouping of addresses is damaged")]
    Entry,

    /// A file operation failed.
    #[error(transparent)]
    Io(#[from] io::Error),

    /// The logs failed. [`LogError::Reorged`] means: take a new snapshot.
    #[error(transparent)]
    Logs(#[from] LogError),

    /// The memory given does not hold what has to be.
    #[error(
        "grouping {addresses} addresses needs {needed} bytes of memory, {} more than \
         the {ram} it may take: nothing was written",
        needed - ram
    )]
    TooLittle {
        /// The addresses to group.
        addresses: u32,
        /// The bytes needed.
        needed: u64,
        /// The bytes given.
        ram: u64,
    },

    /// A reorg could still reach the block the grouping was to go through.
    #[error("{blocks} saved blocks are too few to group through block {through}")]
    TooHigh {
        /// The block asked for.
        through: u32,
        /// The blocks saved.
        blocks: u32,
    },
}

/// The ids or pairs a long loop takes between two looks at the stop flag.
const STEP: u32 = 1 << 20;

/// About 16 MiB.
const PAGES_PER_SYNC: u64 = 1 << 12;

/// A file being written, a page at a time.
struct Pages {
    file: BufWriter<File>,
    kind: Kind,
    number: u64,
    page: Vec<u8>,
    /// Pages written.
    done: u64,
}

impl Pages {
    fn create(folder: &Path, kind: Kind, number: u64) -> io::Result<Self> {
        Ok(Self {
            file: BufWriter::new(File::create_new(folder.join(kind.name))?),
            kind,
            number,
            page: Vec::with_capacity(kind.payload()),
            done: 0,
        })
    }

    fn push(&mut self, entry: &[u8]) -> io::Result<()> {
        self.page.extend_from_slice(entry);
        if self.page.len() == self.kind.payload() {
            self.end_page()?;
        }

        Ok(())
    }

    fn end_page(&mut self) -> io::Result<()> {
        let sum = self.kind.sum(self.number, self.done, &self.page);
        self.file.write_all(&self.page)?;
        self.file.write_all(&sum)?;
        self.page.clear();
        self.done += 1;
        // Synced as it grows, so that no sync has long to wait for.
        if self.done.is_multiple_of(PAGES_PER_SYNC) {
            self.file.flush()?;
            self.file.get_ref().sync_data()?;
        }

        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        if !self.page.is_empty() {
            self.end_page()?;
        }
        self.file.flush()?;

        self.file.get_ref().sync_all()
    }
}

/// The highest block a grouping of `blocks` blocks may go through: 101
/// below the last one.
pub(crate) fn highest(blocks: u32) -> Option<Height> {
    blocks.checked_sub(UNDO_BLOCKS + 2).map(Height)
}

/// The block a grouping made now goes through, `None` while the chain is too
/// short. It comes from what is saved, never from the blocks appended since:
/// after a crash, reorgs may cut back to 100 below the saved tip.
#[must_use]
pub fn through(logs: &Logs) -> Option<Height> {
    highest(logs.snapshot().blocks())
}

/// The least memory [`build`] takes to group `addresses`.
#[must_use]
pub fn ram_needed(addresses: u32) -> u64 {
    // The members are written after the blocks are read, but the allocator
    // may still hold what a block took.
    held(addresses) + BLOCK_BYTES + SLICE_MIN
}

/// What a grouping holds all along: each address's parent, and a bit.
fn held(addresses: u32) -> u64 {
    u64::from(addresses) * 4 + u64::from(addresses.div_ceil(64)) * 8
}

/// A grouping that [`build`] made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Built {
    /// What it takes to read its files.
    pub files: GroupFiles,

    /// The likely `CoinJoin`s it left out.
    pub coinjoins: u64,
}

/// Groups the addresses of the blocks up to `through` and writes grouping
/// `number` in `dir`, taking at most about `ram_bytes` of memory.
///
/// `saved` is what is saved ([`Logs::snapshot`] or [`Snapshot::open`]), never
/// the writer's [`Logs`] with its unsaved blocks, and `through` is what
/// [`through`] gives for it, or lower.
///
/// # Errors
///
/// Returns [`GroupsError::TooHigh`] or [`GroupsError::TooLittle`] before
/// anything is read or written, [`GroupsError::Logs`] if a block cannot be
/// read, and what writing the files can fail with.
pub fn build(
    saved: &Snapshot,
    through: Height,
    dir: &Path,
    number: u64,
    ram_bytes: u64,
) -> Result<Built, GroupsError> {
    let addresses = addresses_through(saved, through)?;
    let needed = ram_needed(addresses);
    if ram_bytes < needed {
        return Err(GroupsError::TooLittle {
            addresses,
            needed,
            ram: ram_bytes,
        });
    }

    let go = AtomicBool::new(false);
    group(saved, through, addresses, dir, number, ram_bytes, &go)
}

/// An error if `stop` was set.
fn go_on(stop: &AtomicBool) -> Result<(), GroupsError> {
    if stop.load(Ordering::Relaxed) {
        return Err(GroupsError::Stopped);
    }
    Ok(())
}

/// How many addresses the blocks up to `through` have, if no reorg can
/// reach them.
pub(crate) fn addresses_through(saved: &Snapshot, through: Height) -> Result<u32, GroupsError> {
    let blocks = saved.blocks();
    let next = Height(through.0.saturating_add(1));
    let record = match highest(blocks) {
        Some(highest) if through <= highest => saved.block(next)?,
        _ => None,
    };
    let Some(record) = record else {
        return Err(GroupsError::TooHigh {
            through: through.0,
            blocks,
        });
    };

    Ok(record.first_addr_id.0)
}

/// [`build`] once it is known that it can be. It reads no block above
/// `through`, so a snapshot that a reorg has cut down to it serves.
pub(crate) fn group(
    saved: &Snapshot,
    through: Height,
    addresses: u32,
    dir: &Path,
    number: u64,
    ram_bytes: u64,
    stop: &AtomicBool,
) -> Result<Built, GroupsError> {
    let mut groups = UnionFind::new(addresses);
    let mut coinjoins = 0;
    for height in 0..=through.0 {
        go_on(stop)?;
        let rows = saved
            .links_block(Height(height))?
            .ok_or(LogError::NoBlock { height })?;
        coinjoins += join(&mut groups, &rows);
    }
    let slice = ram_bytes - held(addresses) - BLOCK_BYTES;
    let files = write(dir, number, groups, slice, stop)?;

    Ok(Built { files, coinjoins })
}

/// Joins the input addresses of each transaction of a block, and returns how
/// many likely `CoinJoin`s it left out. The first is the coinbase, whose
/// inputs are coins it made unspendable, not ones spent together.
fn join(groups: &mut UnionFind, rows: &[LinksValue]) -> u64 {
    let mut coinjoins = 0;
    for row in rows.iter().skip(1) {
        // One entry per address: the inputs are distinct.
        if row.inputs.len() >= MIN_EQUAL_OUTPUTS {
            let amounts: Vec<u64> = row.outputs.iter().map(|entry| entry.amount).collect();
            if is_likely_coinjoin(row.inputs.len(), &amounts) {
                coinjoins += 1;
                continue;
            }
        }
        let mut inputs = row.inputs.iter().map(|entry| entry.addr_id.0);
        if let Some(first) = inputs.next() {
            for other in inputs {
                groups.union(first, other);
            }
        }
    }

    coinjoins
}

/// Writes the files of grouping `number` in `<dir>/<number>/`, and syncs
/// them and the folders. `dir` is made if it is not there, but its parent
/// has to be.
///
/// Takes the memory of the union-find, a bit for each address, and up to
/// `slice_bytes` for a part of the members at a time: a smaller slice means
/// more passes over the addresses, and the same files.
///
/// # Errors
///
/// Returns [`GroupsError::Io`] if the folder of the grouping is there
/// already, which is left as it is, or a write or a sync fails. What was
/// written stays, for the caller to delete.
fn write(
    dir: &Path,
    number: u64,
    groups: UnionFind,
    slice_bytes: u64,
    stop: &AtomicBool,
) -> Result<GroupFiles, GroupsError> {
    let made = !dir.try_exists()?;
    if made {
        fs::create_dir(dir)?;
    }
    let folder = dir.join(number.to_string());
    fs::create_dir(&folder)?;

    let addresses = groups.len();
    let roots = groups.into_roots(STEP, || go_on(stop))?;
    let mut file = Pages::create(&folder, ROOTS, number)?;
    for (id, root) in (0_u32..).zip(&roots) {
        if id.is_multiple_of(ROOTS.per_page) {
            go_on(stop)?;
        }
        file.push(&root.to_be_bytes())?;
    }
    file.finish()?;
    let members = write_members(&folder, number, &roots, slice_bytes, stop)?;

    sync_dir(&folder)?;
    sync_dir(dir)?;
    if made && let Some(parent) = dir.parent() {
        sync_dir(parent)?;
    }

    Ok(GroupFiles {
        number,
        addresses,
        members,
    })
}

/// Writes (root, id) for every id of a group of two or more, in order,
/// taking the smallest pairs still to write in each pass over `roots`.
fn write_members(
    folder: &Path,
    number: u64,
    roots: &[u32],
    slice_bytes: u64,
    stop: &AtomicBool,
) -> Result<u32, GroupsError> {
    // A root is in a group only if another address has it as root.
    let mut shared = vec![0_u64; roots.len().div_ceil(64)];
    for (id, &root) in (0_u32..).zip(roots) {
        if id.is_multiple_of(STEP) {
            go_on(stop)?;
        }
        if root != id {
            shared[root as usize / 64] |= 1 << (root % 64);
        }
    }
    let grouped =
        |id: u32, root: u32| root != id || shared[id as usize / 64] & (1 << (id % 64)) != 0;

    // A pass holds up to twice as many pairs as it writes.
    let most = usize::try_from(slice_bytes / 16)
        .unwrap_or(usize::MAX)
        .clamp(1, roots.len().max(1));
    let mut file = Pages::create(folder, MEMBERS, number)?;
    // At its full size from the start, so that growing does not take more.
    let mut pairs: Vec<(u32, u32)> = Vec::with_capacity((most * 2).min(roots.len()));
    let mut written = None;
    let mut members = 0_u32;
    loop {
        go_on(stop)?;
        // The smallest pair this pass has had to leave.
        let mut left = None;
        pairs.clear();
        for (id, &root) in (0_u32..).zip(roots) {
            if id.is_multiple_of(STEP) {
                go_on(stop)?;
            }
            let pair = (root, id);
            if !grouped(id, root)
                || written.is_some_and(|written| pair <= written)
                || left.is_some_and(|left| pair >= left)
            {
                continue;
            }
            pairs.push(pair);
            if pairs.len() == most * 2 {
                left = Some(*pairs.select_nth_unstable(most).1);
                pairs.truncate(most);
            }
        }
        sort(&mut pairs, stop)?;
        let more = left.is_some() || pairs.len() > most;
        pairs.truncate(most);
        for &(root, id) in &pairs {
            if members.is_multiple_of(STEP) {
                go_on(stop)?;
            }
            let mut entry = [0; 8];
            entry[..4].copy_from_slice(&root.to_be_bytes());
            entry[4..].copy_from_slice(&id.to_be_bytes());
            file.push(&entry)?;
            members += 1;
        }
        if !more {
            break;
        }
        written = pairs.last().copied();
    }
    file.finish()?;

    Ok(members)
}

/// Sorts a piece at a time, looking at `stop` in between, and takes no
/// memory beside.
fn sort(pairs: &mut [(u32, u32)], stop: &AtomicBool) -> Result<(), GroupsError> {
    go_on(stop)?;
    if pairs.len() <= STEP as usize {
        pairs.sort_unstable();
        return Ok(());
    }
    let middle = pairs.len() / 2;
    let (before, _, after) = pairs.select_nth_unstable(middle);
    sort(before, stop)?;
    sort(after, stop)
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// The files of one grouping, open to read. They stay readable while this is
/// held, also after they are deleted.
#[derive(Debug)]
pub struct Groups {
    files: GroupFiles,
    roots: File,
    members: File,
}

impl Groups {
    /// Opens the files of a grouping in `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`GroupsError::Gone`] if a file is not there,
    /// [`GroupsError::Damaged`] if one is not as long as `files` says, or an
    /// error if one cannot be opened.
    pub fn open(dir: &Path, files: GroupFiles) -> Result<Self, GroupsError> {
        let number = files.number;
        let folder = dir.join(number.to_string());
        let open = |kind: Kind, entries| {
            let file = File::open(folder.join(kind.name)).map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound {
                    GroupsError::Gone { number }
                } else {
                    error.into()
                }
            })?;
            if file.metadata()?.len() != kind.file_bytes(entries) {
                return Err(GroupsError::Damaged {
                    number,
                    file: kind.name,
                });
            }
            Ok(file)
        };

        Ok(Self {
            roots: open(ROOTS, files.addresses)?,
            members: open(MEMBERS, files.members)?,
            files,
        })
    }

    /// What the files were opened with.
    #[must_use]
    pub fn files(&self) -> GroupFiles {
        self.files
    }

    /// The group of an address: the address itself if it is alone, or newer
    /// than the grouping.
    ///
    /// # Errors
    ///
    /// Returns an error if the page cannot be read or is damaged.
    pub fn group_of(&self, addr_id: AddrId) -> Result<AddrId, GroupsError> {
        if addr_id.0 >= self.files.addresses {
            return Ok(addr_id);
        }
        let per_page = ROOTS.per_page;
        let page = self.page(
            &self.roots,
            ROOTS,
            self.files.addresses,
            addr_id.0 / per_page,
        )?;

        Ok(AddrId(word(&page, (addr_id.0 % per_page) as usize * 4)))
    }

    /// The addresses of the group named `group`, in `addr_id` order, read a
    /// page at a time. There are none for an id that names no group of two or
    /// more.
    ///
    /// # Errors
    ///
    /// Returns an error if a page cannot be read or is damaged, here or
    /// from the iterator, which ends after it.
    pub fn members(
        &self,
        group: AddrId,
    ) -> Result<impl Iterator<Item = Result<AddrId, GroupsError>> + '_, GroupsError> {
        let count = self.files.members;
        let pages = count.div_ceil(MEMBERS.per_page);
        let pair = |page: &[u8], at: usize| (word(page, at * 8), word(page, at * 8 + 4));

        // The first page whose last pair is not before the group.
        let (mut low, mut high) = (0, pages);
        while low < high {
            let middle = low + (high - low) / 2;
            let page = self.page(&self.members, MEMBERS, count, middle)?;
            if pair(&page, page.len() / 8 - 1).0 < group.0 {
                low = middle + 1;
            } else {
                high = middle;
            }
        }

        let mut next = low;
        let mut page = Vec::new();
        let mut at = 0;
        Ok(std::iter::from_fn(move || {
            loop {
                if at * 8 == page.len() {
                    if next >= pages {
                        return None;
                    }
                    match self.page(&self.members, MEMBERS, count, next) {
                        Ok(read) => page = read,
                        Err(error) => {
                            (next, page, at) = (pages, Vec::new(), 0);
                            return Some(Err(error));
                        }
                    }
                    next += 1;
                    at = 0;
                }
                let (of, id) = pair(&page, at);
                at += 1;
                if of > group.0 {
                    (next, page, at) = (pages, Vec::new(), 0);
                    return None;
                }
                if of == group.0 {
                    return Some(Ok(AddrId(id)));
                }
            }
        }))
    }

    /// The entries of page `page` of a file of `entries`, checked.
    fn page(
        &self,
        file: &File,
        kind: Kind,
        entries: u32,
        page: u32,
    ) -> Result<Vec<u8>, GroupsError> {
        let held = (entries - page * kind.per_page).min(kind.per_page);
        let held = (held * kind.entry) as usize;
        let mut bytes = vec![0; held + CHECKSUM];
        let offset = u64::from(page) * kind.page_bytes();
        let damaged = || GroupsError::Damaged {
            number: self.files.number,
            file: kind.name,
        };
        file.read_exact_at(&mut bytes, offset)
            .map_err(|error| match error.kind() {
                io::ErrorKind::UnexpectedEof => damaged(),
                _ => error.into(),
            })?;
        if bytes[held..] != kind.sum(self.files.number, u64::from(page), &bytes[..held]) {
            return Err(damaged());
        }
        bytes.truncate(held);

        Ok(bytes)
    }
}

fn word(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_be_bytes(word)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};

    use codec::records::links::LinksEntry;
    use testkit::chain::{Expected, ExpectedBlock, Step, coinjoins, generate};

    use crate::{Block, Engine, Error};

    use super::*;

    /// [`super::write`], never stopped.
    fn write(
        dir: &Path,
        number: u64,
        groups: UnionFind,
        slice_bytes: u64,
    ) -> Result<GroupFiles, GroupsError> {
        super::write(dir, number, groups, slice_bytes, &AtomicBool::new(false))
    }

    const ADDRESSES: u32 = 6_000;

    /// A grouping with one group of 2,000, many small ones and lone
    /// addresses, their ids spread over the pages.
    fn grouping() -> UnionFind {
        let mut groups = UnionFind::new(ADDRESSES);
        for id in (10..ADDRESSES).step_by(3) {
            groups.union(7, id);
        }
        let mut seed = 1_u64;
        for _ in 0..1_500 {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let a = u32::try_from((seed >> 33) % u64::from(ADDRESSES)).unwrap();
            let b = (a + 1 + u32::try_from(seed % 90).unwrap()) % ADDRESSES;
            if a % 3 != 1 && b % 3 != 1 {
                groups.union(a, b);
            }
        }
        groups
    }

    /// The members of every group of two or more, worked out the plain way.
    fn expected(mut groups: UnionFind) -> BTreeMap<u32, Vec<u32>> {
        let mut all = BTreeMap::<u32, Vec<u32>>::new();
        for id in 0..groups.len() {
            all.entry(groups.find(id)).or_default().push(id);
        }
        all.retain(|_, members| members.len() > 1);
        all
    }

    fn members(groups: &Groups, group: u32) -> Vec<u32> {
        groups
            .members(AddrId(group))
            .unwrap()
            .map(|id| id.unwrap().0)
            .collect()
    }

    fn bytes(dir: &Path, number: u64) -> [Vec<u8>; 2] {
        [ROOTS, MEMBERS].map(|kind| fs::read(dir.join(format!("{number}/{}", kind.name))).unwrap())
    }

    #[test]
    fn every_group_and_member_is_read_back() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("clusters");
        let files = write(&dir, 1, grouping(), 1 << 20).unwrap();
        let expected = expected(grouping());
        assert_eq!(files.addresses, ADDRESSES);
        let held: usize = expected.values().map(Vec::len).sum();
        assert_eq!(files.members as usize, held);
        assert!(
            expected[&7].len() > 2 * MEMBERS.per_page as usize,
            "no big group"
        );

        let groups = Groups::open(&dir, files).unwrap();
        let mut roots = grouping();
        for id in 0..ADDRESSES + 5 {
            let group = if id < ADDRESSES { roots.find(id) } else { id };
            assert_eq!(groups.group_of(AddrId(id)).unwrap(), AddrId(group));
            let wanted = expected.get(&id).cloned().unwrap_or_default();
            assert_eq!(members(&groups, id), wanted, "group {id}");
        }
    }

    #[test]
    fn a_small_slice_gives_the_same_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("clusters");
        write(&dir, 3, grouping(), u64::MAX).unwrap();
        let whole = bytes(&dir, 3);
        // A few pairs a pass, about a page of them, and about the big group.
        for slice in [16 * 7, 16 * 511, 16 * 2_000] {
            let other = temp.path().join(format!("slice {slice}"));
            write(&other, 3, grouping(), slice).unwrap();
            assert_eq!(bytes(&other, 3), whole, "slice {slice}");
        }
    }

    #[test]
    fn one_pair_a_pass_gives_the_files_too() {
        let temp = tempfile::tempdir().unwrap();
        let mut groups = UnionFind::new(9);
        groups.union(8, 2);
        groups.union(5, 1);
        groups.union(2, 6);
        let files = write(temp.path(), 1, groups, 0).unwrap();
        assert_eq!(files.members, 5);
        let groups = Groups::open(temp.path(), files).unwrap();
        assert_eq!(members(&groups, 1), [1, 5]);
        assert_eq!(members(&groups, 2), [2, 6, 8]);
    }

    #[test]
    fn no_address_and_no_group_are_files_too() {
        let temp = tempfile::tempdir().unwrap();
        for (number, addresses) in [(1, 0), (2, 5)] {
            let files = write(temp.path(), number, UnionFind::new(addresses), 1 << 20).unwrap();
            assert_eq!(files.members, 0);
            let groups = Groups::open(temp.path(), files).unwrap();
            assert_eq!(groups.group_of(AddrId(3)).unwrap(), AddrId(3));
            assert_eq!(members(&groups, 3), [] as [u32; 0]);
        }
    }

    #[test]
    fn a_grouping_is_never_written_over() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), 1, grouping(), 1 << 20).unwrap();
        let before = bytes(temp.path(), 1);
        assert!(matches!(
            write(temp.path(), 1, UnionFind::new(3), 1 << 20),
            Err(GroupsError::Io(_))
        ));
        assert_eq!(bytes(temp.path(), 1), before);
    }

    #[test]
    fn open_files_are_read_after_they_are_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let files = write(temp.path(), 1, grouping(), 1 << 20).unwrap();
        let groups = Groups::open(temp.path(), files).unwrap();
        fs::remove_dir_all(temp.path().join("1")).unwrap();
        assert_eq!(groups.group_of(AddrId(10)).unwrap(), AddrId(7));
        assert!(members(&groups, 7).len() > 1_000);
        assert!(matches!(
            Groups::open(temp.path(), files),
            Err(GroupsError::Gone { number: 1 })
        ));
    }

    #[test]
    fn damaged_short_and_misplaced_files_are_told() {
        let temp = tempfile::tempdir().unwrap();
        let files = write(temp.path(), 1, grouping(), 1 << 20).unwrap();
        let roots = temp.path().join("1/roots");
        let good = fs::read(&roots).unwrap();

        // One bit of the second page: that page only.
        let mut bad = good.clone();
        bad[5_000] ^= 1;
        fs::write(&roots, &bad).unwrap();
        let groups = Groups::open(temp.path(), files).unwrap();
        assert!(groups.group_of(AddrId(0)).is_ok());
        assert!(matches!(
            groups.group_of(AddrId(1_100)),
            Err(GroupsError::Damaged { file: "roots", .. })
        ));

        // The first page in the place of the second.
        let mut moved = good.clone();
        moved.copy_within(0..4_096, 4_096);
        fs::write(&roots, &moved).unwrap();
        let groups = Groups::open(temp.path(), files).unwrap();
        assert!(groups.group_of(AddrId(1_100)).is_err());

        fs::write(&roots, &good[..good.len() - 1]).unwrap();
        assert!(matches!(
            Groups::open(temp.path(), files),
            Err(GroupsError::Damaged { file: "roots", .. })
        ));
        fs::write(&roots, &good).unwrap();

        // The files of one grouping under the number of another.
        fs::rename(temp.path().join("1"), temp.path().join("2")).unwrap();
        let other = GroupFiles { number: 2, ..files };
        let groups = Groups::open(temp.path(), other).unwrap();
        assert!(groups.group_of(AddrId(0)).is_err());
        assert!(groups.members(AddrId(7)).is_err());
    }

    /// Appends blocks to `logs` as they are, and saves them.
    fn save(logs: &mut Logs, blocks: &[ExpectedBlock], addresses: &[[u8; 32]]) {
        for (height, block) in blocks.iter().enumerate() {
            let first = block.first_addr_id as usize;
            let next = blocks
                .get(height + 1)
                .map_or(addresses.len(), |next| next.first_addr_id as usize);
            logs.append(logs::Block {
                hash: block.hash,
                header_time: block.header_time,
                bits: 0,
                links: &block.links,
                new_addresses: &addresses[first..next],
                created: &[],
                spent: &[],
            })
            .unwrap();
        }
        let done = logs.start_commit().unwrap().run(&[]).unwrap();
        logs.finish_commit(done).unwrap();
    }

    /// The groups worked out the plain way, by a search of the graph whose
    /// edges are the inputs spent together: the group of each of the first
    /// `addresses`, and the `CoinJoin`s left out, told by a rule of its own.
    fn searched(blocks: &[ExpectedBlock], addresses: u32) -> (Vec<u32>, u64) {
        let mut edges = vec![Vec::new(); addresses as usize];
        let mut coinjoins = 0;
        for block in blocks {
            for row in &block.links[1..] {
                let mut values = BTreeMap::<u64, u32>::new();
                for output in &row.outputs {
                    *values.entry(output.amount).or_default() += 1;
                }
                if row.inputs.len() >= 5 && values.values().any(|&count| count >= 5) {
                    coinjoins += 1;
                    continue;
                }
                for other in row.inputs.iter().skip(1) {
                    let (a, b) = (row.inputs[0].addr_id.0, other.addr_id.0);
                    edges[a as usize].push(b);
                    edges[b as usize].push(a);
                }
            }
        }

        let mut group = vec![None; addresses as usize];
        for start in 0..addresses {
            if group[start as usize].is_some() {
                continue;
            }
            group[start as usize] = Some(start);
            let mut queue = VecDeque::from([start]);
            while let Some(id) = queue.pop_front() {
                for &next in &edges[id as usize] {
                    if group[next as usize].is_none() {
                        group[next as usize] = Some(start);
                        queue.push_back(next);
                    }
                }
            }
        }

        (group.into_iter().map(Option::unwrap).collect(), coinjoins)
    }

    /// Panics unless the grouping is what the search finds. Returns how many
    /// groups of two or more there are.
    fn check(dir: &Path, built: Built, blocks: &[ExpectedBlock], addresses: u32) -> usize {
        let (group, coinjoins) = searched(blocks, addresses);
        assert_eq!(built.coinjoins, coinjoins);
        assert_eq!(built.files.addresses, addresses);
        let groups = Groups::open(dir, built.files).unwrap();
        let mut wanted = BTreeMap::<u32, Vec<u32>>::new();
        for (id, &root) in (0..).zip(&group) {
            assert_eq!(groups.group_of(AddrId(id)).unwrap(), AddrId(root), "{id}");
            wanted.entry(root).or_default().push(id);
        }
        wanted.retain(|_, ids| ids.len() > 1);
        for id in 0..addresses {
            let ids = wanted.get(&id).cloned().unwrap_or_default();
            assert_eq!(members(&groups, id), ids, "group {id}");
        }
        let held: usize = wanted.values().map(Vec::len).sum();
        assert_eq!(built.files.members as usize, held);

        wanted.len()
    }

    #[test]
    fn the_grouping_of_a_chain_is_what_a_search_finds() {
        let mut found = 0;
        for seed in 0..6 {
            let mut chain = Vec::new();
            for step in generate(seed).0 {
                match step {
                    Step::Block(block) => chain.push(block),
                    Step::Reorg(depth) => chain.truncate(chain.len() - depth),
                    Step::Refused(_) => {}
                }
            }
            let expected = Expected::of(&chain);
            let temp = tempfile::tempdir().unwrap();
            let mut logs = Logs::create(temp.path().join("logs")).unwrap();
            save(&mut logs, &expected.blocks, &expected.addresses);
            let Some(last) = through(&logs) else {
                continue;
            };
            assert_eq!(last.0 as usize, chain.len() - 102);

            let dir = temp.path().join("clusters");
            for (number, last) in (1..).zip([last, Height(last.0 / 2), Height(0)]) {
                let addresses = expected.blocks[last.0 as usize + 1].first_addr_id;
                let blocks = &expected.blocks[..=last.0 as usize];
                let built = build(&logs.snapshot(), last, &dir, number, 1 << 30).unwrap();
                found += check(&dir, built, blocks, addresses);

                // With the least memory, the same files.
                let tight = temp.path().join(format!("tight {number}"));
                let ram = ram_needed(addresses);
                let again = build(&logs.snapshot(), last, &tight, number, ram).unwrap();
                assert_eq!(again, built);
                assert_eq!(bytes(&tight, number), bytes(&dir, number));
            }
        }
        assert!(found > 20, "the chains group too little: {found}");
    }

    #[test]
    fn every_shape_of_the_coinjoin_chain_is_grouped_by_the_rule() {
        let (chain, shapes) = coinjoins();
        let expected = Expected::of(&chain);
        let temp = tempfile::tempdir().unwrap();
        let mut logs = Logs::create(temp.path().join("logs")).unwrap();
        save(&mut logs, &expected.blocks, &expected.addresses);
        let last = through(&logs).unwrap();
        assert!(shapes.iter().all(|shape| shape.height <= last.0 as usize));

        let dir = temp.path().join("clusters");
        let built = build(&logs.snapshot(), last, &dir, 1, 1 << 30).unwrap();
        let addresses = expected.blocks[last.0 as usize + 1].first_addr_id;
        check(&dir, built, &expected.blocks[..=last.0 as usize], addresses);

        let groups = Groups::open(&dir, built.files).unwrap();
        let skipped = shapes.iter().filter(|shape| shape.skipped).count();
        assert_eq!(built.coinjoins, skipped as u64);
        assert!(skipped > 0);
        for shape in &shapes {
            let row = &expected.blocks[shape.height].links[shape.tx_index];
            let amounts: Vec<u64> = row.outputs.iter().map(|entry| entry.amount).collect();
            assert_eq!(
                is_likely_coinjoin(row.inputs.len(), &amounts),
                shape.skipped,
                "{}",
                shape.what
            );
            // Its addresses are its own: joined by it, or not at all.
            let of: BTreeSet<u32> = row
                .inputs
                .iter()
                .map(|entry| groups.group_of(entry.addr_id).unwrap().0)
                .collect();
            if shape.skipped {
                assert_eq!(of.len(), row.inputs.len(), "{}", shape.what);
            } else {
                assert!(of.len() <= 1, "{}", shape.what);
            }
        }
        let largest = (0..addresses).map(|id| members(&groups, id).len()).max();
        assert!(largest > Some(MEMBERS.per_page as usize), "{largest:?}");
    }

    fn row(inputs: &[u32], outputs: &[u64]) -> LinksValue {
        LinksValue {
            inputs: inputs
                .iter()
                .map(|&id| LinksEntry {
                    addr_id: AddrId(id),
                    amount: 1,
                })
                .collect(),
            outputs: (50..)
                .zip(outputs)
                .map(|(id, &amount)| LinksEntry {
                    addr_id: AddrId(id),
                    amount,
                })
                .collect(),
        }
    }

    /// Blocks 0 to 101, block 0 with `rows`, over 60 addresses.
    fn chain_of(rows: &[LinksValue]) -> (Vec<ExpectedBlock>, Vec<[u8; 32]>) {
        let addresses: Vec<[u8; 32]> = (0..60).map(|id| [id; 32]).collect();
        let blocks = (0..102_u8)
            .map(|height| ExpectedBlock {
                hash: [height; 32],
                header_time: u32::from(height),
                day: 0,
                links: if height == 0 {
                    rows.to_vec()
                } else {
                    vec![row(&[], &[1])]
                },
                first_addr_id: if height == 0 { 0 } else { 60 },
            })
            .collect();

        (blocks, addresses)
    }

    #[test]
    fn coinjoins_and_coinbases_join_nothing() {
        let (blocks, addresses) = chain_of(&[
            // A coinbase that lists coins it made unspendable.
            row(&[40, 41], &[7]),
            // Five inputs and five equal outputs.
            row(&[10, 11, 12, 13, 14], &[9; 5]),
            // One input short, and one equal output short.
            row(&[20, 21, 22, 23], &[9; 5]),
            row(&[30, 31, 32, 33, 34], &[9, 9, 9, 9, 8]),
        ]);
        let temp = tempfile::tempdir().unwrap();
        let mut logs = Logs::create(temp.path().join("logs")).unwrap();
        save(&mut logs, &blocks, &addresses);
        assert_eq!(through(&logs), Some(Height(0)));

        let dir = temp.path().join("clusters");
        let built = build(&logs.snapshot(), Height(0), &dir, 1, 1 << 30).unwrap();
        // Block 0 has all the addresses, and the first block is its own
        // coinbase.
        assert_eq!(built.coinjoins, 1);
        assert_eq!(check(&dir, built, &blocks[..1], 60), 2);
    }

    #[test]
    fn a_build_that_cannot_be_is_refused_and_writes_nothing() {
        let (blocks, addresses) = chain_of(&[row(&[], &[7])]);
        let temp = tempfile::tempdir().unwrap();
        let mut logs = Logs::create(temp.path().join("logs")).unwrap();
        save(&mut logs, &blocks, &addresses);
        let dir = temp.path().join("clusters");
        let saved = logs.snapshot();

        assert!(matches!(
            build(&saved, Height(1), &dir, 1, 1 << 30),
            Err(GroupsError::TooHigh {
                through: 1,
                blocks: 102
            })
        ));
        let needed = ram_needed(60);
        let refused = build(&saved, Height(0), &dir, 1, needed - 1).unwrap_err();
        assert_eq!(
            refused.to_string(),
            format!(
                "grouping 60 addresses needs {needed} bytes of memory, 1 more than the {} \
                 it may take: nothing was written",
                needed - 1
            )
        );
        assert!(!dir.exists());
        build(&saved, Height(0), &dir, 1, needed).unwrap();
    }

    const RAM: u64 = 1 << 30;

    /// Appends a block whose coinbase pays one new address.
    fn append(engine: &mut Engine) {
        let height = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&height.to_be_bytes());
        let addr_id = engine.next_addr_id().unwrap();
        engine
            .append(Block {
                hash,
                header_time: height,
                bits: 0,
                links: &[LinksValue {
                    inputs: Vec::new(),
                    outputs: vec![LinksEntry { addr_id, amount: 1 }],
                }],
                new_addresses: &[hash],
                created: &[],
                spent: &[],
            })
            .unwrap();
    }

    #[test]
    fn a_grouping_stops_below_the_floor_that_a_restart_leaves() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("engine");
        let dir = temp.path().join("clusters");
        let mut engine = Engine::open(&folder, RAM).unwrap();
        for _ in 0..250 {
            append(&mut engine);
        }
        engine.save().unwrap();
        // 50 blocks that are in memory only: a tip of 299, and a saved one
        // of 249.
        for _ in 0..50 {
            append(&mut engine);
        }
        let last = through(&engine.logs).unwrap();
        assert_eq!(last, Height(249 - 101));
        assert!(matches!(
            build(&engine.logs.snapshot(), Height(last.0 + 1), &dir, 1, RAM),
            Err(GroupsError::TooHigh { .. })
        ));
        let built = build(&engine.logs.snapshot(), last, &dir, 1, RAM).unwrap();
        drop(engine);

        // After the restart, the floor is one block above the grouping: a
        // reorg can take that block and no more, and no id of the grouping
        // is given out again.
        let mut engine = Engine::open(&folder, RAM).unwrap();
        assert_eq!(through(&engine.logs), Some(last));
        engine.cut_to(Height(200)).unwrap();
        engine.cut_to(last).unwrap();
        assert!(matches!(
            engine.cut_to(Height(last.0 - 1)),
            Err(Error::Settled { floor, .. }) if floor == last.0 + 1
        ));
        assert_eq!(engine.next_addr_id().unwrap().0, built.files.addresses);
    }
}
