//! Loaded into a process with `LD_PRELOAD`, in front of the C library. It
//! counts what changes the files under one folder, stops the process before
//! a chosen change, refuses one, or fills the disk after a chosen number of
//! bytes.
//!
//! It takes over the calls through which files and folders are made, written,
//! truncated, synced, renamed and deleted, and passes each on to the C
//! library. `unsafe` is needed for that and nothing else.

// The one exception to the workspace's ban, for this file only.
#![allow(unsafe_code)]

use std::ffi::{CStr, OsStr, c_char, c_int, c_uint, c_void};
use std::fmt::Write as _;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// The exit status of a process stopped on purpose. `lib.rs` has the same.
const STOPPED: c_int = 86;
const ENOSPC: c_int = 28;
const O_CREAT: c_int = 0o100;
const O_TRUNC: c_int = 0o1000;
const AT_FDCWD: c_int = -100;
const EIO: c_int = 5;
const SEEK_CUR: c_int = 1;

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn _exit(status: c_int) -> !;
    fn __errno_location() -> *mut c_int;
    fn lseek64(fd: c_int, offset: i64, whence: c_int) -> i64;
}

/// The C library's own function of this name.
macro_rules! real {
    ($name:literal, $type:ty) => {{
        // The handle that asks for the next definition after this one.
        let next = usize::MAX as *mut c_void;
        // SAFETY: the name ends with a zero byte.
        let found = unsafe { dlsym(next, $name.as_ptr()) };
        assert!(!found.is_null(), "no {:?}", $name);
        // SAFETY: it is not null, and it is the C function of that name,
        // whose signature is the type given.
        unsafe { std::mem::transmute::<*mut c_void, $type>(found) }
    }};
}

type Write3 = unsafe extern "C" fn(c_int, *const c_void, usize) -> isize;

struct Plan {
    dir: PathBuf,
    log: PathBuf,
    /// Stop before this change, counted from 1. 0 for never.
    stop_before: u64,
    /// The change that fails, counted from 1. 0 for none.
    refuse: u64,
    /// Bytes that can still be written.
    room: AtomicU64,
}

static CHANGES: AtomicU64 = AtomicU64::new(0);

/// Held while a line of the log is written, and by the stop: the kernel cuts
/// a write short where another thread ends the process, which left half a
/// line.
static NOTING: Mutex<()> = Mutex::new(());

fn noting() -> MutexGuard<'static, ()> {
    NOTING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn plan() -> Option<&'static Plan> {
    static PLAN: OnceLock<Option<Plan>> = OnceLock::new();

    PLAN.get_or_init(|| {
        let number = |name| std::env::var(name).ok()?.parse::<u64>().ok();

        Some(Plan {
            dir: std::env::var_os("FAULTS_DIR")?.into(),
            log: std::env::var_os("FAULTS_LOG")?.into(),
            stop_before: number("FAULTS_STOP").unwrap_or(0),
            refuse: number("FAULTS_REFUSE").unwrap_or(0),
            room: AtomicU64::new(number("FAULTS_ROOM").unwrap_or(u64::MAX)),
        })
    })
    .as_ref()
}

/// The path of an open file under the folder, or `None` for any other.
fn watched_fd(fd: c_int) -> Option<(&'static Plan, PathBuf)> {
    let plan = plan()?;
    let path = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()?;

    path.starts_with(&plan.dir).then_some((plan, path))
}

/// The path, if it is under the folder.
///
/// # Safety
///
/// `path` must point to a string that ends with a zero byte.
unsafe fn watched_path(path: *const c_char) -> Option<(&'static Plan, PathBuf)> {
    let plan = plan()?;
    // SAFETY: the caller passes on what the C function was given.
    let bytes = unsafe { CStr::from_ptr(path) }.to_bytes();
    let path = std::path::absolute(OsStr::from_bytes(bytes)).ok()?;

    path.starts_with(&plan.dir).then_some((plan, path))
}

