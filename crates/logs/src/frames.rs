//! The bytes of each record and frame.
//!
//! All integers are big-endian, except the row lengths in `links` and
//! `sources`, which are LEB128. Every checksum is a CRC32C, and covers the height or day as
//! well, so that bytes read from the wrong place do not pass.

use codec::checksum::crc32c;
use codec::error::CodecError;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksValue;
use codec::records::rollups::{Day, DayRollupValue};
use codec::records::sources::{Source, decode_row, encode_row};
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::{Decode, Encode};

/// The CRC32C of `parts`, as if they were one run of bytes.
pub(crate) fn checksum(parts: &[&[u8]]) -> u32 {
    parts.iter().fold(0, |crc, part| crc32c(crc, part))
}

/// Bytes of a block record.
pub(crate) const RECORD_LEN: usize = 76;

/// Rows of `links` and `sources` under one checksum.
pub(crate) const CHUNK_ROWS: usize = 64;

/// Bytes of one coin in a coins frame.
const COIN_LEN: usize = 56;

/// What `blocks.log` holds for one block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRecord {
    /// Raw 32-byte block hash.
    pub hash: [u8; 32],

    /// Unix timestamp from the block header.
    pub header_time: u32,

    /// The `bits` field of the block header.
    pub bits: u32,

    /// Next unallocated `addr_id` at the start of this block.
    pub first_addr_id: AddrId,

    /// Where the block's frame starts in `links`.
    pub(crate) links_offset: u64,

    /// Where the block's frame starts in `sources`.
    pub(crate) sources_offset: u64,

    /// Where the block's frame starts in the coin log.
    pub(crate) coins_offset: u64,

    /// Checksum of the hashes of the addresses first seen in the block.
    pub(crate) addr_checksum: u32,
}

impl BlockRecord {
    pub(crate) fn encode(&self, height: Height) -> [u8; RECORD_LEN] {
        let mut bytes = [0; RECORD_LEN];

        bytes[..32].copy_from_slice(&self.hash);
        bytes[32..36].copy_from_slice(&self.header_time.to_be_bytes());
        bytes[36..40].copy_from_slice(&self.bits.to_be_bytes());
        bytes[40..44].copy_from_slice(&self.first_addr_id.encode());
        bytes[44..52].copy_from_slice(&self.links_offset.to_be_bytes());
        bytes[52..60].copy_from_slice(&self.coins_offset.to_be_bytes());
        bytes[60..64].copy_from_slice(&self.addr_checksum.to_be_bytes());
        bytes[64..72].copy_from_slice(&self.sources_offset.to_be_bytes());
        let sum = checksum(&[&height.encode(), &bytes[..72]]);
        bytes[72..].copy_from_slice(&sum.to_be_bytes());

        bytes
    }

    pub(crate) fn decode(height: Height, bytes: &[u8; RECORD_LEN]) -> Result<Self, &'static str> {
        let body = checked(&[&height.encode()], bytes)?;
        let mut reader = Reader(body);

        Ok(Self {
            hash: reader.take()?,
            header_time: reader.u32()?,
            bits: reader.u32()?,
            first_addr_id: AddrId(reader.u32()?),
            links_offset: reader.u64()?,
            coins_offset: reader.u64()?,
            addr_checksum: reader.u32()?,
            sources_offset: reader.u64()?,
        })
    }
}

/// What one row of a frame of rows holds.
pub(crate) trait Row: Sized {
    fn to_row(&self) -> Vec<u8>;
    fn from_row(bytes: &[u8]) -> Result<Self, CodecError>;
}

impl Row for LinksValue {
    fn to_row(&self) -> Vec<u8> {
        self.encode()
    }

    fn from_row(bytes: &[u8]) -> Result<Self, CodecError> {
        Self::decode(bytes)
    }
}

impl Row for Vec<Source> {
    fn to_row(&self) -> Vec<u8> {
        encode_row(self)
    }

    fn from_row(bytes: &[u8]) -> Result<Self, CodecError> {
        decode_row(bytes)
    }
}

/// Bytes of the header of a frame of `txs` rows.
pub(crate) fn rows_header_len(txs: usize) -> usize {
    4 + 4 * txs.div_ceil(CHUNK_ROWS) + 4
}

