//! The library against a small process that makes every kind of change.

// It loads a library in front of the C library, which only Linux can.
#![cfg(target_os = "linux")]

use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use faults::{Change, Fault, Run, run};

const DIR: &str = "SATOSCOPE_FAULTS_DIR";
const UNSYNCED: &str = "SATOSCOPE_FAULTS_UNSYNCED";
/// Writes to `old` between the rename and the folder's sync: `append` or
/// `overwrite`.
const GAP: &str = "SATOSCOPE_FAULTS_GAP";

/// Run by the tests below, under the library.
#[test]
fn child() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    let dir = PathBuf::from(dir);
    let synced = std::env::var_os(UNSYNCED).is_none();
    let steps = || -> std::io::Result<()> {
        let new = dir.join("list.tmp");
        let mut file = File::create(&new)?;
        file.write_all(b"0123456789")?;
        file.write_all_at(b"ab", 2)?;
        file.set_len(8)?;
        file.set_len(8)?;
        if synced {
            file.sync_data()?;
        }
        fs::rename(new, dir.join("list"))?;
        if let Ok(gap) = std::env::var(GAP) {
            let append = gap == "append";
            let mut old = File::options()
                .write(true)
                .append(append)
                .open(dir.join("old"))?;
            old.write_all(b"new")?;
        }
        File::open(&dir)?.sync_all()?;
        fs::remove_file(dir.join("old"))
    };

    if let Err(error) = steps() {
        // 5 is the input/output error of a refused change.
        assert!(
            error.kind() == ErrorKind::StorageFull || error.raw_os_error() == Some(5),
            "{error}"
        );
    }
}

fn under(fault: Fault, unsynced: bool) -> (tempfile::TempDir, Run) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("old"), b"old").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "child"]).env(DIR, dir.path());
    if unsynced {
        command.env(UNSYNCED, "1");
    }
    let run = run(dir.path(), fault, &mut command);

    (dir, run)
}

fn path(dir: &Path, name: &str) -> PathBuf {
    fs::canonicalize(dir).unwrap().join(name)
}

#[test]
fn every_change_is_seen_in_order() {
    let (dir, run) = under(Fault::None, false);

    let new = path(dir.path(), "list.tmp");
    assert!(run.status.success(), "{}", run.output);
    assert_eq!(
        run.changes,
        [
            Change::Create(new.clone()),
            Change::Write(new.clone()),
            Change::Write(new.clone()),
            // The second truncation is to the length the file has.
            Change::Truncate(new.clone()),
            Change::Sync(new.clone()),
            Change::Rename(new, path(dir.path(), "list")),
            Change::Sync(path(dir.path(), "")),
            Change::Delete(path(dir.path(), "old")),
        ]
    );
    assert_eq!(fs::read(dir.path().join("list")).unwrap(), b"01ab4567");
    run.assert_synced_around("list");
}

/// The call and the file of change number `change` of `whole`, as a run says
/// a fault hit them: under its own folder.
fn hit_at(dir: &Path, whole: &(tempfile::TempDir, Run), change: u64) -> (String, PathBuf) {
    let at = usize::try_from(change).unwrap() - 1;
    let (call, file) = whole.1.changes[at].call().unwrap();
    let file = file
        .strip_prefix(whole.0.path().canonicalize().unwrap())
        .unwrap();

    (call.to_owned(), dir.canonicalize().unwrap().join(file))
}

#[test]
fn a_stop_comes_before_the_change_it_names() {
    let whole = under(Fault::None, false);
    assert_eq!(whole.1.hit, None);
    for change in 1..=8 {
        let (dir, run) = under(Fault::StopBefore(change), false);

        assert!(run.stopped(), "{change}: {}", run.output);
        assert_eq!(run.changes.len() as u64, change);
        assert_eq!(run.changes.last(), Some(&Change::Stopped));
        assert_eq!(
            run.hit,
            Some(hit_at(dir.path(), &whole, change)),
            "{change}"
        );
        assert_eq!(dir.path().join("list").exists(), change > 6, "{change}");
        assert!(dir.path().join("old").exists());
    }
    let (_dir, run) = under(Fault::StopBefore(9), false);
    assert!(run.status.success() && !run.stopped(), "{}", run.output);
}

