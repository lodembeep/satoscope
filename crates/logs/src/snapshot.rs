//! Reading the logs.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksValue;
use codec::records::rollups::{Day, RollupMark};
use codec::records::sources::Source;
use os::FileExt;

use crate::LogError;
use crate::frames::{
    BlockRecord, CHUNK_ROWS, Coins, DAY_HEADER_LEN, DayHeader, DayKind, DayLinks, DayRecord,
    LIST_HEAD_LEN, List, Marks, RECORD_LEN, Row, RowsHeader, Section, checksum, decode_coins,
    rows_header_len,
};
use crate::segments::Segments;

pub(crate) const BLOCKS: &str = "blocks.log";
pub(crate) const LINKS: &str = "links.log";
pub(crate) const SOURCES: &str = "sources.log";
pub(crate) const DAYS: &str = "days.log";
pub(crate) const LIST: &str = "list";
pub(crate) const ADDRS: &str = "addrs";
pub(crate) const COINS: &str = "coins";

/// Size at which the address and coin logs start a new file.
pub(crate) const SEGMENT_BYTES: u64 = 256 << 20;

/// How much of a block's `links` frame is read at first for one of its rows.
/// The header takes 4 bytes for 64 transactions.
const FRAME_START: usize = 4096;

/// How often a reader starts over when the list changes while it opens.
const OPEN_TRIES: u32 = 16;

/// Bytes of an address hash.
pub(crate) const HASH_LEN: u64 = 32;

/// One of the two logs with a row per transaction.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RowLog {
    Links,
    Sources,
}

impl RowLog {
    fn name(self) -> &'static str {
        match self {
            Self::Links => LINKS,
            Self::Sources => SOURCES,
        }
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
/// A snapshot takes no lock and never waits. It holds what was committed
/// when it was taken, and stays as it is while the writer goes on, until a
/// reorg cuts the logs: from then on every read returns
/// [`LogError::Reorged`].
///
/// It holds its files open. One the writer deletes stays readable, and its
/// disk space is not freed, for as long as the snapshot lives: do not keep
/// one for longer than an answer takes.
///
/// The writer's process takes one with [`crate::Logs::snapshot`], any other
/// with [`Snapshot::open`].
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub(crate) blocks: Arc<File>,
    pub(crate) links: Arc<File>,
    pub(crate) sources: Arc<File>,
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

    /// The cut counter of the list this was taken from.
    pub(crate) cuts: u64,

    /// The list, to see whether the logs were cut since. The writer's own
    /// view has none.
    pub(crate) watch: Option<Arc<Path>>,

    /// The bytes of that list, to see whether there is a newer one.
    pub(crate) listed: Option<Arc<[u8]>>,
}