impl Plan {
    /// Adds a line to the log.
    fn note(&self, line: &str) {
        let _noting = noting();
        self.append(line);
    }

    /// Writes a line of the log, under [`noting`]. The log is outside the
    /// folder, so writing it is passed through.
    fn append(&self, line: &str) {
        let log = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.log);
        if log
            .and_then(|mut log| log.write_all(format!("{line}\n").as_bytes()))
            .is_err()
        {
            // Without the log a run would look like one that changed
            // nothing, which its test refuses.
        }
    }

    /// Counts a change that is about to be made, stops the process here if
    /// it is the one chosen for that, and says whether it may be made. A
    /// fault is noted with `what`, the call and the file it came at.
    fn count(&self, what: &str) -> bool {
        let change = CHANGES.fetch_add(1, Ordering::SeqCst) + 1;
        if self.stop_before != 0 && change >= self.stop_before {
            // Held to the end, so that no other line is being written.
            let _noting = noting();
            self.append(&format!("stopped\t{what}"));
            // SAFETY: `_exit` takes any status and does not return.
            unsafe { _exit(STOPPED) }
        }
        if change == self.refuse {
            self.note(&format!("refused\t{what}"));
            fail(EIO);
            return false;
        }

        true
    }
}

/// Sets what the C function that is failing says went wrong.
fn fail(error: c_int) {
    // SAFETY: the C library gives a valid pointer to this thread's error
    // number.
    unsafe { *__errno_location() = error };
}

/// The length of the file, 0 for a folder or if there is none.
fn length(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).map_or(0, |file| if file.is_file() { file.len() } else { 0 })
}

/// Makes a change under the folder and notes it if it was made.
fn change(plan: &Plan, line: &str, make: impl FnOnce() -> c_int) -> c_int {
    if !plan.count(line) {
        return -1;
    }
    let result = make();
    if result == 0 {
        plan.note(line);
    }

    result
}

/// Writes through `write`, as far as the disk has room, and notes where the
/// bytes start and end. `at` is where, if the call says; without it they end
/// where `fd` then stands.
fn fill(
    plan: &Plan,
    fd: c_int,
    path: &std::path::Path,
    at: Option<u64>,
    count: usize,
    write: impl FnOnce(usize) -> isize,
) -> isize {
    let what = format!("write\t{}", path.display());
    if !plan.count(&what) {
        return -1;
    }
    let wanted = count as u64;
    let room = plan
        .room
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |room| {
            Some(room.saturating_sub(wanted))
        })
        .unwrap_or_else(|room| room);
    let granted = usize::try_from(room).map_or(count, |room| room.min(count));
    if granted == 0 {
        plan.note(&format!("full\t{what}"));
        fail(ENOSPC);
        return -1;
    }

    let written = write(granted);
    if let Ok(bytes) = u64::try_from(written) {
        let start = at.unwrap_or_else(|| {
            // SAFETY: a seek by nothing from where it is moves nothing.
            let end = unsafe { lseek64(fd, 0, SEEK_CUR) };
            // An unknown place counts as the start of the file.
            u64::try_from(end).map_or(0, |end| end.saturating_sub(bytes))
        });
        let end = start + bytes;
        plan.note(&format!("write\t{}\t{start}\t{end}", path.display()));
    }

    written
}

/// # Safety
///
/// As `write(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn write(fd: c_int, buf: *const c_void, count: usize) -> isize {
    let real = real!(c"write", Write3);
    // SAFETY: the caller's arguments, with no more bytes than it gave.
    let pass = |count| unsafe { real(fd, buf, count) };

    match watched_fd(fd).filter(|_| count > 0) {
        Some((plan, path)) => fill(plan, fd, &path, None, count, pass),
        None => pass(count),
    }
}