#[test]
fn a_refused_change_is_not_made_and_the_process_hears_of_it() {
    let whole = under(Fault::None, false);
    for change in 1..=8 {
        let (dir, run) = under(Fault::Refuse(change), false);

        assert!(run.status.success(), "{change}: {}", run.output);
        assert!(run.changes.contains(&Change::Refused), "{change}");
        assert_eq!(
            run.hit,
            Some(hit_at(dir.path(), &whole, change)),
            "{change}"
        );
        assert_eq!(dir.path().join("list").exists(), change > 6, "{change}");
        assert!(dir.path().join("old").exists(), "{change}");
    }
}

#[test]
fn a_full_disk_takes_the_bytes_it_has_room_for() {
    for room in 0..12 {
        let (dir, run) = under(Fault::DiskFull(room), false);

        assert!(run.status.success(), "{room}: {}", run.output);
        assert!(run.changes.contains(&Change::Full), "{room}");
        assert_eq!(run.hit.as_ref().unwrap().0, "write", "{room}");
        let written = fs::read(dir.path().join("list.tmp")).unwrap();
        let first = usize::try_from(room.min(10)).unwrap();
        assert_eq!(written.len(), first, "{room}");
        assert!(!dir.path().join("list").exists());
    }
    // Room for all of it.
    let (_dir, run) = under(Fault::DiskFull(12), false);
    assert!(!run.changes.contains(&Change::Full), "{}", run.output);
    // Ten bytes, then two.
    assert_eq!(run.rooms(), [0, 10]);
}

#[test]
#[should_panic(expected = "not synced at a commit")]
fn a_rename_of_unsynced_bytes_is_caught() {
    under(Fault::None, true).1.assert_synced_around("list");
}

/// Runs the child with a write between the rename and the folder's sync.
fn with_a_write_in_the_gap(gap: &str) -> (tempfile::TempDir, Run) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("old"), b"old").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "child"])
        .env(DIR, dir.path())
        .env(GAP, gap);
    let run = run(dir.path(), Fault::None, &mut command);
    assert!(run.status.success(), "{}", run.output);

    (dir, run)
}

#[test]
fn an_append_before_the_folder_is_synced_is_taken_with_a_list() {
    let (_dir, run) = with_a_write_in_the_gap("append");

    run.assert_synced_around_listed("list", |_, _| None);
}

#[test]
#[should_panic(expected = "before")]
fn an_append_before_the_folder_is_synced_is_caught_without_a_list() {
    with_a_write_in_the_gap("append")
        .1
        .assert_synced_around("list");
}

#[test]
#[should_panic(expected = "before")]
fn an_overwrite_before_the_folder_is_synced_is_caught() {
    with_a_write_in_the_gap("overwrite")
        .1
        .assert_synced_around_listed("list", |_, _| None);
}

/// What [`two_commits`] does between a rename and the folder's sync.
const WINDOW: &str = "SATOSCOPE_FAULTS_WINDOW";

/// Run by the tests below: makes the file `a`, commits a list that names it,
/// then commits a list that names `n` in its place.
#[test]
fn two_commits() {
    let (Some(dir), Ok(window)) = (std::env::var_os(DIR), std::env::var(WINDOW)) else {
        return;
    };
    let dir = PathBuf::from(dir);
    let folder = File::open(&dir).unwrap();
    let make = |name: &str, bytes: &[u8]| {
        let mut file = File::create(dir.join(name)).unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
    };
    let rename = |from: &str, to: &str| fs::rename(dir.join(from), dir.join(to)).unwrap();
    let commit = |names: &str, gap: &dyn Fn()| {
        make("list.tmp", names.as_bytes());
        rename("list.tmp", "list");
        gap();
        folder.sync_all().unwrap();
    };

    make("a", b"a");
    folder.sync_all().unwrap();
    commit("a", &|| {
        if window == "start moved" {
            rename("old", "b");
        }
    });
    commit("n", &|| match window.as_str() {
        "made" => {
            make("m.tmp", b"m");
            rename("m.tmp", "m");
            fs::create_dir(dir.join("sub")).unwrap();
        }
        "held" => make("n", b"n"),
        "moved" => rename("a", "b"),
        "replaced" => {
            make("m.tmp", b"m");
            rename("m.tmp", "a");
        }
        "emptied" => make("a", b""),
        _ => {}
    });
}

