//! A copy of what the map holds of the whole chain, kept in the index folder,
//! so that the next launch adds only the blocks that came after. It is only a
//! copy: whatever is wrong with it, the map is read from the index again.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::process;

use codec::checksum::crc32c;

use crate::fold::Folds;

/// The file in the index folder, and the one it is written to before that.
const NAME: &str = "map";
/// With the process after it, so that two windows do not write into one.
const NEW: &str = "map.new";
/// What a file starts with. The last byte is the version of what follows.
const MAGIC: [u8; 8] = *b"SATOMAP\x02";

/// What is kept of one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Kept {
    pub(crate) time: u32,
    pub(crate) clock: u32,
    pub(crate) gap: u32,
    pub(crate) txs: u32,
}

/// A copy as read back.
#[derive(Debug)]
pub struct Saved {
    /// The hash of the last block it holds.
    pub(crate) hash: [u8; 32],
    /// The bytes the map that made it could take.
    pub(crate) room: u64,
    /// By height, and never empty.
    pub(crate) blocks: Vec<Kept>,
    pub(crate) folds: Folds,
}

impl PartialEq for Saved {
    /// Copies of the same blocks: a map is made of its blocks alone.
    fn eq(&self, other: &Self) -> bool {
        (self.hash, self.room, &self.blocks) == (other.hash, other.room, &other.blocks)
    }
}

impl Eq for Saved {}

impl Saved {
    /// How many blocks it holds.
    #[must_use]
    pub fn blocks(&self) -> u32 {
        // Only that many are read back.
        u32::try_from(self.blocks.len()).unwrap_or(u32::MAX)
    }
}

/// Numbers one after another, as the file holds them.
#[derive(Debug, Default)]
pub(crate) struct Writer(Vec<u8>);

impl Writer {
    pub(crate) fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    pub(crate) fn u32(&mut self, number: u32) {
        self.bytes(&number.to_be_bytes());
    }

    pub(crate) fn u64(&mut self, number: u64) {
        self.bytes(&number.to_be_bytes());
    }

    pub(crate) fn i64(&mut self, number: i64) {
        self.bytes(&number.to_be_bytes());
    }

    /// How many of something follow.
    pub(crate) fn count(&mut self, count: usize) {
        self.u64(count as u64);
    }
}

/// Reads what [`Writer`] wrote: `None` once it runs out.
#[derive(Debug)]
pub(crate) struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (taken, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;

        Some(*taken)
    }

    pub(crate) fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_be_bytes)
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_be_bytes)
    }

    pub(crate) fn i64(&mut self) -> Option<i64> {
        self.array().map(i64::from_be_bytes)
    }

    /// As many of what `one` reads as the number before them says.
    pub(crate) fn list<T>(
        &mut self,
        mut one: impl FnMut(&mut Self) -> Option<T>,
    ) -> Option<Vec<T>> {
        // Nothing is reserved for a count that the bytes may not bear out.
        (0..self.u64()?).map(|_| one(self)).collect()
    }
}

/// The bytes of the file.
pub(crate) fn encode(
    hash: [u8; 32],
    room: u64,
    blocks: impl ExactSizeIterator<Item = Kept>,
    folds: &Folds,
) -> Vec<u8> {
    let mut out = Writer::default();
    out.bytes(&MAGIC);
    out.bytes(&hash);
    out.u64(room);
    out.count(blocks.len());
    for block in blocks {
        out.u32(block.time);
        out.u32(block.clock);
        out.u32(block.gap);
        out.u32(block.txs);
    }
    folds.write(&mut out);
    let sum = crc32c(0, &out.0);
    out.u32(sum);

    out.0
}

/// What [`encode`] made, or `None` for anything else.
pub(crate) fn decode(bytes: &[u8]) -> Option<Saved> {
    let (body, sum) = bytes.split_last_chunk::<4>()?;
    if crc32c(0, body) != u32::from_be_bytes(*sum) {
        return None;
    }
    let mut cursor = Cursor(body);
    if cursor.array()? != MAGIC {
        return None;
    }
    let hash = cursor.array()?;
    let room = cursor.u64()?;
    let blocks = cursor.list(|cursor| {
        Some(Kept {
            time: cursor.u32()?,
            clock: cursor.u32()?,
            gap: cursor.u32()?,
            txs: cursor.u32()?,
        })
    })?;
    let folds = Folds::read(&mut cursor)?;
    let fits = !blocks.is_empty() && u32::try_from(blocks.len()).is_ok();

    (fits && cursor.0.is_empty()).then_some(Saved {
        hash,
        room,
        blocks,
        folds,
    })
}

/// The copy in `folder`, if there is a whole one of this version.
#[must_use]
pub fn read(folder: &Path) -> Option<Saved> {
    decode(&fs::read(folder.join(NAME)).ok()?)
}

/// Puts `bytes` in place of the copy in `folder`: a run stopped meanwhile
/// leaves the one before.
///
/// # Errors
///
/// Returns an error if the file cannot be written.
pub fn write(folder: &Path, bytes: &[u8]) -> io::Result<()> {
    let new = folder.join(format!("{NEW}.{}", process::id()));
    let written = File::create(&new)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&new, folder.join(NAME)));
    if written.is_err() {
        // Nothing to do if it cannot be: the next write replaces it.
        let _ = fs::remove_file(&new);
    }

    written
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::Block;

    #[test]
    fn a_copy_reads_back_and_anything_else_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path()), None);
        let mut folds = Folds::default();
        folds.add(&Block {
            height: 0,
            time: 1000,
            clock: 900,
            gap: 0,
            txs: 2,
            out: 7,
            coins: Vec::new(),
        });
        let block = Kept {
            time: 1000,
            clock: 900,
            gap: 0,
            txs: 2,
        };
        let bytes = encode([3; 32], 100, [block].into_iter(), &folds);

        write(dir.path(), &bytes).unwrap();
        let saved = read(dir.path()).unwrap();
        assert_eq!((saved.hash, saved.room, saved.blocks()), ([3; 32], 100, 1));
        assert_eq!(saved.blocks, [block]);

        for at in [0, 8, bytes.len() / 2, bytes.len() - 1] {
            let mut wrong = bytes.clone();
            wrong[at] ^= 1;
            assert_eq!(decode(&wrong), None);
            assert_eq!(decode(&bytes[..at]), None);
        }
        assert_eq!(decode(&encode([3; 32], 100, [].into_iter(), &folds)), None);
    }
}