/// # Safety
///
/// As `pwrite(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn pwrite64(
    fd: c_int,
    buf: *const c_void,
    count: usize,
    offset: i64,
) -> isize {
    type Real = unsafe extern "C" fn(c_int, *const c_void, usize, i64) -> isize;
    let real = real!(c"pwrite64", Real);
    // SAFETY: the caller's arguments, with no more bytes than it gave.
    let pass = |count| unsafe { real(fd, buf, count, offset) };

    match watched_fd(fd).filter(|_| count > 0) {
        Some((plan, path)) => fill(plan, fd, &path, u64::try_from(offset).ok(), count, pass),
        None => pass(count),
    }
}

/// One buffer of a vectored write, as the C library lays it out.
#[repr(C)]
pub struct Buffer {
    base: *const c_void,
    len: usize,
}

/// # Safety
///
/// As `writev(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn writev(fd: c_int, buffers: *const Buffer, count: c_int) -> isize {
    type Real = unsafe extern "C" fn(c_int, *const Buffer, c_int) -> isize;

    if watched_fd(fd).is_some() {
        let count = usize::try_from(count).unwrap_or(0);
        // SAFETY: the caller gives `count` buffers.
        let buffers = unsafe { std::slice::from_raw_parts(buffers, count) };
        // A short write is allowed, so the first buffer alone will do.
        return buffers
            .iter()
            .find(|buffer| buffer.len > 0)
            // SAFETY: a buffer of the caller's, as it describes it.
            .map_or(0, |buffer| unsafe { write(fd, buffer.base, buffer.len) });
    }

    let real = real!(c"writev", Real);
    // SAFETY: the caller's arguments.
    unsafe { real(fd, buffers, count) }
}

/// # Safety
///
/// As `ftruncate(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ftruncate64(fd: c_int, len: i64) -> c_int {
    type Real = unsafe extern "C" fn(c_int, i64) -> c_int;
    let real = real!(c"ftruncate64", Real);
    // SAFETY: the caller's arguments.
    let pass = || unsafe { real(fd, len) };

    // To the length it has, nothing changes.
    let changes = |path: &PathBuf| {
        std::fs::metadata(path).map_or(true, |file| i64::try_from(file.len()) != Ok(len))
    };
    match watched_fd(fd).filter(|(_, path)| changes(path)) {
        Some((plan, path)) => change(plan, &format!("truncate\t{}\t{len}", path.display()), pass),
        None => pass(),
    }
}

/// Syncs through the C library's function, noting it.
fn sync(fd: c_int, real: unsafe extern "C" fn(c_int) -> c_int) -> c_int {
    // SAFETY: both functions it is given take any descriptor.
    let pass = || unsafe { real(fd) };

    match watched_fd(fd) {
        Some((plan, path)) => {
            // What was written before the call is what it keeps.
            let line = format!("sync\t{}\t{}", path.display(), length(&path));
            change(plan, &line, pass)
        }
        None => pass(),
    }
}

/// # Safety
///
/// As `fsync(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fsync(fd: c_int) -> c_int {
    sync(fd, real!(c"fsync", unsafe extern "C" fn(c_int) -> c_int))
}

/// # Safety
///
/// As `fdatasync(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn fdatasync(fd: c_int) -> c_int {
    sync(
        fd,
        real!(c"fdatasync", unsafe extern "C" fn(c_int) -> c_int),
    )
}

/// # Safety
///
/// As `rename(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rename(from: *const c_char, to: *const c_char) -> c_int {
    type Real = unsafe extern "C" fn(*const c_char, *const c_char) -> c_int;
    let real = real!(c"rename", Real);
    // SAFETY: the caller's arguments.
    let pass = || unsafe { real(from, to) };

    // SAFETY: both are strings, as `rename` asks.
    match unsafe { (watched_path(from), watched_path(to)) } {
        (Some((plan, from)), Some((_, to))) => {
            // With the bytes of a small file, which a test may need to
            // know what a commit holds.
            let bytes = if length(&from) <= 1 << 20 {
                std::fs::read(&from).unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut hex = String::with_capacity(2 * bytes.len());
            for byte in bytes {
                // Writing to a string does not fail.
                let _ = write!(hex, "{byte:02x}");
            }
            let line = format!("rename\t{}\t{}\t{hex}", from.display(), to.display());
            change(plan, &line, pass)
        }
        _ => pass(),
    }
}