/// The frame of a block's rows in `links` or `sources`: the number of rows, where each chunk of
/// [`CHUNK_ROWS`] rows ends, the header's checksum, then the chunks, each
/// followed by its checksum. `None` if it would not fit in 4 GB.
pub(crate) fn encode_rows<R: Row>(height: Height, rows: &[R]) -> Option<Vec<u8>> {
    let header_len = rows_header_len(rows.len());
    let mut chunks = Vec::new();
    let mut ends = Vec::with_capacity(rows.len().div_ceil(CHUNK_ROWS));

    for (index, chunk) in (0u32..).zip(rows.chunks(CHUNK_ROWS)) {
        let start = chunks.len();
        for row in chunk {
            let value = row.to_row();
            write_varint(value.len(), &mut chunks);
            chunks.extend_from_slice(&value);
        }
        let sum = checksum(&[&height.encode(), &index.to_be_bytes(), &chunks[start..]]);
        chunks.extend_from_slice(&sum.to_be_bytes());
        ends.push(u32::try_from(header_len + chunks.len()).ok()?);
    }

    let mut frame = Vec::with_capacity(header_len + chunks.len());
    frame.extend_from_slice(&u32::try_from(rows.len()).ok()?.to_be_bytes());
    for end in ends {
        frame.extend_from_slice(&end.to_be_bytes());
    }
    let sum = checksum(&[&height.encode(), &frame]);
    frame.extend_from_slice(&sum.to_be_bytes());
    frame.append(&mut chunks);

    Some(frame)
}

/// The header of a frame of rows.
pub(crate) struct RowsHeader {
    /// Number of rows.
    pub(crate) txs: usize,

    /// Where each chunk ends, from the start of the frame.
    ends: Vec<usize>,
}

impl RowsHeader {
    /// Reads the header, the first [`rows_header_len`] bytes of a frame of
    /// `frame_len` bytes.
    pub(crate) fn decode(
        height: Height,
        header: &[u8],
        frame_len: usize,
    ) -> Result<Self, &'static str> {
        let mut reader = Reader(checked(&[&height.encode()], header)?);
        let txs = reader.u32()? as usize;
        if rows_header_len(txs) != header.len() {
            return Err("wrong row count");
        }

        let mut ends = Vec::with_capacity(txs.div_ceil(CHUNK_ROWS));
        let mut last = header.len();
        for _ in 0..txs.div_ceil(CHUNK_ROWS) {
            let end = reader.u32()? as usize;
            if end <= last {
                return Err("chunk ends out of order");
            }
            ends.push(end);
            last = end;
        }
        if last != frame_len {
            return Err("frame length differs from its chunks");
        }

        Ok(Self { txs, ends })
    }

    /// Number of chunks.
    pub(crate) fn chunks(&self) -> usize {
        self.ends.len()
    }

    /// Where chunk `index` starts and ends, from the start of the frame.
    pub(crate) fn chunk(&self, index: usize) -> std::ops::Range<usize> {
        let start = index
            .checked_sub(1)
            .map_or(rows_header_len(self.txs), |before| self.ends[before]);

        start..self.ends[index]
    }

    /// Reads the rows of chunk `index` from its bytes.
    pub(crate) fn rows<R: Row>(
        &self,
        height: Height,
        index: usize,
        chunk: &[u8],
    ) -> Result<Vec<R>, &'static str> {
        let count = CHUNK_ROWS.min(self.txs - index * CHUNK_ROWS);
        let seed = u32::try_from(index).map_err(|_| "too many chunks")?;
        let mut body = checked(&[&height.encode(), &seed.to_be_bytes()], chunk)?;

        let mut rows = Vec::with_capacity(count);
        for _ in 0..count {
            let (len, rest) = read_varint(body).ok_or("bad row length")?;
            let (value, rest) = rest.split_at_checked(len).ok_or("row past its chunk")?;
            rows.push(R::from_row(value).map_err(|_| "bad row")?);
            body = rest;
        }
        if !body.is_empty() {
            return Err("bytes after the last row");
        }

        Ok(rows)
    }
}

/// The coins a block created and spent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coins {
    /// The coins the block added to the UTXO map.
    pub created: Vec<(UtxoKey, UtxoValue)>,

    /// The coins it spent.
    pub spent: Vec<(UtxoKey, UtxoValue)>,
}

