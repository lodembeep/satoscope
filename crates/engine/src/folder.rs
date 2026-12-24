//! Which folders the engine may write in: one that is not there yet, an
//! empty one, or one it made itself. Anything else holds someone's data, and
//! is refused before a file in it is made, changed or deleted.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

use logs::{LogError, Logs};

use crate::Error;

/// The file a new folder gets before anything else, so that a first run that
/// stops early can go on.
const MARKER: &str = "satoscope-engine";

/// What [`MARKER`] holds.
const TEXT: &[u8] = b"satoscope engine folder\n";

/// Makes sure the engine may write in `dir`, and marks a new folder.
///
/// # Errors
///
/// Returns [`Error::NotEngineFolder`] for a folder with anything in it that
/// the engine did not make, which is left as it is, or an error if the folder
/// cannot be read or marked.
pub(crate) fn claim(dir: &Path) -> Result<(), Error> {
    // Not a folder: the files would be made in the current one.
    if dir.as_os_str().is_empty() {
        return Err(Error::NotEngineFolder(dir.to_path_buf()));
    }
    let entries = match fs::read_dir(dir) {
        // Two entries are enough to tell the cases apart.
        Ok(entries) => entries
            .take(2)
            .collect::<io::Result<Vec<_>>>()
            .map_err(LogError::from)?
            .len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(LogError::from(error).into()),
    };
    if entries == 0 {
        return mark(dir);
    }

    match fs::read(dir.join(MARKER)) {
        Ok(text) if text == TEXT => return Ok(()),
        // A run stopped while it wrote the mark, with nothing else made yet.
        Ok(text) if entries == 1 && TEXT.starts_with(&text) => return mark(dir),
        _ => {}
    }
    // A folder from before the mark.
    if Logs::holds_list(dir)? {
        return Ok(());
    }

    Err(Error::NotEngineFolder(dir.to_path_buf()))
}

/// Whether `dir` is a folder the engine made. This only reads.
#[must_use]
pub fn is_engine_folder(dir: &Path) -> bool {
    matches!(fs::read(dir.join(MARKER)), Ok(text) if text == TEXT)
        || Logs::holds_list(dir).unwrap_or(false)
}

/// Writes the mark and syncs it, making the folder first if it is not there.
fn mark(dir: &Path) -> Result<(), Error> {
    let write = || -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let mut file = File::create(dir.join(MARKER))?;
        file.write_all(TEXT)?;
        file.sync_all()?;
        File::open(dir)?.sync_all()
    };

    write().map_err(|error| LogError::from(error).into())
}
