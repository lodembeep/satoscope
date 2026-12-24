//! What a table keeps in memory, against its share.
//!
//! Block indexes must be loaded. Filters are loaded as far as the share has
//! room, and dropped again when the indexes or a write need that room. A
//! dropped filter is gone for snapshots too, which then read a block they
//! could have skipped. An index stays as long as the writer needs it: of the
//! replaced files, the writer's own view keeps its indexes, counted in the
//! share, and readers' views keep theirs only up to a cap, outside it.
//! The writer never waits for a lookup: a filter that one is in stays, and
//! stays counted, until a later turn.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use crate::file::Reader;
use crate::filter;
use crate::read::Snapshot;
use crate::table::Table;
use crate::{Error, Options};

/// What is counted besides the files of the current snapshot.
pub(crate) struct Ledger<T: Table> {
    /// Replaced files, which only older snapshots can still hold.
    retired: Vec<Weak<Reader<T>>>,
    /// The files of each of the writer's own views.
    own: Vec<Weak<HashSet<u64>>>,
    /// Bytes set aside for writes that are running.
    reserved: Vec<Weak<u64>>,
}

impl<T: Table> Ledger<T> {
    pub(crate) fn new() -> Self {
        Self {
            retired: Vec::new(),
            own: Vec::new(),
            reserved: Vec::new(),
        }
    }

    pub(crate) fn retire(&mut self, file: &Arc<Reader<T>>) {
        self.retired.retain(|file| file.strong_count() > 0);
        self.retired.push(Arc::downgrade(file));
    }

    /// Sets `bytes` aside until the returned token is dropped.
    pub(crate) fn set_aside(&mut self, bytes: u64) -> Arc<u64> {
        self.reserved.retain(|token| token.strong_count() > 0);
        let token = Arc::new(bytes);
        self.reserved.push(Arc::downgrade(&token));
        token
    }

    /// Records a view of the writer's own, of the files `ids`, until the
    /// returned mark is dropped.
    pub(crate) fn keep(&mut self, ids: HashSet<u64>) -> Arc<HashSet<u64>> {
        self.own.retain(|view| view.strong_count() > 0);
        let ids = Arc::new(ids);
        self.own.push(Arc::downgrade(&ids));
        ids
    }

    /// Replaced files that still have their index, oldest first, each with
    /// whether a view of the writer's own holds it.
    fn replaced(&self) -> impl Iterator<Item = (Arc<Reader<T>>, bool)> {
        let own: Vec<_> = self.own.iter().filter_map(Weak::upgrade).collect();

        self.retired
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|file| file.has_index())
            .map(move |file| {
                let kept = own.iter().any(|ids| ids.contains(&file.meta.id));
                (file, kept)
            })
    }

    /// Index bytes of replaced files that the writer's own views hold.
    pub(crate) fn own_bytes(&self) -> u64 {
        self.replaced()
            .filter(|(_, own)| *own)
            .map(|(file, _)| file.index_bytes())
            .sum()
    }

    /// Index bytes of replaced files that only readers' views hold.
    pub(crate) fn view_bytes(&self) -> u64 {
        self.replaced()
            .filter(|(_, own)| !*own)
            .map(|(file, _)| file.index_bytes())
            .sum()
    }

    /// Takes the indexes that only readers hold, oldest first, until they
    /// are no more than `cap`. One that a read is in stays until later.
    pub(crate) fn trim(&self, cap: u64) {
        let mut held = self.view_bytes();
        for (file, own) in self.replaced() {
            if held <= cap {
                break;
            }
            if !own && file.drop_index() {
                held -= file.index_bytes();
            }
        }
    }

    /// Filter bytes of replaced files that a lookup was in when they were to
    /// go. Drops those that are free now.
    pub(crate) fn stuck(&self) -> u64 {
        self.retired
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|file| file.filter_loaded() && !file.drop_filter())
            .map(|file| file.filter_bytes())
            .sum()
    }

    pub(crate) fn reserved(&self) -> u64 {
        self.reserved
            .iter()
            .filter_map(Weak::upgrade)
            .map(|bytes| *bytes)
            .sum()
    }
}

pub(crate) fn index_bytes<T: Table>(table: &Snapshot<T>) -> u64 {
    table.readers().map(|file| file.index_bytes()).sum()
}

/// Indexes and loaded filters of the files of `table`.
pub(crate) fn loaded_bytes<T: Table>(table: &Snapshot<T>) -> u64 {
    table
        .readers()
        .map(|file| {
            let filter = if file.filter_loaded() {
                file.filter_bytes()
            } else {
                0
            };
            file.index_bytes() + filter
        })
        .sum()
}

