#![deny(missing_docs)]

//! What Linux and Windows do differently: reads and writes at an offset, the
//! sync of a folder, opening a file that another process deletes or replaces,
//! the free disk space, the machine's memory, the limit of open files and the
//! signal that asks a process to end. Nothing else in the workspace asks which system it is on,
//! but for the home folder.

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub use std::os::unix::fs::FileExt;

#[cfg(unix)]
pub use unix::{
    allow_open_files, free_bytes, machine_memory, open, open_files_allowed, open_replaced,
    sync_dir, terminated,
};
#[cfg(windows)]
pub use windows::{
    FileExt, allow_open_files, free_bytes, machine_memory, open, open_files_allowed, open_replaced,
    sync_dir, terminated,
};

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::ErrorKind;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn bytes_are_read_where_they_were_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"").unwrap();
        let file = File::options().read(true).write(true).open(path).unwrap();

        // Past the end first: what is between is zeros.
        file.write_all_at(b"cd", 4).unwrap();
        file.write_all_at(b"ab", 0).unwrap();

        let mut bytes = [1; 6];
        file.read_exact_at(&mut bytes, 0).unwrap();
        assert_eq!(&bytes, b"ab\0\0cd");
        let mut bytes = [0; 2];
        file.read_exact_at(&mut bytes, 4).unwrap();
        assert_eq!(&bytes, b"cd");

        for offset in [5, 6, 100] {
            let error = file.read_exact_at(&mut bytes, offset).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
        }
    }

    #[test]
    fn a_file_being_deleted_is_there_or_gone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let done = AtomicBool::new(false);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..500 {
                    fs::write(&path, b"a").unwrap();
                    fs::remove_file(&path).unwrap();
                }
                done.store(true, Ordering::Relaxed);
            });
            while !done.load(Ordering::Relaxed) {
                if let Err(error) = open(File::options().read(true), &path) {
                    assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
                }
            }
        });
    }

    #[test]
    fn a_file_being_replaced_is_always_there() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let new = dir.path().join("new");
        fs::write(&path, b"a").unwrap();
        let done = AtomicBool::new(false);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..500 {
                    fs::write(&new, b"a").unwrap();
                    fs::rename(&new, &path).unwrap();
                }
                done.store(true, Ordering::Relaxed);
            });
            while !done.load(Ordering::Relaxed) {
                assert_eq!(open_replaced(&path).unwrap().metadata().unwrap().len(), 1);
            }
        });

        let missing = open_replaced(&new).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn a_folder_syncs_and_a_missing_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("file"), b"a").unwrap();
        sync_dir(dir.path()).unwrap();

        let missing = sync_dir(&dir.path().join("missing")).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn the_system_tells_its_disk_and_memory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_bytes(dir.path()).unwrap() > 0);
        // No machine that builds this has less than 256 MB.
        assert!(machine_memory().unwrap() > 256 << 20);
    }
}