/// # Safety
///
/// As `unlink(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn unlink(path: *const c_char) -> c_int {
    type Real = unsafe extern "C" fn(*const c_char) -> c_int;
    let real = real!(c"unlink", Real);
    // SAFETY: the caller's argument.
    let pass = || unsafe { real(path) };

    // SAFETY: it is a string, as `unlink` asks.
    match unsafe { watched_path(path) } {
        Some((plan, path)) => change(plan, &format!("delete\t{}", path.display()), pass),
        None => pass(),
    }
}

/// The path a call names with `dirfd` and `path`, if it can be told.
///
/// # Safety
///
/// `path` must point to a string that ends with a zero byte.
unsafe fn path_at(dirfd: c_int, path: *const c_char) -> Option<PathBuf> {
    // SAFETY: the caller passes on what the C function was given.
    let name = unsafe { CStr::from_ptr(path) }.to_bytes();
    let name = PathBuf::from(OsStr::from_bytes(name));
    if name.is_absolute() || dirfd == AT_FDCWD {
        std::path::absolute(&name).ok()
    } else {
        std::fs::read_link(format!("/proc/self/fd/{dirfd}"))
            .ok()
            .map(|folder| folder.join(&name))
    }
}

/// # Safety
///
/// As `unlinkat(2)`, which `std::fs::remove_dir_all` deletes through.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn unlinkat(dirfd: c_int, path: *const c_char, flags: c_int) -> c_int {
    type Real = unsafe extern "C" fn(c_int, *const c_char, c_int) -> c_int;
    let real = real!(c"unlinkat", Real);
    // SAFETY: the caller's arguments.
    let pass = || unsafe { real(dirfd, path, flags) };

    let watched = plan().and_then(|plan| {
        // SAFETY: it is a string, as `unlinkat` asks.
        let full = unsafe { path_at(dirfd, path) }?;
        full.starts_with(&plan.dir).then_some((plan, full))
    });
    match watched {
        Some((plan, path)) => change(plan, &format!("delete\t{}", path.display()), pass),
        None => pass(),
    }
}

/// # Safety
///
/// As `rmdir(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rmdir(path: *const c_char) -> c_int {
    type Real = unsafe extern "C" fn(*const c_char) -> c_int;
    let real = real!(c"rmdir", Real);
    // SAFETY: the caller's argument.
    let pass = || unsafe { real(path) };

    // SAFETY: it is a string, as `rmdir` asks.
    match unsafe { watched_path(path) } {
        Some((plan, path)) => change(plan, &format!("delete\t{}", path.display()), pass),
        None => pass(),
    }
}

/// The change an `open` with these flags makes to the file of this name, if
/// any: it creates it, or empties it.
fn opening(path: &std::path::Path, flags: c_int) -> Option<String> {
    let kind = match std::fs::symlink_metadata(path) {
        Err(_) if flags & O_CREAT != 0 => "create",
        Ok(file) if flags & O_TRUNC != 0 && file.is_file() && file.len() > 0 => "truncate",
        _ => return None,
    };
    let length = if kind == "truncate" { "\t0" } else { "" };

    Some(format!("{kind}\t{}{length}", path.display()))
}

