//! Loaded into a process with `LD_PRELOAD`, in front of the C library. It
//! counts what changes the files under one folder, stops the process before
//! a chosen change, refuses one, or fills the disk after a chosen number of
//! bytes.
//!
//! It takes over the calls through which Rust's standard library writes,
//! truncates, syncs, renames and deletes, and passes each on to the C
//! library. `unsafe` is needed for that and nothing else.

// The one exception to the workspace's ban, for this file only.
#![allow(unsafe_code)]

use std::ffi::{CStr, OsStr, c_char, c_int, c_void};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// The exit status of a process stopped on purpose. `lib.rs` has the same.
const STOPPED: c_int = 86;
const ENOSPC: c_int = 28;
const EIO: c_int = 5;

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn _exit(status: c_int) -> !;
    fn __errno_location() -> *mut c_int;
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
    /// Adds a line to the log. The log is outside the folder, so writing it
    /// is passed through.
    fn note(&self, line: &str) {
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
    /// it is the one chosen for that, and says whether it may be made.
    fn count(&self) -> bool {
        let change = CHANGES.fetch_add(1, Ordering::SeqCst) + 1;
        if self.stop_before != 0 && change >= self.stop_before {
            self.note("stopped");
            // SAFETY: `_exit` takes any status and does not return.
            unsafe { _exit(STOPPED) }
        }
        if change == self.refuse {
            self.note("refused");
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

/// Makes a change under the folder and notes it if it was made.
fn change(plan: &Plan, line: &str, make: impl FnOnce() -> c_int) -> c_int {
    if !plan.count() {
        return -1;
    }
    let result = make();
    if result == 0 {
        plan.note(line);
    }

    result
}

/// Writes through `write`, as far as the disk has room.
fn fill(plan: &Plan, line: &str, count: usize, write: impl FnOnce(usize) -> isize) -> isize {
    if !plan.count() {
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
        plan.note("full");
        fail(ENOSPC);
        return -1;
    }

    let written = write(granted);
    if written >= 0 {
        plan.note(line);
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
        Some((plan, path)) => fill(plan, &format!("write\t{}", path.display()), count, pass),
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
        Some((plan, path)) => fill(plan, &format!("write\t{}", path.display()), count, pass),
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
        Some((plan, path)) => change(plan, &format!("truncate\t{}", path.display()), pass),
        None => pass(),
    }
}

/// Syncs through the C library's function, noting it.
fn sync(fd: c_int, real: unsafe extern "C" fn(c_int) -> c_int) -> c_int {
    // SAFETY: both functions it is given take any descriptor.
    let pass = || unsafe { real(fd) };

    match watched_fd(fd) {
        Some((plan, path)) => change(plan, &format!("sync\t{}", path.display()), pass),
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
            let line = format!("rename\t{}\t{}", from.display(), to.display());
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
