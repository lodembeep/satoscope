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

    /// A file that the section names is not there.
    #[error("{} is gone", .0.display())]
    Gone(PathBuf),

    /// A file is not what was written.
    #[error("{} is damaged: {what}", path.display())]
    Damaged {
        /// The file.
        path: PathBuf,
        /// What does not fit.
        what: &'static str,
    },

    /// What has to be in memory does not fit the table's share. The table
    /// is unchanged.
    #[error(
        "{}: {needed} bytes of memory are needed and the table's share is {share}, {} too few",
        path.display(),
        .needed.saturating_sub(*.share)
    )]
    Share {
        /// The table's directory.
        path: PathBuf,
        /// The share it has.
        share: u64,
        /// The share that would do.
        needed: u64,
    },

    /// The rows given to a flush are not in strictly increasing key order.
    #[error("rows must come in strictly increasing key order")]
    Unsorted,

    /// A value of all 0xFF bytes, which marks a delete in the files.
    #[error("a value of all 0xFF bytes is the delete marker and cannot be stored")]
    Marker,

    /// The merge given to install was not prepared by this table, or its
    /// files are no longer in it.
    #[error("{}: the merge no longer fits the table", .0.display())]
    Stale(PathBuf),

    /// A reader's view of files replaced since holds more than the writer
    /// allows, so it no longer reads them.
    #[error("{}: this view is too old to read, take a new one", .0.display())]
    StaleView(PathBuf),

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
