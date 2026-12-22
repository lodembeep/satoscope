//! What a table puts in the engine's list: which files are valid. All
//! numbers are big-endian:
//!
//! ```text
//! version u8, shift u32, next file number u64, slices u32
//! per slice: number u32, runs u32
//! per run:   level u32, files u32
//! per file:  number u64, bytes u64, checksum u32
//! ```

use crate::Error;
use crate::file::FileMeta;

const VERSION: u8 = 1;

/// A run: its level and its files.
pub(crate) type RunMeta = (u32, Vec<FileMeta>);

/// The decoded section. The runs of a slice are oldest first.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Section {
    pub(crate) shift: u32,
    pub(crate) next_id: u64,
    pub(crate) slices: Vec<(u32, Vec<RunMeta>)>,
}

impl Section {
    pub(crate) fn files(&self) -> impl Iterator<Item = &FileMeta> {
        self.slices
            .iter()
            .flat_map(|(_, runs)| runs)
            .flat_map(|(_, files)| files)
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let count = |length: usize| u32::try_from(length).unwrap_or(u32::MAX).to_be_bytes();
        let mut out = vec![VERSION];
        out.extend_from_slice(&self.shift.to_be_bytes());
        out.extend_from_slice(&self.next_id.to_be_bytes());
        out.extend_from_slice(&count(self.slices.len()));
        for (slice, runs) in &self.slices {
            out.extend_from_slice(&slice.to_be_bytes());
            out.extend_from_slice(&count(runs.len()));
            for (level, files) in runs {
                out.extend_from_slice(&level.to_be_bytes());
                out.extend_from_slice(&count(files.len()));
                for file in files {
                    out.extend_from_slice(&file.id.to_be_bytes());
                    out.extend_from_slice(&file.bytes.to_be_bytes());
                    out.extend_from_slice(&file.checksum.to_be_bytes());
                }
            }
        }
        out
    }

    pub(crate) fn decode(mut bytes: &[u8]) -> Result<Self, Error> {
        let bytes = &mut bytes;
        if take::<1>(bytes)? != [VERSION] {
            return Err(Error::Section("unknown version"));
        }
        let shift = u32::from_be_bytes(take(bytes)?);
        let next_id = u64::from_be_bytes(take(bytes)?);
        let mut slices = Vec::new();
        for _ in 0..u32::from_be_bytes(take(bytes)?) {
            let slice = u32::from_be_bytes(take(bytes)?);
            let mut runs = Vec::new();
            for _ in 0..u32::from_be_bytes(take(bytes)?) {
                let level = u32::from_be_bytes(take(bytes)?);
                let mut files = Vec::new();
                for _ in 0..u32::from_be_bytes(take(bytes)?) {
                    files.push(FileMeta {
                        id: u64::from_be_bytes(take(bytes)?),
                        bytes: u64::from_be_bytes(take(bytes)?),
                        checksum: u32::from_be_bytes(take(bytes)?),
                    });
                }
                runs.push((level, files));
            }
            slices.push((slice, runs));
        }
        if !bytes.is_empty() {
            return Err(Error::Section("bytes left over"));
        }
        Ok(Self {
            shift,
            next_id,
            slices,
        })
    }
}

/// The next `N` bytes.
fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], Error> {
    let (first, rest) = bytes
        .split_first_chunk::<N>()
        .ok_or(Error::Section("cut off"))?;
    *bytes = rest;
    Ok(*first)
}