/// Drops filters, largest first, until `table` takes no more than `room`,
/// and loads them, smallest first, as far as it allows: each one spares
/// about as many reads, so the small ones spare more per byte.
pub(crate) fn fit<T: Table>(table: &Snapshot<T>, room: u64) -> Result<(), Error> {
    let mut held = loaded_bytes(table);
    let mut files: Vec<&Arc<Reader<T>>> = table.readers().collect();
    files.sort_by_key(|file| file.filter_bytes());

    for file in files.iter().rev() {
        if held <= room {
            break;
        }
        if file.filter_loaded() && file.drop_filter() {
            held -= file.filter_bytes();
        }
    }
    for file in files {
        if file.filter_loaded() {
            continue;
        }
        if held.saturating_add(file.filter_bytes()) > room {
            break;
        }
        file.load_filter()?;
        if file.filter_loaded() {
            held += file.filter_bytes();
        }
    }
    Ok(())
}

/// Memory that writing `rows` rows takes on top of what is loaded: the
/// indexes of the new files, and the filter and index of the one being
/// written. The few blocks in use are not counted.
pub(crate) fn writing<T: Table>(options: &Options, rows: u64) -> u64 {
    if rows == 0 {
        return 0;
    }
    let block_bytes = options.block_bytes as u64;
    let data = rows.saturating_mul(T::ROW_BYTES);
    // A run ends a file, and so a block, in each slice it has rows for.
    let slices = 1_u64 << 32_u32.saturating_sub(options.shift);
    let files = slices.min(rows) + data.saturating_mul(2) / options.file_bytes + 1;
    let index = (data / block_bytes + files).saturating_mul(size_of::<(T::Key, u64)>() as u64);

    let in_a_file = rows.min(options.file_bytes / T::ROW_BYTES);
    let mut writer = (in_a_file * T::ROW_BYTES / block_bytes + 1) * (T::KEY_LEN as u64 + 8);
    if options.filter {
        writer += in_a_file * size_of::<u64>() as u64 + filter::size(in_a_file);
    }

    index.saturating_add(writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FAN_IN, Fixed, Store};

    fn rows() -> impl Iterator<Item = ([u8; 36], Option<[u8; 12]>)> {
        (0..=u8::MAX).map(|n| ([n; 36], Some([1; 12])))
    }

    /// A writer that waited here would hang, since the lookup it would wait
    /// for is on its own thread.
    #[test]
    fn a_filter_in_use_stays_counted_and_goes_later() {
        let dir = tempfile::tempdir().unwrap();
        let options = Options {
            ram_bytes: u64::MAX,
            ..Options::hashes()
        };
        let mut store = Store::<Fixed<36, 12>>::open(dir.path(), &[], options).unwrap();
        store.flush(rows()).unwrap();
        let everything = store.held_bytes();
        let snapshot = store.snapshot();
        let indexes = index_bytes(&snapshot);
        let file = snapshot.readers().next().unwrap();
        let filter = file.filter_bytes();
        assert!(filter > 0);

        // Among the current files.
        let lookup = file.hold_filter();
        store.set_ram_bytes(indexes).unwrap();
        assert_eq!(store.held_bytes(), indexes + filter);
        drop(lookup);
        store.set_ram_bytes(indexes).unwrap();
        assert_eq!(store.held_bytes(), indexes);

        // In a file that a merge replaces.
        store.set_ram_bytes(u64::MAX).unwrap();
        assert_eq!(store.held_bytes(), everything);
        let lookup = file.hold_filter();
        for _ in 1..FAN_IN {
            store.flush(rows()).unwrap();
        }
        while store.merge_step().unwrap() {}
        let replaced = file.index_bytes();
        assert_eq!(store.pinned_bytes(), indexes + filter);
        assert!(replaced <= indexes);
        drop(lookup);
        assert_eq!(store.pinned_bytes(), indexes);

        // The index, while a read is in it.
        let read = file.hold_index();
        store.set_views_bytes(0);
        assert_eq!(store.pinned_bytes(), replaced);
        drop(read);
        store.set_views_bytes(0);
        assert_eq!(store.pinned_bytes(), 0);
    }

    #[test]
    fn an_index_takes_what_is_counted() {
        let dir = tempfile::tempdir().unwrap();
        // A row a block, so the indexes have many entries.
        let options = Options {
            block_bytes: 1,
            ram_bytes: u64::MAX,
            ..Options::hashes()
        };
        let mut store = Store::<Fixed<36, 12>>::open(dir.path(), &[], options).unwrap();
        store.flush(rows().take(17 * 7)).unwrap();

        let entry = size_of::<([u8; 36], u64)>() as u64;
        for file in store.snapshot().readers() {
            assert_eq!(file.index_bytes(), file.blocks() as u64 * entry);
        }
    }
}
