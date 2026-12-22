//! Reading the logs.

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksValue;
use codec::records::rollups::{Day, RollupMark};

use crate::LogError;
use crate::frames::{
    BlockRecord, CHUNK_ROWS, Coins, DAY_HEADER_LEN, DayHeader, DayKind, DayRecord, LinksHeader,
    Marks, RECORD_LEN, Section, checksum, decode_coins, links_header_len,
};
use crate::segments::Segments;

pub(crate) const BLOCKS: &str = "blocks.log";
pub(crate) const LINKS: &str = "links.log";
pub(crate) const DAYS: &str = "days.log";

/// Bytes of an address hash.
pub(crate) const HASH_LEN: u64 = 32;

/// The lock of the folder.
#[derive(Debug)]
pub(crate) struct Lock(pub(crate) File);

impl Drop for Lock {
    fn drop(&mut self) {
        // Closing alone would leave it held by the copy of the file that a
        // process being started has for a moment. If this fails, closing
        // still gives it up.
        let _ = self.0.unlock();
    }
}

/// Where a day's first frame is.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DayAt {
    pub(crate) day: Day,
    pub(crate) last_height: Height,
    pub(crate) offset: u64,
}

/// The logs as far as one point, for reading.
///
/// A [`Snapshot`] from [`crate::Logs::snapshot`] holds what was committed
/// then, and stays as it is while the writer goes on, until a reorg cuts
/// the logs: from then on every read returns [`LogError::Reorged`]. While a
/// snapshot lives, the folder cannot be opened again, since a new writer
/// could not tell it of a reorg.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub(crate) blocks: Arc<File>,
    pub(crate) links: Arc<File>,
    pub(crate) days: Arc<File>,
    pub(crate) addrs: Segments,
    pub(crate) coins: Segments,

    pub(crate) marks: Marks,
    pub(crate) coins_start: u64,
    pub(crate) addrs_start: u32,
    pub(crate) sections: Arc<Vec<Section>>,

    /// The complete days of `days`, in order.
    pub(crate) day_index: Arc<Vec<DayAt>>,

    /// Every address a day lists as a miner.
    pub(crate) miners: Arc<HashSet<AddrId>>,

    /// Set once a reorg has cut what this reads.
    pub(crate) stale: Arc<AtomicBool>,

    /// Held so that the folder is not opened again.
    pub(crate) _lock: Arc<Lock>,
}

impl Snapshot {
    /// Number of blocks.
    #[must_use]
    pub fn blocks(&self) -> u32 {
        self.marks.blocks
    }

    /// Number of addresses, which is the next `addr_id`.
    #[must_use]
    pub fn addresses(&self) -> u32 {
        self.marks.addresses
    }

    /// The section of each part, as committed.
    #[must_use]
    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    /// Runs `read`, and throws its result away if a reorg cut the logs
    /// before it ended. The writer marks the snapshot before it changes a
    /// byte, and the mark is looked at after the bytes are read, so bytes of
    /// a new branch, or a file cut short, are never returned as they are.
    pub(crate) fn read<T>(
        &self,
        read: impl FnOnce() -> Result<T, LogError>,
    ) -> Result<T, LogError> {
        let result = read();

        if self.stale.load(Ordering::Acquire) {
            return Err(LogError::Reorged);
        }

        result
    }

    /// The record of the block at `height`, or `None` above the last one.
    ///
    /// # Errors
    ///
    /// Returns an error if it cannot be read or is damaged, or after a
    /// reorg.
    pub fn block(&self, height: Height) -> Result<Option<BlockRecord>, LogError> {
        self.read(|| self.record(height))
    }

    pub(crate) fn record(&self, height: Height) -> Result<Option<BlockRecord>, LogError> {
        if height.0 >= self.marks.blocks {
            return Ok(None);
        }
        let offset = record_offset(height.0);
        let mut bytes = [0; RECORD_LEN];
        read_at(&self.blocks, BLOCKS, offset, &mut bytes)?;

        BlockRecord::decode(height, &bytes)
            .map(Some)
            .map_err(|what| LogError::damaged(BLOCKS, offset, what))
    }