/// Opens, counting it first if it changes a file under the folder.
///
/// # Safety
///
/// As `openat(2)` for `dirfd` and `path`.
unsafe fn open_from(
    dirfd: c_int,
    path: *const c_char,
    flags: c_int,
    pass: impl FnOnce() -> c_int,
) -> c_int {
    let Some(plan) = plan().filter(|_| flags & (O_CREAT | O_TRUNC) != 0) else {
        return pass();
    };
    // SAFETY: the caller passes on what the C function was given.
    let line = unsafe { path_at(dirfd, path) }
        .filter(|full| full.starts_with(&plan.dir))
        .and_then(|full| opening(&full, flags));
    let Some(line) = line else {
        return pass();
    };
    if !plan.count(&line) {
        return -1;
    }
    let fd = pass();
    if fd >= 0 {
        plan.note(&line);
    }

    fd
}

// `open` takes the mode as a variable argument, which stable Rust cannot
// define. On x86-64 it is passed where a third fixed one would be, and the
// kernel only reads it when a file is made. So the lint that asks for the
// variable form is allowed on these.
macro_rules! open {
    ($function:ident, $name:literal) => {
        /// # Safety
        ///
        /// As `open(2)`.
        #[allow(invalid_runtime_symbol_definitions)]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $function(
            path: *const c_char,
            flags: c_int,
            mode: c_uint,
        ) -> c_int {
            type Real = unsafe extern "C" fn(*const c_char, c_int, ...) -> c_int;
            let real = real!($name, Real);
            // SAFETY: the caller's arguments.
            let pass = || unsafe { real(path, flags, mode) };

            // SAFETY: `path` is a string, as `open` asks.
            unsafe { open_from(AT_FDCWD, path, flags, pass) }
        }
    };
}

macro_rules! openat {
    ($function:ident, $name:literal) => {
        /// # Safety
        ///
        /// As `openat(2)`.
        #[allow(invalid_runtime_symbol_definitions)]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $function(
            dirfd: c_int,
            path: *const c_char,
            flags: c_int,
            mode: c_uint,
        ) -> c_int {
            type Real = unsafe extern "C" fn(c_int, *const c_char, c_int, ...) -> c_int;
            let real = real!($name, Real);
            // SAFETY: the caller's arguments.
            let pass = || unsafe { real(dirfd, path, flags, mode) };

            // SAFETY: `path` is a string, as `openat` asks.
            unsafe { open_from(dirfd, path, flags, pass) }
        }
    };
}

open!(open, c"open");
open!(open64, c"open64");
openat!(openat, c"openat");
openat!(openat64, c"openat64");

/// Counts a folder that is about to be made under the folder.
///
/// # Safety
///
/// `path` must point to a string that ends with a zero byte.
unsafe fn make_folder(path: *const c_char, pass: impl FnOnce() -> c_int) -> c_int {
    // SAFETY: the caller passes on what the C function was given.
    match unsafe { watched_path(path) } {
        // One that is there is not made.
        Some((plan, path)) if !path.exists() => {
            change(plan, &format!("mkdir\t{}", path.display()), pass)
        }
        _ => pass(),
    }
}

/// # Safety
///
/// As `mkdir(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkdir(path: *const c_char, mode: c_uint) -> c_int {
    type Real = unsafe extern "C" fn(*const c_char, c_uint) -> c_int;
    let real = real!(c"mkdir", Real);
    // SAFETY: the caller's arguments.
    let pass = || unsafe { real(path, mode) };

    // SAFETY: it is a string, as `mkdir` asks.
    unsafe { make_folder(path, pass) }
}

/// # Safety
///
/// As `mkdirat(2)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mkdirat(dirfd: c_int, path: *const c_char, mode: c_uint) -> c_int {
    type Real = unsafe extern "C" fn(c_int, *const c_char, c_uint) -> c_int;
    let real = real!(c"mkdirat", Real);
    // SAFETY: the caller's arguments.
    let pass = || unsafe { real(dirfd, path, mode) };

    // A path from another folder than the current one is not watched.
    if dirfd != AT_FDCWD {
        return pass();
    }
    // SAFETY: it is a string, as `mkdirat` asks.
    unsafe { make_folder(path, pass) }
}
