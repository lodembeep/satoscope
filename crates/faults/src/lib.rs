#![cfg(target_os = "linux")]
#![deny(missing_docs)]

//! Crash and full-disk injection for the tests of the storage engine
//! (issue #59). Linux only, and only ever a dev-dependency.
//!
//! [`run`] starts a process with a small library loaded in front of the C
//! library (`src/shim.rs`), which counts every file and folder made, write,
//! truncation, sync, rename and deletion under one folder. It can stop the
//! process before any one of them, refuse any one, or fill the disk after
//! any number of bytes. The code under test is not changed, and nothing else loads the
//! library.
//!
//! A test runs one of its own, by name, as that process:
//!
//! ```ignore
//! let mut command = Command::new(std::env::current_exe()?);
//! command.args(["--exact", "tests::the_scenario"]).env(DIR, dir);
//! for change in 1.. {
//!     let run = faults::run(dir, Fault::StopBefore(change), &mut command);
//!     if !run.stopped() {
//!         break;
//!     }
//!     // Open `dir` and check what is in it.
//! }
//! ```
//!
//! Stopping a process loses nothing it wrote, synced or not, so what a power
//! cut could lose is checked apart: [`Run::assert_synced_around`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicU64, Ordering};

// Clippy checks the shim with the workspace's lints. It is built by
// `build.rs` and never linked into this library.
#[cfg(clippy)]
mod shim;

/// The exit status of a process stopped on purpose. `shim.rs` has the same.
pub const STOPPED: i32 = 86;

/// What goes wrong in a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Nothing: the run only notes the changes.
    None,
    /// The process stops before this change, counted from 1.
    StopBefore(u64),
    /// This change, counted from 1, fails with an input/output error and is
    /// not made. The process goes on.
    Refuse(u64),
    /// The disk has room for this many bytes. The write that passes it is
    /// cut short, and every later one fails.
    DiskFull(u64),
}

/// A change of a file under the folder, or the fault itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The file was made.
    Create(PathBuf),
    /// The folder was made.
    Mkdir(PathBuf),
    /// Bytes were written to the file.
    Write(PathBuf),
    /// The file's length was changed.
    Truncate(PathBuf),
    /// The file, or the folder, was synced.
    Sync(PathBuf),
    /// A file was renamed.
    Rename(PathBuf, PathBuf),
    /// A file was deleted.
    Delete(PathBuf),
    /// The process stopped here.
    Stopped,
    /// A write failed because the disk was full.
    Full,
    /// The change chosen to fail did.
    Refused,
}

impl Change {
    /// The word for the call that makes this change (`create`, `mkdir`,
    /// `write`, `truncate`, `sync`, `rename` or `delete`), and the file, for
    /// a rename the one renamed. `None` for a fault.
    #[must_use]
    pub fn call(&self) -> Option<(&'static str, &Path)> {
        Some(match self {
            Self::Create(file) => ("create", file),
            Self::Mkdir(file) => ("mkdir", file),
            Self::Write(file) => ("write", file),
            Self::Truncate(file) => ("truncate", file),
            Self::Sync(file) => ("sync", file),
            Self::Rename(from, _) => ("rename", from),
            Self::Delete(file) => ("delete", file),
            Self::Stopped | Self::Full | Self::Refused => return None,
        })
    }
}

/// What a run did.
#[derive(Debug)]
pub struct Run {
    /// How the process ended.
    pub status: ExitStatus,
    /// What it printed.
    pub output: String,
    /// The changes made under the folder, in order.
    pub changes: Vec<Change>,
    /// The change the fault came at first, which was not made: the word of
    /// its call, as [`Change::call`] gives it, and the file.
    pub hit: Option<(String, PathBuf)>,
    /// What else the library noted of each change.
    details: Vec<Detail>,
    /// The files that were there before, and their lengths.
    existed: BTreeMap<PathBuf, u64>,
}

/// What the disk holds as the order check goes through the changes.
struct Disk {
    /// The length of each file as it stands.
    length: BTreeMap<PathBuf, u64>,
    known: BTreeSet<PathBuf>,
    /// How much of each file a power cut would keep.
    durable: BTreeMap<PathBuf, u64>,
    /// How far each file has been written.
    written: BTreeMap<PathBuf, u64>,
    unsynced: BTreeSet<PathBuf>,
    /// Files whose folder has yet to be synced for them to be found.
    unlisted: BTreeSet<PathBuf>,
}

