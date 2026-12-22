//! Errors of the sorted files.

use std::path::PathBuf;

/// Why an operation on the sorted files failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The system refused a read or a write.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// What the system said.
        source: std::io::Error,
    },

    /// A file is not what was written.
    #[error("{} is damaged: {what}", path.display())]
    Damaged {
        /// The file.
        path: PathBuf,
        /// What does not fit.
        what: &'static str,
    },

    /// The rows given to a flush are not in strictly increasing key order.
    #[error("rows must come in strictly increasing key order")]
    Unsorted,

    /// A value of all 0xFF bytes, which marks a delete in the files.
    #[error("a value of all 0xFF bytes is the delete marker and cannot be stored")]
    Marker,

    /// The section given to open or commit does not fit.
    #[error("invalid list section: {0}")]
    Section(&'static str),
}

impl Error {
    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io { path, source }
    }
}
