//! Linux.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use tokio::signal::unix::{SignalKind, signal};

/// Opens a file that another process may delete meanwhile: it is there, or it
/// is [`std::io::ErrorKind::NotFound`].
///
/// # Errors
///
/// Returns an error if the file cannot be opened.
pub fn open(options: &OpenOptions, path: &Path) -> io::Result<File> {
    options.open(path)
}

/// Opens a file to read that another process may replace meanwhile, by a
/// rename: it is the old one or the new one.
///
/// # Errors
///
/// Returns an error if the file cannot be opened.
pub fn open_replaced(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// Waits for `SIGTERM`, which `kill` and a system shutting down send. From the
/// first wait on, the signal no longer ends the process by itself. Where it
/// cannot be listened for, this never ends and the signal does as before. It is
/// waited for in a tokio runtime.
pub async fn terminated() {
    let Ok(mut signals) = signal(SignalKind::terminate()) else {
        return std::future::pending().await;
    };
    signals.recv().await;
}

/// Makes the files created, renamed and deleted in `dir` durable.
///
/// # Errors
///
/// Returns an error if the folder cannot be opened or synced.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// The bytes free for this user on the disk of `dir`.
///
/// # Errors
///
/// Returns an error if the system does not say.
pub fn free_bytes(dir: &Path) -> io::Result<u64> {
    let disk = rustix::fs::statvfs(dir)?;

    Ok(disk.f_bavail.saturating_mul(disk.f_frsize))
}

/// The machine's memory in bytes, if the system says.
#[must_use]
pub fn machine_memory() -> Option<u64> {
    let meminfo = fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|line| line.starts_with("MemTotal:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kb.checked_mul(1024)
}

/// Lets this process have `needed` files open: a lower soft limit is raised to
/// it where the hard limit allows. Where it does not, the limit stays as it
/// was, which [`open_files_allowed`] then says.
pub fn allow_open_files(needed: u64) {
    if let Some(limit) = raised(getrlimit(Resource::Nofile), needed) {
        // A refusal leaves the limit as it was.
        let _ = setrlimit(Resource::Nofile, limit);
    }
}

/// The limit to set for `needed` open files, if `limit` is to be raised and
/// can be. `None` in an [`Rlimit`] is no limit.
fn raised(limit: Rlimit, needed: u64) -> Option<Rlimit> {
    let low = limit.current.is_some_and(|soft| soft < needed);
    let allowed = limit.maximum.is_none_or(|hard| hard >= needed);

    (low && allowed).then_some(Rlimit {
        current: Some(needed),
        maximum: limit.maximum,
    })
}

/// How many files this process may have open, or `None` if it has no limit or
/// the system does not say.
#[must_use]
pub fn open_files_allowed() -> Option<u64> {
    soft_limit(&fs::read_to_string("/proc/self/limits").ok()?)
}

/// The soft limit of open files in what Linux says of a process.
fn soft_limit(limits: &str) -> Option<u64> {
    limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_soft_limit_is_raised_only_when_low_and_the_hard_one_allows() {
        let set = |soft, hard| {
            let limit = Rlimit {
                current: soft,
                maximum: hard,
            };
            raised(limit, 2048).map(|limit| (limit.current, limit.maximum))
        };

        assert_eq!(set(Some(1024), Some(4096)), Some((Some(2048), Some(4096))));
        assert_eq!(set(Some(1024), Some(2048)), Some((Some(2048), Some(2048))));
        assert_eq!(set(Some(1024), None), Some((Some(2048), None)));
        assert_eq!(set(Some(1024), Some(2047)), None);
        assert_eq!(set(Some(2048), Some(4096)), None);
        assert_eq!(set(None, None), None);
    }

    #[test]
    fn the_open_file_limit_is_read_from_the_soft_column() {
        let limits = "Limit                     Soft Limit           Hard Limit           Units\n\
                      Max processes             1000                 2000                 processes\n\
                      Max open files            1024                 524288               files\n";

        assert_eq!(soft_limit(limits), Some(1024));
        assert_eq!(soft_limit("Max open files unlimited unlimited files"), None);
        assert_eq!(soft_limit(""), None);
    }
}