impl Disk {
    fn new(existed: &BTreeMap<PathBuf, u64>) -> Self {
        Self {
            length: existed.clone(),
            known: existed.keys().cloned().collect(),
            durable: existed.clone(),
            written: BTreeMap::new(),
            unsynced: BTreeSet::new(),
            unlisted: BTreeSet::new(),
        }
    }

    /// Whether a write starts past everything the file has.
    fn appends(&self, path: &Path, detail: &Detail) -> bool {
        detail.start >= self.length.get(path).copied().unwrap_or(0)
    }

    /// Notes a file that may be new.
    fn name(&mut self, path: &Path) {
        if self.known.insert(path.to_path_buf()) {
            self.unlisted.insert(path.to_path_buf());
        }
    }

    fn apply(&mut self, change: &Change, detail: &Detail) {
        match change {
            Change::Create(path) | Change::Mkdir(path) => self.name(path),
            Change::Write(path) => {
                let kept = self.durable.entry(path.clone()).or_default();
                *kept = (*kept).min(detail.start);
                let end = self.written.entry(path.clone()).or_default();
                *end = (*end).max(detail.end);
                let length = self.length.entry(path.clone()).or_default();
                *length = (*length).max(detail.end);
                self.unsynced.insert(path.clone());
                self.name(path);
            }
            Change::Truncate(path) => {
                let kept = self.durable.entry(path.clone()).or_default();
                *kept = (*kept).min(detail.start);
                self.written.insert(path.clone(), detail.start);
                self.length.insert(path.clone(), detail.start);
                self.unsynced.insert(path.clone());
                self.name(path);
            }
            Change::Sync(path) => {
                self.durable.insert(path.clone(), detail.start);
                if self
                    .written
                    .get(path)
                    .is_none_or(|&end| end <= detail.start)
                {
                    self.unsynced.remove(path);
                }
                self.unlisted.retain(|file| file.parent() != Some(path));
            }
            Change::Delete(path) => {
                self.known.remove(path);
                self.durable.remove(path);
                self.written.remove(path);
                self.length.remove(path);
                self.unsynced.remove(path);
                self.unlisted.remove(path);
            }
            Change::Rename(from, to) => {
                self.known.remove(from);
                self.known.insert(to.clone());
                self.unlisted.remove(from);
                // The new name is found only once its folder is synced.
                self.unlisted.insert(to.clone());
                if self.unsynced.remove(from) {
                    self.unsynced.insert(to.clone());
                }
                for lengths in [&mut self.durable, &mut self.written, &mut self.length] {
                    let length = lengths.remove(from).unwrap_or(0);
                    lengths.insert(to.clone(), length);
                }
            }
            Change::Stopped | Change::Full | Change::Refused => {}
        }
    }

    /// Panics unless a power cut keeps all that a commit holds: `from` is
    /// the file that commits, and `held` how much it holds of another, or
    /// `None` if all of it.
    fn assert_held(&self, from: &Path, held: impl Fn(&Path) -> Option<u64>) {
        assert!(
            !self.unsynced.contains(from),
            "not synced at a commit: {}",
            from.display()
        );
        let lost: Vec<_> = self
            .unsynced
            .iter()
            .filter(|&file| held(file).is_none_or(|n| n > *self.durable.get(file).unwrap_or(&0)))
            .collect();
        assert!(lost.is_empty(), "not synced at a commit: {lost:?}");
        let lost: Vec<_> = self
            .unlisted
            .iter()
            // The rename itself is what lists the file renamed.
            .filter(|&file| file != from && held(file) != Some(0))
            .collect();
        assert!(
            lost.is_empty(),
            "new files whose folder is not synced at a commit: {lost:?}"
        );
    }
}

/// How many bytes of a file a commit holds, from its bytes.
type Listed<'a> = &'a dyn Fn(&[u8], &Path) -> Option<u64>;

/// What the order check needs of a change beside which file it is.
#[derive(Debug, Default)]
struct Detail {
    /// Where a write starts, or the length a sync keeps or a truncation
    /// leaves.
    start: u64,
    /// Where a write ends.
    end: u64,
    /// The bytes of a renamed file.
    bytes: Vec<u8>,
}