    /// The record of the block at `height` and of the one after it, which
    /// says where the block's frames end.
    fn records(
        &self,
        height: Height,
    ) -> Result<Option<(BlockRecord, Option<BlockRecord>)>, LogError> {
        let Some(record) = self.record(height)? else {
            return Ok(None);
        };

        Ok(Some((record, self.record(Height(height.0 + 1))?)))
    }

    /// Where the `links` frame of the block at `height` is.
    fn links_frame(&self, height: Height) -> Result<Option<Range<u64>>, LogError> {
        let Some((record, next)) = self.records(height)? else {
            return Ok(None);
        };
        let end = next.map_or(self.marks.links_len, |next| next.links_offset);

        within(LINKS, record.links_offset..end, self.marks.links_len).map(Some)
    }

    /// The `links` row of one transaction, or `None` if there is none.
    ///
    /// Only the chunk that holds it is read.
    ///
    /// # Errors
    ///
    /// Returns an error if a read fails or what is read is damaged, or
    /// after a reorg.
    pub fn links(&self, height: Height, tx: TxIndex) -> Result<Option<LinksValue>, LogError> {
        self.read(|| self.row(height, tx.0 as usize))
    }

    fn row(&self, height: Height, tx: usize) -> Result<Option<LinksValue>, LogError> {
        let Some(frame) = self.links_frame(height)? else {
            return Ok(None);
        };
        let damaged = |what| LogError::damaged(LINKS, frame.start, what);
        let frame_len = len_of(&frame).ok_or(damaged("frame too long"))?;

        let mut count = [0; 4];
        if frame_len < count.len() {
            return Err(damaged("frame too short"));
        }
        read_at(&self.links, LINKS, frame.start, &mut count)?;
        let header_len = links_header_len(u32::from_be_bytes(count) as usize);
        if header_len > frame_len {
            return Err(damaged("header past the frame"));
        }
        let mut header = vec![0; header_len];
        read_at(&self.links, LINKS, frame.start, &mut header)?;
        let header = LinksHeader::decode(height, &header, frame_len).map_err(damaged)?;

        if tx >= header.txs {
            return Ok(None);
        }
        let index = tx / CHUNK_ROWS;
        let range = header.chunk(index);
        let mut chunk = vec![0; range.len()];
        read_at(
            &self.links,
            LINKS,
            frame.start + range.start as u64,
            &mut chunk,
        )?;
        let mut rows = header.rows(height, index, &chunk).map_err(damaged)?;

        Ok(Some(rows.swap_remove(tx % CHUNK_ROWS)))
    }

    /// The `links` rows of one block, or `None` above the last one.
    ///
    /// # Errors
    ///
    /// Returns an error if a read fails or what is read is damaged, or
    /// after a reorg.
    pub fn links_block(&self, height: Height) -> Result<Option<Vec<LinksValue>>, LogError> {
        self.read(|| self.rows(height))
    }

    pub(crate) fn rows(&self, height: Height) -> Result<Option<Vec<LinksValue>>, LogError> {
        let Some(frame) = self.links_frame(height)? else {
            return Ok(None);
        };
        let damaged = |what| LogError::damaged(LINKS, frame.start, what);

        let mut bytes = vec![0; len_of(&frame).ok_or(damaged("frame too long"))?];
        read_at(&self.links, LINKS, frame.start, &mut bytes)?;
        let count = bytes.first_chunk().ok_or(damaged("frame too short"))?;
        let header_len = links_header_len(u32::from_be_bytes(*count) as usize);
        let header = bytes
            .get(..header_len)
            .ok_or(damaged("header past the frame"))?;
        let header = LinksHeader::decode(height, header, bytes.len()).map_err(damaged)?;

        let mut rows = Vec::with_capacity(header.txs);
        for index in 0..header.chunks() {
            rows.append(
                &mut header
                    .rows(height, index, &bytes[header.chunk(index)])
                    .map_err(damaged)?,
            );
        }

        Ok(Some(rows))
    }

