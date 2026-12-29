//! Windows.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::fs::{FileExt as _, OpenOptionsExt};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use sysinfo::{MemoryRefreshKind, System};

/// `FILE_FLAG_BACKUP_SEMANTICS`, without which no folder opens.
const OPEN_FOLDER: u32 = 0x0200_0000;

/// How long a file may be in between when it is deleted or replaced. The
/// longest seen was 12 ms.
const IN_BETWEEN: Duration = Duration::from_millis(200);

/// Reads and writes at an offset, as Unix has them. They move the file's
/// cursor, so a file used this way is not also read or written in sequence.
pub trait FileExt {
    /// Fills `bytes` from `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::UnexpectedEof`] if the file ends first, or an
    /// error if it cannot be read.
    fn read_exact_at(&self, bytes: &mut [u8], offset: u64) -> io::Result<()>;

    /// Writes all of `bytes` at `offset`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be written.
    fn write_all_at(&self, bytes: &[u8], offset: u64) -> io::Result<()>;
}

impl FileExt for File {
    fn read_exact_at(&self, mut bytes: &mut [u8], mut offset: u64) -> io::Result<()> {
        while !bytes.is_empty() {
            match self.seek_read(bytes, offset) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(read) => {
                    bytes = &mut bytes[read..];
                    offset += read as u64;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }

    fn write_all_at(&self, mut bytes: &[u8], mut offset: u64) -> io::Result<()> {
        while !bytes.is_empty() {
            match self.seek_write(bytes, offset) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(written) => {
                    bytes = &bytes[written..];
                    offset += written as u64;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }

        Ok(())
    }
}

/// Opens a file that another process may delete meanwhile: it is there, or it
/// is [`ErrorKind::NotFound`]. For a moment Windows denies access to a file
/// that is being deleted, so that is tried again.
///
/// # Errors
///
/// Returns an error if the file cannot be opened.
pub fn open(options: &OpenOptions, path: &Path) -> io::Result<File> {
    open_unless(options, path, |kind| kind == ErrorKind::PermissionDenied)
}

/// Opens a file to read that another process may replace meanwhile, by a
/// rename: it is the old one or the new one. For a moment Windows has
/// neither, so a file that is not there is looked for again.
///
/// # Errors
///
/// Returns an error if the file cannot be opened.
pub fn open_replaced(path: &Path) -> io::Result<File> {
    open_unless(OpenOptions::new().read(true), path, |kind| {
        matches!(kind, ErrorKind::PermissionDenied | ErrorKind::NotFound)
    })
}

/// Opens a file, again and again while the error is one that `passes`.
fn open_unless(
    options: &OpenOptions,
    path: &Path,
    passes: impl Fn(ErrorKind) -> bool,
) -> io::Result<File> {
    let started = Instant::now();
    loop {
        match options.open(path) {
            Err(error) if passes(error.kind()) && started.elapsed() < IN_BETWEEN => {
                thread::sleep(Duration::from_millis(1));
            }
            opened => return opened,
        }
    }
}

/// Makes the files created, renamed and deleted in `dir` durable.
///
/// # Errors
///
/// Returns an error if the folder cannot be opened or synced.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    // Windows only syncs what is open for writing.
    OpenOptions::new()
        .write(true)
        .custom_flags(OPEN_FOLDER)
        .open(dir)?
        .sync_all()
}

/// The bytes free for this user on the disk of `dir`.
///
/// # Errors
///
/// Returns an error if the system does not say.
pub fn free_bytes(dir: &Path) -> io::Result<u64> {
    fs4::available_space(dir)
}

/// The machine's memory in bytes, if the system says.
#[must_use]
pub fn machine_memory() -> Option<u64> {
    let mut system = System::new().ok()?;
    system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());

    Some(system.total_memory()).filter(|bytes| *bytes > 0)
}

/// Lets this process have `needed` files open: Windows sets no limit that a
/// run could meet, so there is nothing to raise.
pub fn allow_open_files(_needed: u64) {}

/// How many files this process may have open: Windows sets no limit that a
/// run could meet.
#[must_use]
pub fn open_files_allowed() -> Option<u64> {
    None
}

/// Waits for `SIGTERM`, which Windows does not have: this never ends.
pub async fn terminated() {
    std::future::pending::<()>().await;
}