/// The coins frame of a block: both counts, the created coins, the spent
/// ones, then the checksum. `None` if a count does not fit in a u32.
pub(crate) fn encode_coins(
    height: Height,
    created: &[(UtxoKey, UtxoValue)],
    spent: &[(UtxoKey, UtxoValue)],
) -> Option<Vec<u8>> {
    let mut frame = Vec::with_capacity(12 + COIN_LEN * (created.len() + spent.len()));

    frame.extend_from_slice(&u32::try_from(created.len()).ok()?.to_be_bytes());
    frame.extend_from_slice(&u32::try_from(spent.len()).ok()?.to_be_bytes());
    for (key, value) in created.iter().chain(spent) {
        frame.extend_from_slice(&key.encode());
        frame.extend_from_slice(&value.encode());
    }
    let sum = checksum(&[&height.encode(), &frame]);
    frame.extend_from_slice(&sum.to_be_bytes());

    Some(frame)
}

pub(crate) fn decode_coins(height: Height, frame: &[u8]) -> Result<Coins, &'static str> {
    let mut reader = Reader(checked(&[&height.encode()], frame)?);
    let created = reader.u32()? as usize;
    let spent = reader.u32()? as usize;

    let (coins, rest) = reader.0.as_chunks::<COIN_LEN>();
    if !rest.is_empty() || Some(coins.len()) != created.checked_add(spent) {
        return Err("wrong coin count");
    }
    let decode = |coin: &[u8; COIN_LEN]| {
        Ok((
            UtxoKey::decode(&coin[..36]).map_err(|_| "bad coin")?,
            UtxoValue::decode(&coin[36..]).map_err(|_| "bad coin")?,
        ))
    };

    Ok(Coins {
        created: coins[..created]
            .iter()
            .map(decode)
            .collect::<Result<_, &str>>()?,
        spent: coins[created..]
            .iter()
            .map(decode)
            .collect::<Result<_, &str>>()?,
    })
}

/// Bytes of the header of a frame of `days`.
pub(crate) const DAY_HEADER_LEN: usize = 18;

/// Bytes of one row of a day's counts.
const DAY_ROW_LEN: usize = 12;

/// What `days.log` holds for one finished day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayRecord {
    /// The day.
    pub day: Day,

    /// Its last block.
    pub last_height: Height,

    /// The activity of each address on the day, by `addr_id`.
    pub rows: Vec<(AddrId, DayRollupValue)>,

    /// The addresses a coinbase paid on the day, by `addr_id`.
    pub miners: Vec<AddrId>,
}

/// What a frame of `days` holds. A day is one or more frames, so that one
/// with much to say, such as the links between addresses (issue #25), is
/// not one huge frame. New kinds can be added without moving these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DayKind {
    /// Rows of the counts.
    Rows = 1,

    /// The miners.
    Miners = 2,

    /// Links between addresses, a part of the day's.
    Edges = 3,

    /// The transactions with too many links to count.
    Big = 4,
}

/// Bytes of a link: from, to, count.
const EDGE_LEN: usize = 12;

/// Bytes of a big transaction: height, tx.
const BIG_LEN: usize = 8;

/// A part of the links between addresses of a day. A day has any number of
/// them, so that none has to be held whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DayLinks {
    /// Links as (from, to, the day's transactions that made it), by (from,
    /// to). Each part goes on where the one before stopped.
    Edges(Vec<(AddrId, AddrId, u32)>),

    /// Transactions with too many links to count, as (height, tx). Their
    /// links are worked out from their rows.
    Big(Vec<(Height, TxIndex)>),
}

/// The frame of a part of a day's links, never the day's last.
pub(crate) fn encode_day_links(day: Day, last_height: Height, links: &DayLinks) -> Option<Vec<u8>> {
    let (kind, body) = match links {
        DayLinks::Edges(edges) => {
            let mut body = Vec::with_capacity(edges.len() * EDGE_LEN);
            for &(from, to, count) in edges {
                body.extend_from_slice(&from.encode());
                body.extend_from_slice(&to.encode());
                body.extend_from_slice(&count.to_be_bytes());
            }
            (DayKind::Edges, body)
        }
        DayLinks::Big(big) => {
            let mut body = Vec::with_capacity(big.len() * BIG_LEN);
            for &(height, tx) in big {
                body.extend_from_slice(&height.encode());
                body.extend_from_slice(&tx.0.to_be_bytes());
            }
            (DayKind::Big, body)
        }
    };

    day_frame(day, last_height, kind, false, &body)
}

