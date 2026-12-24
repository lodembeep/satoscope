//! A merge in three steps, so that the long one can run on another thread:
//! [`Store::prepare_merge`](crate::Store::prepare_merge) picks the runs,
//! [`Merge::run`] writes the new files and
//! [`Store::install`](crate::Store::install) swaps them in. The table is
//! read, flushed and committed as before in between.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use crate::file::{self, Reader};
use crate::read::{Run, Scan};
use crate::table::Table;
use crate::{Error, Options, sync_dir, write_files};

/// Held for as long as a merge of a slice is under way.
pub(crate) struct Busy {
    pub(crate) slice: u32,
    /// No file the merge writes has a smaller number.
    pub(crate) first_id: u64,
}

/// The numbers of files that are written and not yet part of the table.
/// Dropping it deletes them, as far as that works.
pub(crate) struct Created {
    dir: PathBuf,
    pub(crate) ids: Vec<u64>,
}

impl Created {
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            ids: Vec::new(),
        }
    }

    /// The files are part of the table now.
    pub(crate) fn keep(&mut self) {
        self.ids.clear();
    }
}

impl Drop for Created {
    fn drop(&mut self) {
        for &id in &self.ids {
            let path = file::path_of(&self.dir, id);
            // What cannot be deleted now goes with the next sweep.
            let _ = fs::remove_file(path.with_added_extension("tmp"));
            let _ = fs::remove_file(path);
        }
    }
}

/// A merge that is picked and not yet run. It reads the files it merges
/// whatever happens to the table meanwhile. Dropping it gives it up.
pub struct Merge<T: Table> {
    pub(crate) dir: PathBuf,
    pub(crate) options: Options,
    pub(crate) next_id: Arc<AtomicU64>,
    pub(crate) inputs: Vec<Run<T>>,
    /// Whether deletes have to stay, because something older is below.
    pub(crate) deletes: bool,
    pub(crate) busy: Arc<Busy>,
    /// The memory set aside for it.
    pub(crate) room: Arc<u64>,
}

/// A merge whose files are written, to be installed. Dropping it deletes
/// them, which has to happen before the table's directory is opened again.
pub struct Merged<T: Table> {
    /// The numbers of the files it replaces, run by run.
    pub(crate) inputs: Vec<Vec<u64>>,
    pub(crate) output: Option<Run<T>>,
    pub(crate) created: Created,
    pub(crate) busy: Arc<Busy>,
    pub(crate) room: Arc<u64>,
}

impl<T: Table> Merge<T> {
    /// The size of the files it reads. What it writes is no larger, so
    /// this is the free disk space it can take.
    #[must_use]
    pub fn input_bytes(&self) -> u64 {
        let files = self.inputs.iter().flat_map(|run| &run.files);
        files.map(|file| file.file_bytes()).sum()
    }

    /// Writes the merged run. It needs no access to the table.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or written. What was
    /// written is then deleted.
    pub fn run(self) -> Result<Merged<T>, Error> {
        let mut created = Created::new(&self.dir);
        let rows = Scan::merging(&self.inputs, self.deletes)?;
        let files = write_files(&self.dir, &self.next_id, self.options, rows, &mut created)?;
        sync_dir(&self.dir)?;
        let level = self.inputs[0].level + 1;

        Ok(Merged {
            inputs: self.inputs.iter().map(numbers).collect(),
            output: (!files.is_empty()).then_some(Run { level, files }),
            created,
            busy: self.busy,
            room: self.room,
        })
    }
}

/// The numbers of a run's files.
pub(crate) fn numbers<T: Table>(run: &Run<T>) -> Vec<u64> {
    run.files.iter().map(|file| file.meta.id).collect()
}

/// The files of the run a merge writes.
pub(crate) fn output_files<T: Table>(
    output: Option<&Run<T>>,
) -> impl Iterator<Item = &Arc<Reader<T>>> {
    output.into_iter().flat_map(|run| &run.files)
}
