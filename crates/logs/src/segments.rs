//! A log kept in several files, so that its old end can be deleted.
//!
//! Offsets are those of the whole log. A file is named by the offset it
//! starts at, in units of `unit` bytes, and a new one is started once the
//! last has reached `limit` bytes. One write goes whole into one file.
//! Where the log starts and ends is kept by the list.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{LogError, sync_dir};

#[derive(Debug, Clone)]
struct Segment {
    start: u64,
    /// Shared with the snapshots, which can so still read a deleted file.
    file: Arc<File>,
}

#[derive(Debug, Clone)]
pub(crate) struct Segments {
    /// The log's directory name, for errors.
    name: &'static str,
    dir: PathBuf,
    unit: u64,
    limit: u64,

    /// In offset order.
    files: Vec<Segment>,

    /// The first segment written since the last sync.
    unsynced: Option<usize>,

    /// Whether a file was created or deleted since the last sync.
    dir_changed: bool,
}

impl Segments {
    /// Opens the files of `dir/name`, changing nothing. Only a writer asks
    /// for `write`.
    pub(crate) fn open(
        dir: &Path,
        name: &'static str,
        unit: u64,
        limit: u64,
        write: bool,
    ) -> Result<Self, LogError> {
        let dir = dir.join(name);
        let mut files = Vec::new();

        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let Some(start) = start_of(&path, unit) else {
                continue;
            };
            let file = match OpenOptions::new().read(true).write(write).open(&path) {
                Ok(file) => file,
                // The writer deleted it since it was listed. If the log
                // still needs it, `check` says so.
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            files.push(Segment {
                start,
                file: Arc::new(file),
            });
        }
        files.sort_unstable_by_key(|segment| segment.start);

        Ok(Self {
            name,
            dir,
            unit,
            limit,
            files,
            unsynced: None,
            dir_changed: false,
        })
    }

    /// Whether no file holds a byte.
    pub(crate) fn holds_nothing(&self) -> Result<bool, LogError> {
        for segment in &self.files {
            if segment.file.metadata()?.len() > 0 {
                return Ok(false);
            }
        }

        Ok(true)
    }

    /// Fails unless the files hold the log from `from` to `len`, without
    /// gaps.
    pub(crate) fn check(&self, from: u64, len: u64) -> Result<(), LogError> {
        if len <= from {
            return Ok(());
        }
        let mut held = from;
        let first = self
            .files
            .partition_point(|segment| segment.start <= from)
            .checked_sub(1);

        for segment in first.map_or(&[][..], |first| &self.files[first..]) {
            if held >= len || segment.start > held {
                break;
            }
            held = held.max(segment.start + segment.file.metadata()?.len());
        }

        if held < len {
            return Err(LogError::TooShort {
                file: self.file_at(held),
                expected: len,
                actual: held,
            });
        }

        Ok(())
    }

    /// The file that holds `offset`, or would, for errors.
    pub(crate) fn file_at(&self, offset: u64) -> String {
        let start = self.holding(offset).map_or(offset, |segment| segment.start);

        format!("{}/{:020}.log", self.name, start / self.unit)
    }

    fn holding(&self, offset: u64) -> Option<&Segment> {
        let next = self
            .files
            .partition_point(|segment| segment.start <= offset);

        next.checked_sub(1).map(|index| &self.files[index])
    }

    /// Writes `bytes` at `offset`, the end of the log.
    pub(crate) fn write(&mut self, offset: u64, bytes: &[u8]) -> Result<(), LogError> {
        let full = self
            .files
            .last()
            .is_none_or(|last| offset - last.start >= self.limit);

        if full {
            // What a failed write may have left past the end goes first.
            if let Some(last) = self.files.last() {
                last.file.set_len(offset - last.start)?;
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(self.path(offset))?;
            self.files.push(Segment {
                start: offset,
                file: Arc::new(file),
            });
            self.dir_changed = true;
        }

        let index = self.files.len() - 1;
        let last = &self.files[index];
        last.file.write_all_at(bytes, offset - last.start)?;
        self.unsynced = Some(self.unsynced.map_or(index, |first| first.min(index)));

        Ok(())
    }

    /// Fills `bytes` from `offset`, all from the file that holds it.
    pub(crate) fn read(&self, offset: u64, bytes: &mut [u8]) -> Result<(), LogError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let segment = self
            .holding(offset)
            .ok_or_else(|| LogError::damaged(self.file_at(offset), offset, "no file holds it"))?;

        segment
            .file
            .read_exact_at(bytes, offset - segment.start)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::UnexpectedEof {
                    LogError::damaged(self.file_at(offset), offset, "the file ends before it")
                } else {
                    error.into()
                }
            })
    }

    /// Ends the log at `len`.
    pub(crate) fn truncate(&mut self, len: u64) -> Result<(), LogError> {
        while let Some(last) = self.files.last() {
            if last.start < len {
                break;
            }
            fs::remove_file(self.path(last.start))?;
            self.files.pop();
            self.dir_changed = true;
        }

        if let Some(last) = self.files.last() {
            last.file.set_len(len - last.start)?;
        }
        let last = self.files.len().checked_sub(1);
        self.unsynced = self
            .unsynced
            .zip(last)
            .map(|(first, last)| first.min(last))
            .or(last);

        Ok(())
    }

    /// Where the log could start if everything before `floor` were not
    /// needed: the start of the file that holds `floor`.
    pub(crate) fn start_for(&self, floor: u64) -> u64 {
        self.holding(floor).map_or(0, |segment| segment.start)
    }

    /// Deletes the files that end at or before `start`. The last file
    /// stays.
    pub(crate) fn delete_before(&mut self, start: u64) -> Result<(), LogError> {
        while self.files.get(1).is_some_and(|next| next.start <= start) {
            fs::remove_file(self.path(self.files[0].start))?;
            self.files.remove(0);
            self.unsynced = self.unsynced.map(|first| first.saturating_sub(1));
            self.dir_changed = true;
        }

        Ok(())
    }

    /// What was written and deleted and is not yet durable, for the caller
    /// to sync. It counts as synced from here on.
    pub(crate) fn take_unsynced(&mut self) -> Unsynced {
        let files = self.unsynced.take().map_or_else(Vec::new, |first| {
            self.files[first..]
                .iter()
                .map(|segment| Arc::clone(&segment.file))
                .collect()
        });
        let dir = std::mem::take(&mut self.dir_changed).then(|| self.dir.clone());

        Unsynced { files, dir }
    }

    fn path(&self, start: u64) -> PathBuf {
        self.dir.join(format!("{:020}.log", start / self.unit))
    }
}

/// Files and a folder to sync, on any thread.
#[derive(Debug)]
pub(crate) struct Unsynced {
    files: Vec<Arc<File>>,
    dir: Option<PathBuf>,
}

impl Unsynced {
    pub(crate) fn sync(self) -> Result<(), LogError> {
        for file in self.files {
            file.sync_data()?;
        }
        if let Some(dir) = self.dir {
            sync_dir(&dir)?;
        }

        Ok(())
    }
}

/// The offset a segment file starts at, or `None` for another file.
fn start_of(path: &Path, unit: u64) -> Option<u64> {
    if path.extension()? != "log" {
        return None;
    }

    path.file_stem()?
        .to_str()?
        .parse::<u64>()
        .ok()?
        .checked_mul(unit)
}
