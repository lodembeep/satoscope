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

use std::collections::BTreeSet;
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

/// What a run did.
#[derive(Debug)]
pub struct Run {
    /// How the process ended.
    pub status: ExitStatus,
    /// What it printed.
    pub output: String,
    /// The changes made under the folder, in order.
    pub changes: Vec<Change>,
    /// The files that were there before.
    existed: BTreeSet<PathBuf>,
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
    let run = Run {
        status: output.status,
        output: String::from_utf8_lossy(&printed).into_owned(),
        changes: noted.lines().map(change).collect(),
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

fn change(line: &str) -> Change {
    let mut fields = line.split('\t');
    let kind = fields.next().unwrap_or_default();
    let mut path = || PathBuf::from(fields.next().expect("a path in the log"));

    match kind {
        "create" => Change::Create(path()),
        "mkdir" => Change::Mkdir(path()),
        "write" => Change::Write(path()),
        "truncate" => Change::Truncate(path()),
        "sync" => Change::Sync(path()),
        "rename" => Change::Rename(path(), path()),
        "delete" => Change::Delete(path()),
        "stopped" => Change::Stopped,
        "full" => Change::Full,
        "refused" => Change::Refused,
        _ => panic!("a line of the log that means nothing: {line}"),
    }
}

/// Every file under `dir`.
fn files(dir: &Path) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    for entry in fs::read_dir(dir).expect("the folder can be read") {
        let path = entry.expect("the folder can be read").path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.insert(path);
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

    /// Checks the order of the syncs around every rename onto a file named
    /// `name`, which is a commit: what a power cut could lose. Everything
    /// written before a commit has to be part of it: the process must not
    /// append while a save runs.
    ///
    /// # Panics
    ///
    /// Panics if there is no such rename, if a file written or truncated
    /// before one was not synced since, if the folder of a new file, folder
    /// or name was not synced, or if anything changes after one before its folder is synced.
    pub fn assert_synced_around(&self, name: &str) {
        let mut known = self.existed.clone();
        let mut unsynced = BTreeSet::new();
        // Files whose folder has yet to be synced for them to be found.
        let mut unlisted: BTreeSet<PathBuf> = BTreeSet::new();
        let mut renamed_in: Option<PathBuf> = None;
        let mut renames = 0;

        for change in &self.changes {
            if let Some(folder) = &renamed_in {
                match change {
                    Change::Sync(path) if path == folder => renamed_in = None,
                    Change::Sync(_) => {}
                    _ => panic!("{change:?} before {} is synced", folder.display()),
                }
            }
            match change {
                Change::Create(path) | Change::Mkdir(path) => {
                    if known.insert(path.clone()) {
                        unlisted.insert(path.clone());
                    }
                }
                Change::Write(path) | Change::Truncate(path) => {
                    unsynced.insert(path.clone());
                    if known.insert(path.clone()) {
                        unlisted.insert(path.clone());
                    }
                }
                Change::Sync(path) => {
                    unsynced.remove(path);
                    unlisted.retain(|file| file.parent() != Some(path));
                }
                Change::Delete(path) => {
                    known.remove(path);
                    unsynced.remove(path);
                    unlisted.remove(path);
                }
                Change::Rename(from, to) => {
                    known.remove(from);
                    known.insert(to.clone());
                    // The rename itself is what lists the file renamed.
                    unlisted.remove(from);
                    if to.file_name().is_some_and(|file| file == name) {
                        assert!(unsynced.is_empty(), "not synced at a commit: {unsynced:?}");
                        assert!(
                            unlisted.is_empty(),
                            "new files whose folder is not synced at a commit: {unlisted:?}"
                        );
                        renamed_in = to.parent().map(Path::to_path_buf);
                        renames += 1;
                    } else {
                        // The new name is found only once its folder is
                        // synced.
                        unlisted.insert(to.clone());
                        if unsynced.remove(from) {
                            unsynced.insert(to.clone());
                        }
                    }
                }
                Change::Stopped | Change::Full | Change::Refused => {}
            }
        }

        assert!(renames > 0, "nothing was renamed onto {name}");
        assert_eq!(renamed_in, None, "a folder was never synced");
    }
}