impl Snapshot {
    /// Opens the logs of `dir` for reading, as last committed. It creates,
    /// cuts and deletes nothing, and works while a writer, in any process,
    /// goes on.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::ListChanged`] if the writer kept changing the
    /// list while the files were opened, and the errors of
    /// [`crate::Logs::open`] for logs that are missing or damaged.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, LogError> {
        Self::open_with(dir.as_ref(), SEGMENT_BYTES)
    }

    pub(crate) fn open_with(dir: &Path, segment_bytes: u64) -> Result<Self, LogError> {
        let path: Arc<Path> = dir.join(LIST).into();

        for _ in 0..OPEN_TRIES {
            let bytes = list_bytes(dir, segment_bytes)?;
            let loaded = decode_list(&bytes).and_then(|list| load(dir, segment_bytes, list, false));
            match loaded {
                // A cut while the files were being opened starts over.
                Ok(mut snapshot) => {
                    if cuts_now(&path)? == snapshot.cuts {
                        snapshot.watch = Some(path);
                        snapshot.listed = Some(bytes.into());
                        return Ok(snapshot);
                    }
                }
                // A file that is gone or short is an error only if the list
                // still says it is there.
                Err(error) => {
                    if read_list(&path)? == bytes {
                        return Err(error);
                    }
                }
            }
        }

        Err(LogError::ListChanged)
    }

    /// Whether nothing was committed since this was taken. It only reads the
    /// list. The writer's own view says it is.
    ///
    /// # Errors
    ///
    /// Returns an error if the list cannot be read.
    pub fn is_latest(&self) -> Result<bool, LogError> {
        match (&self.watch, &self.listed) {
            (Some(path), Some(listed)) => Ok(*read_list(path)? == **listed),
            _ => Ok(true),
        }
    }

    /// Looks whether the logs were cut since this was taken, for an answer
    /// put together from several reads. Call it last: [`Snapshot::blocks`],
    /// [`Snapshot::addresses`], [`Snapshot::sections`],
    /// [`Snapshot::rollup_mark`] and [`Snapshot::is_miner`] answer from
    /// memory and never say so themselves.
    ///
    /// # Errors
    ///
    /// Returns [`LogError::Reorged`] if they were, and an error if the list
    /// cannot be read.
    pub fn check(&self) -> Result<(), LogError> {
        self.read(|| Ok(()))
    }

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
    /// before it ended. The new list is renamed in before the writer changes
    /// a byte, and it is looked at after the bytes are read, so bytes of a
    /// new branch, or a file cut short, are never returned as they are.
    pub(crate) fn read<T>(
        &self,
        read: impl FnOnce() -> Result<T, LogError>,
    ) -> Result<T, LogError> {
        let result = read();

        if let Some(list) = &self.watch
            && cuts_now(list)? != self.cuts
        {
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
        // The last block has none after it.
        let Some(after) = self.marks.blocks.checked_sub(1) else {
            return Ok(None);
        };
        if height.0 >= after {
            return Ok(self.record(height)?.map(|record| (record, None)));
        }
        let mut both = [[0; RECORD_LEN]; 2];
        let offset = record_offset(height.0);
        read_at(&self.blocks, BLOCKS, offset, both.as_flattened_mut())?;
        let decode = |height: u32, bytes| {
            BlockRecord::decode(Height(height), bytes)
                .map_err(|what| LogError::damaged(BLOCKS, record_offset(height), what))
        };

        Ok(Some((
            decode(height.0, &both[0])?,
            Some(decode(height.0 + 1, &both[1])?),
        )))
    }

    /// Where the frame of the block at `height` in `log` is.
    fn row_frame(&self, log: RowLog, height: Height) -> Result<Option<Range<u64>>, LogError> {
        let Some((record, next)) = self.records(height)? else {
            return Ok(None);
        };
        let start = |record: BlockRecord| match log {
            RowLog::Links => record.links_offset,
            RowLog::Sources => record.sources_offset,
        };
        let len = match log {
            RowLog::Links => self.marks.links_len,
            RowLog::Sources => self.marks.sources_len,
        };
        let end = next.map_or(len, start);

        within(log.name(), start(record)..end, len).map(Some)
    }

    fn row_file(&self, log: RowLog) -> &File {
        match log {
            RowLog::Links => &self.links,
            RowLog::Sources => &self.sources,
        }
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
        self.read(|| self.row(RowLog::Links, height, tx.0 as usize))
    }

    /// What `keep` makes of the `links` row of each of `txs`, in their order,
    /// or `None` for one that is not there. One row is held at a time.
    ///
    /// It looks for a reorg once, after the last read, where
    /// [`Snapshot::links`] does for every row. So `keep` may be given bytes
    /// of another branch: what it noted elsewhere is worth nothing if this
    /// returns an error.
    ///
    /// # Errors
    ///
    /// As [`Snapshot::links`].
    pub fn links_each<T>(
        &self,
        txs: impl IntoIterator<Item = (Height, TxIndex)>,
        keep: impl FnMut(LinksValue) -> T,
    ) -> Result<Vec<Option<T>>, LogError> {
        self.row_each(RowLog::Links, txs, keep)
    }

    /// The coins one transaction spends, in `vin` order, or `None` if there
    /// is no such transaction. A coinbase spends none.
    ///
    /// # Errors
    ///
    /// As [`Snapshot::links`].
    pub fn sources(&self, height: Height, tx: TxIndex) -> Result<Option<Vec<Source>>, LogError> {
        self.read(|| self.row(RowLog::Sources, height, tx.0 as usize))
    }

    /// [`Snapshot::links_each`] for the rows of [`Snapshot::sources`].
    ///
    /// # Errors
    ///
    /// As [`Snapshot::links`].
    pub fn sources_each<T>(
        &self,
        txs: impl IntoIterator<Item = (Height, TxIndex)>,
        keep: impl FnMut(Vec<Source>) -> T,
    ) -> Result<Vec<Option<T>>, LogError> {
        self.row_each(RowLog::Sources, txs, keep)
    }

    fn row_each<R: Row, T>(
        &self,
        log: RowLog,
        txs: impl IntoIterator<Item = (Height, TxIndex)>,
        mut keep: impl FnMut(R) -> T,
    ) -> Result<Vec<Option<T>>, LogError> {
        self.read(|| {
            txs.into_iter()
                .map(|(height, tx)| Ok(self.row(log, height, tx.0 as usize)?.map(&mut keep)))
                .collect()
        })
    }

    fn row<R: Row>(&self, log: RowLog, height: Height, tx: usize) -> Result<Option<R>, LogError> {
        let Some(frame) = self.row_frame(log, height)? else {
            return Ok(None);
        };
        let damaged = |what| LogError::damaged(log.name(), frame.start, what);
        let frame_len = len_of(&frame).ok_or(damaged("frame too long"))?;
        let file = self.row_file(log);

        // The header, and in a small block the chunk too, in one read.
        let mut start = vec![0; frame_len.min(FRAME_START)];
        read_at(file, log.name(), frame.start, &mut start)?;
        let count = start.first_chunk().ok_or(damaged("frame too short"))?;
        let header_len = rows_header_len(u32::from_be_bytes(*count) as usize);
        if header_len > frame_len {
            return Err(damaged("header past the frame"));
        }
        if header_len > start.len() {
            start.resize(header_len, 0);
            read_at(file, log.name(), frame.start, &mut start)?;
        }
        let header =
            RowsHeader::decode(height, &start[..header_len], frame_len).map_err(damaged)?;

        if tx >= header.txs {
            return Ok(None);
        }
        let index = tx / CHUNK_ROWS;
        let range = header.chunk(index);
        let chunk = if let Some(chunk) = start.get(range.clone()) {
            Cow::Borrowed(chunk)
        } else {
            let mut chunk = vec![0; range.len()];
            let offset = frame.start + range.start as u64;
            read_at(file, log.name(), offset, &mut chunk)?;
            Cow::Owned(chunk)
        };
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
        self.read(|| self.rows(RowLog::Links, height))
    }

    /// The rows of [`Snapshot::sources`] of one block, or `None` above the
    /// last one.
    ///
    /// # Errors
    ///
    /// As [`Snapshot::links_block`].
    pub fn sources_block(&self, height: Height) -> Result<Option<Vec<Vec<Source>>>, LogError> {
        self.read(|| self.rows(RowLog::Sources, height))
    }

    pub(crate) fn rows<R: Row>(
        &self,
        log: RowLog,
        height: Height,
    ) -> Result<Option<Vec<R>>, LogError> {
        let Some(frame) = self.row_frame(log, height)? else {
            return Ok(None);
        };
        let damaged = |what| LogError::damaged(log.name(), frame.start, what);

        let mut bytes = vec![0; len_of(&frame).ok_or(damaged("frame too long"))?];
        read_at(self.row_file(log), log.name(), frame.start, &mut bytes)?;
        let count = bytes.first_chunk().ok_or(damaged("frame too short"))?;
        let header_len = rows_header_len(u32::from_be_bytes(*count) as usize);
        let header = bytes
            .get(..header_len)
            .ok_or(damaged("header past the frame"))?;
        let header = RowsHeader::decode(height, header, bytes.len()).map_err(damaged)?;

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

    /// The written day that holds block `height`, or `None` if the days do
    /// not reach it.
    #[must_use]
    pub fn day_of(&self, height: Height) -> Option<Day> {
        let at = self.day_index.partition_point(|at| at.last_height < height);

        self.day_index.get(at).map(|at| at.day)
    }

    /// The most bytes of the days written that are read at once: the counts
    /// and miners of a day, or one frame of its links. Only the headers of
    /// the frames are read.
    ///
    /// All of them are, at each call. A reader calls it at each open and
    /// refresh, so for the whole chain, keeping the answer is a later step.
    ///
    /// # Errors
    ///
    /// Returns an error if a read fails or a header is damaged, or after a
    /// reorg.
    pub fn largest_day(&self) -> Result<u64, LogError> {
        self.read(|| {
            let mut largest = 0;
            for at in self.day_index.iter() {
                let mut offset = at.offset;
                let mut bytes = 0;
                loop {
                    let header = self.day_header(offset)?;
                    match header.kind {
                        DayKind::Rows | DayKind::Miners => bytes += header.body_len(),
                        DayKind::Edges | DayKind::Big => largest = largest.max(header.body_len()),
                    }
                    if header.last {
                        break;
                    }
                    offset += DAY_HEADER_LEN as u64 + header.body_len();
                }
                largest = largest.max(bytes);
            }

            Ok(largest)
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
    ///
    /// A reader allows three times the bytes of a day's frames for reading
    /// it ([`Snapshot::largest_day`]): the bytes of a frame, the rows made of
    /// them and the record they are added to. That rests on the counts of a
    /// day being one frame. Spread over many, the record would be copied as
    /// it grew.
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
            match header.kind {
                DayKind::Rows => {
                    let body = self.day_body(offset, &header)?;
                    record.rows.extend(header.rows(&body).map_err(damaged)?);
                }
                DayKind::Miners => {
                    let body = self.day_body(offset, &header)?;
                    record.miners.extend(header.miners(&body).map_err(damaged)?);
                }
                // Read by [`Snapshot::day_links`], a part at a time.
                DayKind::Edges | DayKind::Big => {}
            }
            if header.last {
                return Ok(record);
            }
            offset += DAY_HEADER_LEN as u64 + header.body_len();
            header = self.day_header(offset)?;
        }
    }

    /// The links between addresses written for `day`, a part at a time,
    /// none if the day is not written. Each part is an error if it cannot be
    /// read or is damaged, or after a reorg, and then it is the last.
    ///
    /// A frame is held twice while it is read, as bytes and as links, and
    /// the one before is gone by then if the caller let it go. So the three
    /// times the largest frame a reader allows hold however many frames a
    /// day has.
    pub fn day_links(&self, day: Day) -> impl Iterator<Item = Result<DayLinks, LogError>> + '_ {
        let mut next = self
            .day_index
            .binary_search_by_key(&day, |at| at.day)
            .ok()
            .map(|index| self.day_index[index].offset);

        std::iter::from_fn(move || {
            loop {
                let offset = next.take()?;
                let part = self.read(|| {
                    let header = self.day_header(offset)?;
                    let damaged = |what| LogError::damaged(DAYS, offset, what);
                    if header.day != day {
                        return Err(damaged("a day without its last frame"));
                    }
                    let after = offset + DAY_HEADER_LEN as u64 + header.body_len();
                    let after = (!header.last).then_some(after);
                    let links = match header.kind {
                        DayKind::Edges | DayKind::Big => {
                            let body = self.day_body(offset, &header)?;
                            Some(header.links(&body).map_err(damaged)?)
                        }
                        DayKind::Rows | DayKind::Miners => None,
                    };
                    Ok((links, after))
                });
                match part {
                    Ok((links, after)) => {
                        next = after;
                        if let Some(links) = links {
                            return Some(Ok(links));
                        }
                    }
                    Err(error) => return Some(Err(error)),
                }
            }
        })
    }

    /// Whether a day lists the address as a miner.
    #[must_use]
    pub fn is_miner(&self, addr_id: AddrId) -> bool {
        self.miners.contains(&addr_id)
    }

    /// The RAM the logs keep, in bytes: the day index and the miners. It is
    /// both the least they need and all they want, and grows with the
    /// chain. It counts two copies, since what is committed keeps its own
    /// while the writer adds days. Reads add one frame at a time.
    #[must_use]
    pub fn ram_bytes(&self) -> u64 {
        let days = self.day_index.capacity() * size_of::<DayAt>();
        // A hash set slot and its control byte.
        let miners = self.miners.capacity() * (size_of::<AddrId>() + 1);

        2 * (days + miners) as u64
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

/// The bytes of a list that the writer may replace meanwhile.
fn read_list(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    os::open_replaced(path)?.read_to_end(&mut bytes)?;

    Ok(bytes)
}

/// The bytes of the list of `dir`.
pub(crate) fn list_bytes(dir: &Path, segment_bytes: u64) -> Result<Vec<u8>, LogError> {
    match read_list(&dir.join(LIST)) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if holds_nothing(dir, segment_bytes)? {
                Err(error.into())
            } else {
                Err(LogError::NoList(dir.to_path_buf()))
            }
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn decode_list(bytes: &[u8]) -> Result<List, LogError> {
    List::decode(bytes).map_err(|what| LogError::damaged(LIST, 0, what))
}

/// The cut counter of the list as it is now.
fn cuts_now(path: &Path) -> Result<u64, LogError> {
    let mut head = [0; LIST_HEAD_LEN];
    read_at(&os::open_replaced(path)?, LIST, 0, &mut head)?;

    List::cuts_in(&head).ok_or_else(|| LogError::damaged(LIST, 0, "not a list"))
}

pub(crate) fn holds_nothing(dir: &Path, segment_bytes: u64) -> Result<bool, LogError> {
    for name in [BLOCKS, LINKS, SOURCES, DAYS] {
        match fs::metadata(dir.join(name)) {
            Ok(metadata) if metadata.len() > 0 => return Ok(false),
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
    }

    for (name, unit) in [(ADDRS, HASH_LEN), (COINS, 1)] {
        if dir.join(name).try_exists()?
            && !Segments::open(dir, name, unit, segment_bytes, false)?.holds_nothing()?
        {
            return Ok(false);
        }
    }

    Ok(true)
}

/// Opens the files of `list` and checks the length of every log, the last
/// block and the last day, changing nothing.
pub(crate) fn load(
    dir: &Path,
    segment_bytes: u64,
    list: List,
    write: bool,
) -> Result<Snapshot, LogError> {
    let open = |name| {
        OpenOptions::new()
            .read(true)
            .write(write)
            .open(dir.join(name))
            .map(Arc::new)
    };
    let mut logs = Snapshot {
        blocks: open(BLOCKS)?,
        links: open(LINKS)?,
        sources: open(SOURCES)?,
        days: open(DAYS)?,
        addrs: Segments::open(dir, ADDRS, HASH_LEN, segment_bytes, write)?,
        coins: Segments::open(dir, COINS, 1, segment_bytes, write)?,
        marks: list.marks,
        coins_start: list.coins_start,
        addrs_start: list.addrs_start,
        sections: Arc::new(list.sections),
        day_index: Arc::default(),
        miners: Arc::default(),
        cuts: list.cuts,
        watch: None,
        listed: None,
    };

    check_lengths(&logs)?;
    check_window(
        &logs,
        logs.coins_start,
        logs.addrs_start,
        logs.marks,
        &logs.sections,
    )?
    .map_err(|(part, what)| LogError::Section { part, what })?;
    load_days(&mut logs)?;
    if let Some(last) = logs.marks.blocks.checked_sub(1).map(Height) {
        logs.rows::<LinksValue>(RowLog::Links, last)?;
        logs.rows::<Vec<Source>>(RowLog::Sources, last)?;
        // After a reorg of the full depth, what the last block added to
        // these two may have been deleted already.
        kept(logs.coin_frame(last))?;
        kept(logs.hashes(last))?;
    }

    Ok(logs)
}

/// Whether the coin and address logs, starting where given, still hold what
/// every section may replay, or which part's section asks for something
/// deleted, and what.
pub(crate) fn check_window(
    logs: &Snapshot,
    coins_start: u64,
    addrs_start: u32,
    marks: Marks,
    sections: &[Section],
) -> Result<Result<(), (u8, &'static str)>, LogError> {
    for section in sections {
        let replayed = section.replay_from < marks.blocks;
        if replayed
            && let Some(record) = logs.record(Height(section.replay_from))?
            && record.coins_offset < coins_start
        {
            return Ok(Err((section.part, "the coins it replays are deleted")));
        }
        if section
            .keep_id
            .is_some_and(|id| id < marks.addresses && id < addrs_start)
        {
            return Ok(Err((section.part, "the addresses it needs are deleted")));
        }
    }

    Ok(Ok(()))
}

fn kept<T>(read: Result<T, LogError>) -> Result<(), LogError> {
    match read {
        Ok(_) | Err(LogError::NotKept { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Fails unless every log holds what the list says.
fn check_lengths(head: &Snapshot) -> Result<(), LogError> {
    let marks = head.marks;

    for (name, file, expected) in [
        (BLOCKS, &head.blocks, record_offset(marks.blocks)),
        (LINKS, &head.links, marks.links_len),
        (SOURCES, &head.sources, marks.sources_len),
        (DAYS, &head.days, marks.days_len),
    ] {
        let actual = file.metadata()?.len();
        if actual < expected {
            return Err(LogError::TooShort {
                file: name.into(),
                expected,
                actual,
            });
        }
    }
    head.addrs.check(
        u64::from(head.addrs_start) * HASH_LEN,
        u64::from(marks.addresses) * HASH_LEN,
    )?;
    head.coins.check(head.coins_start, marks.coins_len)
}

/// Finds every day and reads its miners, then checks the last day whole.
fn load_days(head: &mut Snapshot) -> Result<(), LogError> {
    let mut index: Vec<DayAt> = Vec::new();
    let mut miners = HashSet::new();
    let mut offset = 0;
    // The day whose last frame is still to come.
    let mut open: Option<DayAt> = None;

    while offset < head.marks.days_len {
        let header = head.day_header(offset)?;
        let damaged = |what| LogError::damaged(DAYS, offset, what);
        let end = offset
            .checked_add(DAY_HEADER_LEN as u64 + header.body_len())
            .filter(|&end| end <= head.marks.days_len)
            .ok_or_else(|| damaged("frame past the log"))?;
        let day = *open.get_or_insert(DayAt {
            day: header.day,
            last_height: header.last_height,
            offset,
        });
        if (header.day, header.last_height) != (day.day, day.last_height) {
            return Err(damaged("a day without its last frame"));
        }
        if header.kind == DayKind::Miners {
            let body = head.day_body(offset, &header)?;
            miners.extend(header.miners(&body).map_err(damaged)?);
        }
        if header.last {
            if index.last().is_some_and(|last| day.day <= last.day) {
                return Err(damaged("days out of order"));
            }
            index.push(day);
            open = None;
        }
        offset = end;
    }
    if open.is_some() {
        return Err(LogError::damaged(
            DAYS,
            offset,
            "a day without its last frame",
        ));
    }
    if let Some(last) = index.last() {
        head.day_record(last.offset)?;
    }

    head.day_index = Arc::new(index);
    head.miners = Arc::new(miners);

    Ok(())
}