/// Runs `command` to its end, watching the files under `dir`.
///
/// # Panics
///
/// Panics if it cannot be run, or if no change under `dir` and no fault was
/// seen: the library was then not loaded, or watched the wrong folder, and
/// the run tested nothing.
pub fn run(dir: &Path, fault: Fault, command: &mut Command) -> Run {
    static RUNS: AtomicU64 = AtomicU64::new(0);

    let dir = fs::canonicalize(dir).expect("the folder is there");
    let log = std::env::temp_dir().join(format!(
        "faults-{}-{}.log",
        std::process::id(),
        RUNS.fetch_add(1, Ordering::Relaxed)
    ));
    assert!(
        !log.starts_with(&dir),
        "the folder holds the temporary files"
    );
    let _ = fs::remove_file(&log);
    let existed = files(&dir);

    let (stop, refuse, room) = match fault {
        Fault::None => (0, 0, u64::MAX),
        Fault::StopBefore(change) => (change, 0, u64::MAX),
        Fault::Refuse(change) => (0, change, u64::MAX),
        Fault::DiskFull(bytes) => (0, 0, bytes),
    };
    let output = command
        .env("LD_PRELOAD", env!("FAULTS_LIBRARY"))
        .env("FAULTS_DIR", &dir)
        .env("FAULTS_LOG", &log)
        .env("FAULTS_STOP", stop.to_string())
        .env("FAULTS_REFUSE", refuse.to_string())
        .env("FAULTS_ROOM", room.to_string())
        .output()
        .expect("the process runs");

    let noted = fs::read_to_string(&log).unwrap_or_default();
    let _ = fs::remove_file(&log);
    let printed = [&output.stdout[..], &output.stderr[..]].concat();
    let (changes, details) = noted.lines().map(change).unzip();
    let hit = noted.lines().find_map(|line| {
        let mut fields = line.split('\t');
        matches!(fields.next()?, "stopped" | "full" | "refused").then_some(())?;
        Some((fields.next()?.to_owned(), PathBuf::from(fields.next()?)))
    });
    let run = Run {
        status: output.status,
        output: String::from_utf8_lossy(&printed).into_owned(),
        changes,
        hit,
        details,
        existed,
    };
    assert!(
        !run.changes.is_empty(),
        "no change under {} was seen, so nothing was tested: {}",
        dir.display(),
        run.output
    );

    run
}

fn change(line: &str) -> (Change, Detail) {
    let mut fields = line.split('\t');
    let kind = fields.next().unwrap_or_default();
    let mut field = || fields.next().expect("a field in the log");
    let number = |text: &str| text.parse().expect("a number in the log");
    let mut detail = Detail::default();

    let change = match kind {
        "create" => Change::Create(PathBuf::from(field())),
        "mkdir" => Change::Mkdir(PathBuf::from(field())),
        "write" => {
            let file = PathBuf::from(field());
            detail.start = number(field());
            detail.end = number(field());
            Change::Write(file)
        }
        "truncate" | "sync" => {
            let file = PathBuf::from(field());
            detail.start = number(field());
            if kind == "sync" {
                Change::Sync(file)
            } else {
                Change::Truncate(file)
            }
        }
        "rename" => {
            let (from, to) = (PathBuf::from(field()), PathBuf::from(field()));
            let hex = field().as_bytes();
            detail.bytes = hex
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    let pair = std::str::from_utf8(pair).expect("hex in the log");
                    u8::from_str_radix(pair, 16).expect("hex in the log")
                })
                .collect();
            Change::Rename(from, to)
        }
        "delete" => Change::Delete(PathBuf::from(field())),
        "stopped" => Change::Stopped,
        "full" => Change::Full,
        "refused" => Change::Refused,
        _ => panic!("a line of the log that means nothing: {line}"),
    };

    (change, detail)
}

/// Every file under `dir`, with its length.
fn files(dir: &Path) -> BTreeMap<PathBuf, u64> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir).expect("the folder can be read") {
        let path = entry.expect("the folder can be read").path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            let length = fs::metadata(&path).expect("the file is there").len();
            found.insert(path, length);
        }
    }

    found
}