/// The fixed start of a frame of `days`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DayHeader {
    pub(crate) day: Day,
    pub(crate) last_height: Height,
    pub(crate) kind: DayKind,

    /// Whether this frame ends its day, which is then complete.
    pub(crate) last: bool,

    /// Bytes of the body, without its checksum.
    len: u32,
}

impl DayHeader {
    pub(crate) fn decode(bytes: &[u8; DAY_HEADER_LEN]) -> Result<Self, &'static str> {
        let mut reader = Reader(checked(&[], bytes)?);
        let day = Day(reader.u32()?);
        let last_height = Height(reader.u32()?);
        let [kind, last] = reader.take()?;

        Ok(Self {
            day,
            last_height,
            kind: match kind {
                1 => DayKind::Rows,
                2 => DayKind::Miners,
                3 => DayKind::Edges,
                4 => DayKind::Big,
                _ => return Err("a frame of an unknown kind"),
            },
            last: last != 0,
            len: reader.u32()?,
        })
    }

    /// Bytes of the body and its checksum, after the header.
    pub(crate) fn body_len(&self) -> u64 {
        u64::from(self.len) + 4
    }

    /// The body, from the bytes after the header.
    fn body<'a>(&self, bytes: &'a [u8]) -> Result<&'a [u8], &'static str> {
        checked(&[&self.day.0.to_be_bytes(), &[self.kind as u8]], bytes)
    }

    pub(crate) fn rows(&self, bytes: &[u8]) -> Result<Vec<(AddrId, DayRollupValue)>, &'static str> {
        let (rows, rest) = self.body(bytes)?.as_chunks::<DAY_ROW_LEN>();
        if !rest.is_empty() {
            return Err("half a row");
        }

        rows.iter()
            .map(|row| {
                Ok((
                    AddrId::decode(&row[..4]).map_err(|_| "bad row")?,
                    DayRollupValue::decode(&row[4..]).map_err(|_| "bad row")?,
                ))
            })
            .collect()
    }

    /// The links of a frame of either kind.
    pub(crate) fn links(&self, bytes: &[u8]) -> Result<DayLinks, &'static str> {
        let word = |bytes: &[u8]| {
            let mut word = [0; 4];
            word.copy_from_slice(bytes);
            u32::from_be_bytes(word)
        };
        let body = self.body(bytes)?;

        match self.kind {
            DayKind::Edges => {
                let (edges, rest) = body.as_chunks::<EDGE_LEN>();
                if !rest.is_empty() {
                    return Err("half a link");
                }
                Ok(DayLinks::Edges(
                    edges
                        .iter()
                        .map(|edge| {
                            (
                                AddrId(word(&edge[..4])),
                                AddrId(word(&edge[4..8])),
                                word(&edge[8..]),
                            )
                        })
                        .collect(),
                ))
            }
            DayKind::Big => {
                let (big, rest) = body.as_chunks::<BIG_LEN>();
                if !rest.is_empty() {
                    return Err("half a big transaction");
                }
                Ok(DayLinks::Big(
                    big.iter()
                        .map(|tx| (Height(word(&tx[..4])), TxIndex(word(&tx[4..]))))
                        .collect(),
                ))
            }
            DayKind::Rows | DayKind::Miners => Err("not a frame of links"),
        }
    }

    pub(crate) fn miners(&self, bytes: &[u8]) -> Result<Vec<AddrId>, &'static str> {
        let (miners, rest) = self.body(bytes)?.as_chunks::<4>();
        if !rest.is_empty() {
            return Err("half a miner");
        }

        Ok(miners
            .iter()
            .map(|id| AddrId(u32::from_be_bytes(*id)))
            .collect())
    }
}