/// Checks the order of the syncs of [`two_commits`], with a list that names
/// one file, which it holds all of.
fn check_two_commits(window: &str) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("old"), b"old").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "two_commits"])
        .env(DIR, dir.path())
        .env(WINDOW, window);
    let run = run(dir.path(), Fault::None, &mut command);
    assert!(run.status.success(), "{}", run.output);

    run.assert_synced_around_listed("list", |list, path| {
        let named = path
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes() == list);
        (!named).then_some(0)
    });
}

#[test]
fn a_new_file_no_commit_holds_may_be_made_before_the_folder_is_synced() {
    check_two_commits("made");
}

#[test]
#[should_panic(expected = "before")]
fn a_new_file_the_commit_holds_is_caught() {
    check_two_commits("held");
}

#[test]
#[should_panic(expected = "before")]
fn a_move_of_a_file_the_commit_before_holds_is_caught() {
    check_two_commits("moved");
}

#[test]
#[should_panic(expected = "before")]
fn a_rename_over_a_file_the_commit_before_holds_is_caught() {
    check_two_commits("replaced");
}

#[test]
#[should_panic(expected = "before")]
fn emptying_a_file_before_the_folder_is_synced_is_caught() {
    check_two_commits("emptied");
}

#[test]
#[should_panic(expected = "before")]
fn a_move_of_a_file_there_at_the_start_is_caught() {
    check_two_commits("start moved");
}

#[test]
#[should_panic(expected = "so nothing was tested")]
fn a_run_that_changes_nothing_fails() {
    let dir = tempfile::tempdir().unwrap();
    // No folder to work in: the child does nothing.
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", "child"]);

    run(dir.path(), Fault::None, &mut command);
}

/// Calls through which the shell and its tools make and delete files and
/// folders, each of which has to be seen: `open`, `open64`, `openat`,
/// `mkdir`, `unlinkat` and `rmdir`.
#[test]
fn files_and_folders_made_and_emptied_are_seen() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("old"), b"old").unwrap();
    fs::write(dir.path().join("kept"), b"kept").unwrap();
    let mut command = Command::new("/bin/sh");
    command.current_dir(dir.path()).args([
        "-c",
        "mkdir sub && : > sub/redirected && touch sub/touched && cp old sub/copied \
         && : > old && : >> kept && mkdir gone gone/inner && : > gone/file \
         && rmdir gone/inner && rm -r gone",
    ]);

    let run = run(dir.path(), Fault::None, &mut command);

    assert!(run.status.success(), "{}", run.output);
    for change in [
        Change::Mkdir(path(dir.path(), "sub")),
        Change::Create(path(dir.path(), "sub/redirected")),
        Change::Create(path(dir.path(), "sub/touched")),
        Change::Create(path(dir.path(), "sub/copied")),
        Change::Truncate(path(dir.path(), "old")),
        Change::Delete(path(dir.path(), "gone/inner")),
        Change::Delete(path(dir.path(), "gone/file")),
        Change::Delete(path(dir.path(), "gone")),
    ] {
        assert!(
            run.changes.contains(&change),
            "{change:?}: {:?}",
            run.changes
        );
    }
    // Opened to append to what is there, which changes nothing by itself.
    let kept = path(dir.path(), "kept");
    assert!(
        !run.changes.iter().any(|change| matches!(
            change,
            Change::Create(path) | Change::Truncate(path) if *path == kept
        )),
        "{:?}",
        run.changes
    );
}