impl Run {
    /// Whether the process was stopped on purpose.
    #[must_use]
    pub fn stopped(&self) -> bool {
        self.status.code() == Some(STOPPED)
    }

    /// For each write, in order, the bytes written before it: with that much
    /// room, [`Fault::DiskFull`] comes at that write.
    #[must_use]
    pub fn rooms(&self) -> Vec<u64> {
        let mut written = 0;

        self.changes
            .iter()
            .zip(&self.details)
            .filter(|(change, _)| matches!(change, Change::Write(_)))
            .map(|(_, detail)| {
                let before = written;
                written += detail.end - detail.start;
                before
            })
            .collect()
    }

    /// Checks the order of the syncs around every rename onto a file named
    /// `name`, which is a commit: what a power cut could lose. Everything
    /// written before a commit has to be part of it: the process must not
    /// write while another thread commits.
    ///
    /// # Panics
    ///
    /// Panics if there is no such rename, if a file written or truncated
    /// before one was not synced since, if the folder of a new file, folder
    /// or name was not synced, or if anything changes after one before its
    /// folder is synced.
    pub fn assert_synced_around(&self, name: &str) {
        self.synced_around(name, None);
    }

    /// As [`Run::assert_synced_around`], for a commit that lists how long
    /// each file is good, so that more may be written while it is made.
    /// Before the folder of the rename is synced, a file may also be
    /// appended to, and another thread may make a file or a folder, and
    /// rename what was made during the run, as long as the new name was on
    /// disk neither then nor when the run started and neither this commit
    /// nor the one before holds any of it.
    /// `listed` takes the bytes of the file renamed onto `name` and the path
    /// of a file, and says how many of its bytes the commit holds, or `None`
    /// if all of it has to be synced.
    ///
    /// # Panics
    ///
    /// As [`Run::assert_synced_around`], but only for the bytes a commit
    /// holds.
    pub fn assert_synced_around_listed(
        &self,
        name: &str,
        listed: impl Fn(&[u8], &Path) -> Option<u64>,
    ) {
        self.synced_around(name, Some(&listed));
    }

    fn synced_around(&self, name: &str, listed: Option<Listed<'_>>) {
        let mut disk = Disk::new(&self.existed);
        let mut renamed_in: Option<PathBuf> = None;
        let mut renames = 0;
        // The bytes of the last commit and of the one before: a power cut
        // leaves one of them until the folder is synced. What held the
        // first one's place is what the run started with.
        let (mut last, mut before): (Option<&[u8]>, Option<&[u8]>) = (None, None);

        for (change, detail) in self.changes.iter().zip(&self.details) {
            if let Some(folder) = &renamed_in {
                let unheld = |path: &Path| {
                    listed.is_some_and(|listed| {
                        [before, last]
                            .into_iter()
                            .flatten()
                            .all(|commit| listed(commit, path) == Some(0))
                    })
                };
                let free = |path: &Path| {
                    !self.existed.contains_key(path) && !disk.known.contains(path) && unheld(path)
                };
                match change {
                    Change::Sync(path) if path == folder => renamed_in = None,
                    Change::Sync(_) => {}
                    // Another thread may append while the folder is not
                    // synced, past what the previous commit holds too.
                    Change::Write(path) if listed.is_some() && disk.appends(path, detail) => {}
                    // Another thread may make a file that no commit holds,
                    // as a merge does.
                    Change::Create(path) | Change::Mkdir(path) if free(path) => {}
                    Change::Rename(from, to)
                        if !self.existed.contains_key(from) && unheld(from) && free(to) => {}
                    _ => panic!("{change:?} before {} is synced", folder.display()),
                }
            }
            if let Change::Rename(from, to) = change
                && to.file_name().is_some_and(|file| file == name)
            {
                disk.assert_held(from, |file| listed?(&detail.bytes, file));
                renamed_in = to.parent().map(Path::to_path_buf);
                renames += 1;
                (before, last) = (last, Some(detail.bytes.as_slice()));
                disk.apply(change, detail);
                // The rename itself is the commit.
                disk.unlisted.remove(to);
                continue;
            }
            disk.apply(change, detail);
        }

        assert!(renames > 0, "nothing was renamed onto {name}");
        assert_eq!(renamed_in, None, "a folder was never synced");
    }
}