/// One frame of `days`: a header of the day, its last block, the kind,
/// whether it ends the day, the length of the body and a checksum, then the
/// body and its checksum. `None` if the body does not fit in 4 GB.
fn day_frame(
    day: Day,
    last_height: Height,
    kind: DayKind,
    last: bool,
    body: &[u8],
) -> Option<Vec<u8>> {
    let day = day.0.to_be_bytes();
    let mut bytes = Vec::with_capacity(DAY_HEADER_LEN + body.len() + 4);
    bytes.extend_from_slice(&day);
    bytes.extend_from_slice(&last_height.encode());
    bytes.extend_from_slice(&[kind as u8, u8::from(last)]);
    bytes.extend_from_slice(&u32::try_from(body.len()).ok()?.to_be_bytes());
    let sum = checksum(&[&bytes]);
    bytes.extend_from_slice(&sum.to_be_bytes());

    bytes.extend_from_slice(body);
    let sum = checksum(&[&day, &[kind as u8], body]);
    bytes.extend_from_slice(&sum.to_be_bytes());

    Some(bytes)
}

/// The frames of a day: its counts, then its miners, which end it.
pub(crate) fn encode_day(record: &DayRecord) -> Option<Vec<u8>> {
    let mut rows = Vec::with_capacity(record.rows.len() * DAY_ROW_LEN);
    for (addr_id, value) in &record.rows {
        rows.extend_from_slice(&addr_id.encode());
        rows.extend_from_slice(&value.encode());
    }
    let miners: Vec<u8> = record.miners.iter().flat_map(Encode::encode).collect();

    let frame =
        |kind, last, body: &[u8]| day_frame(record.day, record.last_height, kind, last, body);
    let mut bytes = frame(DayKind::Rows, false, &rows)?;
    bytes.append(&mut frame(DayKind::Miners, true, &miners)?);

    Some(bytes)
}

/// What one part of the engine keeps in the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// Which part it is. Each has one section.
    pub part: u8,

    /// The first block the part may still have to replay. The coin log
    /// keeps the blocks from here on.
    pub replay_from: u32,

    /// The first `addr_id` the part has not stored itself, or `None` if it
    /// needs no address log. The address log keeps the ids from here on.
    pub keep_id: Option<u32>,

    /// The part's own bytes: its files, their sizes and checksums.
    pub bytes: Vec<u8>,
}

/// How far each log is good.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Marks {
    /// Number of blocks.
    pub(crate) blocks: u32,

    /// Bytes of `links`.
    pub(crate) links_len: u64,

    /// Bytes of `sources`.
    pub(crate) sources_len: u64,

    /// Bytes of the coin log, deleted ones included.
    pub(crate) coins_len: u64,

    /// Number of address hashes, which is the next `addr_id`.
    pub(crate) addresses: u32,

    /// Bytes of `days`.
    pub(crate) days_len: u64,
}

/// The `list` file.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct List {
    pub(crate) marks: Marks,

    /// How many times the logs have been cut. A reader that sees it move
    /// throws away what it read.
    pub(crate) cuts: u64,

    /// Where the coin log starts: what is before has been deleted.
    pub(crate) coins_start: u64,

    /// The first `addr_id` the address log holds.
    pub(crate) addrs_start: u32,

    pub(crate) sections: Vec<Section>,
}

const LIST_MAGIC: &[u8; 8] = b"SATOLIST";
const LIST_FORMAT: u32 = 3;

/// Bytes of the list up to the end of its cut counter: magic, format, cuts.
pub(crate) const LIST_HEAD_LEN: usize = 20;

impl List {
    /// The cut counter in the first bytes of a list, or `None` if they are
    /// not those of one.
    pub(crate) fn cuts_in(head: &[u8; LIST_HEAD_LEN]) -> Option<u64> {
        let mut reader = Reader(head);
        if &reader.take().ok()? != LIST_MAGIC || reader.u32().ok()? != LIST_FORMAT {
            return None;
        }

        reader.u64().ok()
    }