    /// The `links` rows of the blocks of `heights`, one block at a time, up
    /// to the last block at most.
    pub fn links_range(
        &self,
        heights: Range<u32>,
    ) -> impl Iterator<Item = Result<(Height, Vec<LinksValue>), LogError>> + '_ {
        (heights.start..heights.end.min(self.marks.blocks)).filter_map(|height| {
            let height = Height(height);

            self.links_block(height)
                .map(|rows| rows.map(|rows| (height, rows)))
                .transpose()
        })
    }

    /// The coins the block at `height` created and spent, or `None` above
    /// the last one.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::NotKept`] if the block's coins were deleted, and
    /// an error if a read fails or what is read is damaged, or after a
    /// reorg.
    pub fn coins(&self, height: Height) -> Result<Option<Coins>, LogError> {
        self.read(|| self.coin_frame(height))
    }

    pub(crate) fn coin_frame(&self, height: Height) -> Result<Option<Coins>, LogError> {
        let Some((record, next)) = self.records(height)? else {
            return Ok(None);
        };
        if record.coins_offset < self.coins_start {
            return Err(LogError::NotKept {
                log: "the coin log",
                height: height.0,
            });
        }
        let end = next.map_or(self.marks.coins_len, |next| next.coins_offset);
        let file = self.coins.file_at(record.coins_offset);
        let frame = within(&file, record.coins_offset..end, self.marks.coins_len)?;
        let damaged = |what| LogError::damaged(file.clone(), frame.start, what);

        let mut bytes = vec![0; len_of(&frame).ok_or_else(|| damaged("frame too long"))?];
        self.coins.read(frame.start, &mut bytes)?;

        decode_coins(height, &bytes).map(Some).map_err(damaged)
    }

    /// The script hashes of the addresses first seen in the block at
    /// `height`, in `addr_id` order from the record's `first_addr_id`, or
    /// `None` above the last one.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::NotKept`] if they were deleted, and an error if a
    /// read fails or what is read is damaged, or after a reorg.
    pub fn new_addresses(&self, height: Height) -> Result<Option<Vec<[u8; 32]>>, LogError> {
        self.read(|| self.hashes(height))
    }

    pub(crate) fn hashes(&self, height: Height) -> Result<Option<Vec<[u8; 32]>>, LogError> {
        let Some((record, next)) = self.records(height)? else {
            return Ok(None);
        };
        let first = record.first_addr_id.0;
        let end = next.map_or(self.marks.addresses, |next| next.first_addr_id.0);
        let start = u64::from(first) * HASH_LEN;
        if first > end || end > self.marks.addresses {
            return Err(LogError::damaged(
                self.addrs.file_at(start),
                start,
                "ids out of order",
            ));
        }
        if first < end && first < self.addrs_start {
            return Err(LogError::NotKept {
                log: "the address log",
                height: height.0,
            });
        }

        let mut hashes = vec![[0; 32]; (end - first) as usize];
        self.addrs.read(start, hashes.as_flattened_mut())?;
        if checksum(&[&height.0.to_be_bytes(), hashes.as_flattened()]) != record.addr_checksum {
            return Err(LogError::damaged(
                self.addrs.file_at(start),
                start,
                "checksum mismatch",
            ));
        }

        Ok(Some(hashes))
    }

    /// How far the days go: the last one written and its last block.
    #[must_use]
    pub fn rollup_mark(&self) -> Option<RollupMark> {
        self.day_index.last().map(|at| RollupMark {
            day: at.day,
            height: at.last_height,
        })
    }

    /// What is written for `day`, or `None` if nothing is.
    ///
    /// # Errors
    ///
    /// Returns an error if a read fails or what is read is damaged, or
    /// after a reorg.
    pub fn day(&self, day: Day) -> Result<Option<DayRecord>, LogError> {
        self.read(|| {
            self.day_index
                .binary_search_by_key(&day, |at| at.day)
                .ok()
                .map(|index| self.day_record(self.day_index[index].offset))
                .transpose()
        })
    }

    /// The days of `days` that are written, in order.
    pub fn days(&self, days: Range<Day>) -> impl Iterator<Item = Result<DayRecord, LogError>> + '_ {
        let first = self.day_index.partition_point(|at| at.day < days.start);

        self.day_index[first..]
            .iter()
            .take_while(move |at| at.day < days.end)
            .map(|at| self.read(|| self.day_record(at.offset)))
    }

    /// The header of the frame at `offset` of `days`.
    pub(crate) fn day_header(&self, offset: u64) -> Result<DayHeader, LogError> {
        let mut header = [0; DAY_HEADER_LEN];
        read_at(&self.days, DAYS, offset, &mut header)?;

        DayHeader::decode(&header).map_err(|what| LogError::damaged(DAYS, offset, what))
    }

    /// The bytes after the header of the frame at `offset` of `days`.
    pub(crate) fn day_body(&self, offset: u64, header: &DayHeader) -> Result<Vec<u8>, LogError> {
        let start = offset + DAY_HEADER_LEN as u64;
        let range = within(DAYS, start..start + header.body_len(), self.marks.days_len)?;
        let len =
            len_of(&range).ok_or_else(|| LogError::damaged(DAYS, offset, "frame too long"))?;
        let mut bytes = vec![0; len];
        read_at(&self.days, DAYS, start, &mut bytes)?;

        Ok(bytes)
    }

    /// Reads the frames of the day that starts at `offset`.
    pub(crate) fn day_record(&self, mut offset: u64) -> Result<DayRecord, LogError> {
        let mut header = self.day_header(offset)?;
        let mut record = DayRecord {
            day: header.day,
            last_height: header.last_height,
            rows: Vec::new(),
            miners: Vec::new(),
        };

        loop {
            let damaged = |what| LogError::damaged(DAYS, offset, what);
            if header.day != record.day {
                return Err(damaged("a day without its last frame"));
            }
            let body = self.day_body(offset, &header)?;
            match header.kind {
                DayKind::Rows => record.rows.extend(header.rows(&body).map_err(damaged)?),
                DayKind::Miners => record.miners.extend(header.miners(&body).map_err(damaged)?),
            }
            if header.last {
                return Ok(record);
            }
            offset += DAY_HEADER_LEN as u64 + header.body_len();
            header = self.day_header(offset)?;
        }
    }

    /// Whether a day lists the address as a miner.
    #[must_use]
    pub fn is_miner(&self, addr_id: AddrId) -> bool {
        self.miners.contains(&addr_id)
    }

    /// The RAM the logs keep, in bytes: the day index and the miners. It is
    /// both the least they need and all they want, and grows with the
    /// chain. Reads add one frame at a time.
    #[must_use]
    pub fn ram_bytes(&self) -> u64 {
        let days = self.day_index.capacity() * size_of::<DayAt>();
        // A hash set slot and its control byte.
        let miners = self.miners.capacity() * (size_of::<AddrId>() + 1);

        (days + miners) as u64
    }
}

/// `range`, if it lies within a log of `len` bytes.
fn within(file: &str, range: Range<u64>, len: u64) -> Result<Range<u64>, LogError> {
    if range.start > range.end || range.end > len {
        return Err(LogError::damaged(file, range.start, "frame past the log"));
    }

    Ok(range)
}

fn len_of(range: &Range<u64>) -> Option<usize> {
    usize::try_from(range.end - range.start).ok()
}

fn read_at(file: &File, name: &str, offset: u64, bytes: &mut [u8]) -> Result<(), LogError> {
    file.read_exact_at(bytes, offset).map_err(|error| {
        if error.kind() == io::ErrorKind::UnexpectedEof {
            LogError::damaged(name, offset, "the file ends before it")
        } else {
            error.into()
        }
    })
}

pub(crate) fn record_offset(height: u32) -> u64 {
    u64::from(height) * RECORD_LEN as u64
}
