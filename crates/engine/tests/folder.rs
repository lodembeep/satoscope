//! The engine writes only in a folder that is new, empty or its own.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use engine::{Engine, Error};

const RAM: u64 = 1 << 30;

/// Every file and folder under `dir`, with what the files hold.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut all = BTreeMap::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path.clone());
                all.insert(path, None);
            } else {
                let bytes = fs::read(&path).unwrap();
                all.insert(path, Some(bytes));
            }
        }
    }

    all
}

/// Puts `files` in a new folder, and checks that the engine refuses it and
/// leaves it as it was.
fn refused(files: &[(&str, &[u8])]) {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let before = contents(dir.path());

    let error = Engine::open(dir.path(), RAM).map(drop).unwrap_err();

    assert!(matches!(error, Error::NotEngineFolder(_)), "{error}");
    assert_eq!(contents(dir.path()), before);
}

#[test]
fn an_lmdb_index_is_left_as_it_is() {
    refused(&[("data.mdb", b"pages"), ("lock.mdb", b"readers")]);
    refused(&[("index/data.mdb", b"pages"), ("utxo/data.mdb", b"pages")]);
}

#[test]
fn a_folder_with_other_files_is_left_as_it_is() {
    refused(&[("notes.txt", b"mine")]);
    refused(&[("list", b"milk, eggs")]);
    refused(&[("blocks.log", b""), ("lock", b"")]);
    refused(&[("satoscope-engine", b"not the mark")]);
    refused(&[("satoscope-engine", b""), ("notes.txt", b"mine")]);
}

#[test]
fn a_folder_with_clusters_is_left_as_it_is() {
    refused(&[("clusters/3/list", b"mine"), ("clusters/notes", b"mine")]);
}

#[test]
fn a_first_run_that_stopped_early_goes_on() {
    let new = tempfile::tempdir().unwrap();
    let dir = new.path().join("index");
    drop(Engine::open(&dir, RAM).unwrap());
    let mark = fs::read(dir.join("satoscope-engine")).unwrap();

    // Stopped at the mark, whole or not, and after some of the logs.
    for (text, partial) in [(&mark[..0], false), (&mark[..3], false), (&mark[..], true)] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("satoscope-engine"), text).unwrap();
        if partial {
            fs::create_dir(dir.path().join("addrs")).unwrap();
            fs::write(dir.path().join("blocks.log"), b"").unwrap();
            fs::write(dir.path().join("list.tmp"), b"half").unwrap();
        }
        drop(Engine::open(dir.path(), RAM).unwrap());
        assert_eq!(fs::read(dir.path().join("satoscope-engine")).unwrap(), mark);
        drop(Engine::open(dir.path(), RAM).unwrap());
    }
}

#[test]
fn an_engine_folder_from_before_the_mark_opens() {
    let dir = tempfile::tempdir().unwrap();
    drop(Engine::open(dir.path(), RAM).unwrap());
    fs::remove_file(dir.path().join("satoscope-engine")).unwrap();

    drop(Engine::open(dir.path(), RAM).unwrap());
}
