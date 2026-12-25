//! Abstraction over where blocks come from.

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use bitcoin::consensus::encode::{FromHexError, deserialize_hex};
use bitcoin::{Block, BlockHash};

/// A source of blocks, in chain order.
///
/// Downstream ingest code is generic over this trait, so it can run against
/// a fixed fixture chain in tests and, later, a live P2P connection in
/// production without caring which.
pub trait BlockSource {
    /// Error produced by this source.
    type Error: std::error::Error;

    /// Returns the next block, or `None` once the source is exhausted.
    ///
    /// # Errors
    ///
    /// Returns an error if the next block could not be read or decoded.
    fn next_block(&mut self) -> Result<Option<Block>, Self::Error>;
}

/// Blocks asked for one at a time, in any order: a [`BlockSource`] only goes
/// forward.
pub trait BlockAccess {
    /// Error produced by this source.
    type Error: std::error::Error + Send + Sync + 'static;

    /// Returns the block with this hash.
    ///
    /// # Errors
    ///
    /// Returns an error if the block could not be got.
    fn block(&mut self, hash: BlockHash) -> Result<Block, Self::Error>;
}

/// Error produced by [`FixtureBlockSource`].
#[derive(Debug)]
pub enum FixtureError {
    /// The fixture file could not be read.
    Io(io::Error),

    /// A line in the fixture could not be decoded as a block.
    Decode(FromHexError),
}

impl fmt::Display for FixtureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "could not read fixture: {error}"),
            Self::Decode(error) => write!(f, "could not decode fixture block: {error}"),
        }
    }
}

impl std::error::Error for FixtureError {}

/// Replays a fixed chain of blocks read from a checked-in fixture file.
///
/// The fixture file holds one hex-encoded, consensus-serialized block per
/// line, in chain order starting from genesis.
pub struct FixtureBlockSource {
    blocks: std::vec::IntoIter<Block>,
}

impl FixtureBlockSource {
    /// Loads every block from the fixture file at `path`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, or a line cannot be
    /// decoded as a block.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, FixtureError> {
        let contents = fs::read_to_string(path).map_err(FixtureError::Io)?;

        let blocks = contents
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| deserialize_hex(line.trim()).map_err(FixtureError::Decode))
            .collect::<Result<Vec<Block>, _>>()?;

        Ok(Self {
            blocks: blocks.into_iter(),
        })
    }
}

impl BlockSource for FixtureBlockSource {
    type Error = FixtureError;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        Ok(self.blocks.next())
    }
}