    pub(crate) fn encode(&self) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(LIST_MAGIC);
        bytes.extend_from_slice(&LIST_FORMAT.to_be_bytes());
        bytes.extend_from_slice(&self.cuts.to_be_bytes());
        bytes.extend_from_slice(&self.marks.blocks.to_be_bytes());
        bytes.extend_from_slice(&self.marks.links_len.to_be_bytes());
        bytes.extend_from_slice(&self.coins_start.to_be_bytes());
        bytes.extend_from_slice(&self.marks.coins_len.to_be_bytes());
        bytes.extend_from_slice(&self.addrs_start.to_be_bytes());
        bytes.extend_from_slice(&self.marks.addresses.to_be_bytes());
        bytes.extend_from_slice(&self.marks.days_len.to_be_bytes());
        bytes.extend_from_slice(&self.marks.sources_len.to_be_bytes());
        bytes.extend_from_slice(&u32::try_from(self.sections.len()).ok()?.to_be_bytes());
        for section in &self.sections {
            bytes.push(section.part);
            bytes.extend_from_slice(&section.replay_from.to_be_bytes());
            bytes.push(u8::from(section.keep_id.is_some()));
            bytes.extend_from_slice(&section.keep_id.unwrap_or(0).to_be_bytes());
            bytes.extend_from_slice(&u32::try_from(section.bytes.len()).ok()?.to_be_bytes());
            bytes.extend_from_slice(&section.bytes);
        }
        let sum = checksum(&[&bytes]);
        bytes.extend_from_slice(&sum.to_be_bytes());

        Some(bytes)
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        let mut reader = Reader(checked(&[], bytes)?);
        if &reader.take()? != LIST_MAGIC {
            return Err("not a list");
        }
        if reader.u32()? != LIST_FORMAT {
            return Err("a list of another format");
        }

        let cuts = reader.u64()?;
        let blocks = reader.u32()?;
        let links_len = reader.u64()?;
        let coins_start = reader.u64()?;
        let coins_len = reader.u64()?;
        let addrs_start = reader.u32()?;
        let addresses = reader.u32()?;
        let days_len = reader.u64()?;
        let sources_len = reader.u64()?;
        let sections = (0..reader.u32()?)
            .map(|_| {
                let [part] = reader.take()?;
                let replay_from = reader.u32()?;
                let keep_id = match (reader.take()?, reader.u32()?) {
                    ([0], 0) => None,
                    ([1], id) => Some(id),
                    _ => return Err("a section with a bad address"),
                };
                let len = reader.u32()? as usize;
                let (bytes, rest) = reader.0.split_at_checked(len).ok_or("too short")?;
                reader.0 = rest;

                Ok(Section {
                    part,
                    replay_from,
                    keep_id,
                    bytes: bytes.to_vec(),
                })
            })
            .collect::<Result<_, &str>>()?;
        if !reader.0.is_empty() {
            return Err("bytes after the last section");
        }

        Ok(Self {
            marks: Marks {
                blocks,
                links_len,
                sources_len,
                coins_len,
                addresses,
                days_len,
            },
            cuts,
            coins_start,
            addrs_start,
            sections,
        })
    }
}

/// The bytes before the checksum that ends `bytes`, if it matches them
/// after `seed`.
fn checked<'a>(seed: &[&[u8]], bytes: &'a [u8]) -> Result<&'a [u8], &'static str> {
    let (body, sum) = bytes.split_last_chunk::<4>().ok_or("too short")?;
    let mut parts = seed.to_vec();
    parts.push(body);

    if checksum(&parts) == u32::from_be_bytes(*sum) {
        Ok(body)
    } else {
        Err("checksum mismatch")
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], &'static str> {
        let (head, rest) = self.0.split_first_chunk::<N>().ok_or("too short")?;
        self.0 = rest;
        Ok(*head)
    }

    fn u32(&mut self) -> Result<u32, &'static str> {
        self.take().map(u32::from_be_bytes)
    }

    fn u64(&mut self) -> Result<u64, &'static str> {
        self.take().map(u64::from_be_bytes)
    }
}

fn write_varint(mut value: usize, bytes: &mut Vec<u8>) {
    while value >= 0x80 {
        bytes.push(value.to_le_bytes()[0] | 0x80);
        value >>= 7;
    }
    bytes.push(value.to_le_bytes()[0]);
}

fn read_varint(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let mut value = 0;

    // Five bytes hold any row of a frame, which is under 4 GB.
    for (index, &byte) in bytes.iter().take(5).enumerate() {
        value |= usize::from(byte & 0x7f) << (7 * index);
        if byte < 0x80 {
            return Some((value, &bytes[index + 1..]));
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_lengths_round_trip() {
        for value in [0, 1, 127, 128, 300, 16_383, 16_384, 5_000_000] {
            let mut bytes = Vec::new();
            write_varint(value, &mut bytes);
            assert_eq!(read_varint(&bytes), Some((value, &[][..])), "{value}");
        }
        assert_eq!(read_varint(&[0x80]), None);
    }
}
