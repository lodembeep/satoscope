//! One sorted file: written once, in key order, and never changed.
//!
//! ```text
//! header  magic, version u32, table kind u32
//! blocks  rows, then their CRC32C
//! filter  its bytes, then their CRC32C. Only in tables with a filter.
//! index   per block: first key, offset u64. Then the file's last key.
//! footer  rows u64, filter offset u64, index offset u64, CRC32C, magic
//! ```
//!
//! The checksum in the footer covers the header, the index and the three
//! numbers before it, so each byte of a file is under one checksum or is a
//! magic number.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{PoisonError, RwLock, TryLockError};

use codec::checksum::crc32c;

use crate::table::Table;
use crate::{Error, Options, filter};

const MAGIC: &[u8; 8] = b"SATOSORT";
const VERSION: u32 = 1;
const HEADER: usize = 16;
const CHECKSUM: usize = 4;
const FOOTER: usize = 8 + 8 + 8 + CHECKSUM + 8;

/// Room kept free under the file cap for what follows a finished block: one
/// more block with its index entry and checksum, the last key and footer.
const SLACK: u64 = 512;

/// What identifies a file: its number, length and the checksum of its
/// header and index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileMeta {
    pub(crate) id: u64,
    pub(crate) bytes: u64,
    pub(crate) checksum: u32,
}

pub(crate) fn path_of(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:016x}.sorted"))
}

fn header<T: Table>() -> [u8; HEADER] {
    let mut header = [0; HEADER];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&VERSION.to_be_bytes());
    header[12..].copy_from_slice(&T::KIND.to_be_bytes());
    header
}

/// Writes one file under a temporary name.
pub(crate) struct Writer<T: Table> {
    id: u64,
    options: Options,
    path: PathBuf,
    temporary: PathBuf,
    out: BufWriter<File>,
    offset: u64,
    rows: u64,
    index: Vec<u8>,
    block: T::Block,
    bytes: Vec<u8>,
    key_bytes: Vec<u8>,
    hashes: Vec<u64>,
    first: Option<T::Key>,
    last: Option<T::Key>,
}

impl<T: Table> Writer<T> {
    pub(crate) fn create(dir: &Path, id: u64, options: Options) -> Result<Self, Error> {
        let path = path_of(dir, id);
        let temporary = path.with_added_extension("tmp");
        // A name that is taken means two writers of one number.
        let file = File::create_new(&temporary).map_err(Error::io(&temporary))?;
        let mut out = BufWriter::new(file);
        out.write_all(&header::<T>())
            .map_err(Error::io(&temporary))?;

        Ok(Self {
            id,
            options,
            path,
            temporary,
            out,
            offset: HEADER as u64,
            rows: 0,
            index: Vec::new(),
            block: T::Block::default(),
            bytes: Vec::new(),
            key_bytes: Vec::new(),
            hashes: Vec::new(),
            first: None,
            last: None,
        })
    }

    /// Adds a row, and says whether the file is full.
    pub(crate) fn push(&mut self, key: T::Key, value: T::Value) -> Result<bool, Error> {
        if self.last.is_some_and(|last| key <= last) {
            return Err(Error::Unsorted);
        }
        self.first.get_or_insert(key);
        self.last = Some(key);
        self.rows += 1;
        if self.options.filter {
            self.key_bytes.clear();
            T::put_key(&key, &mut self.key_bytes);
            self.hashes.push(filter::hash(&self.key_bytes));
        }
        T::push(&mut self.block, key, value);

        if T::len(&self.block) < self.options.block_bytes {
            return Ok(false);
        }
        self.end_block()?;

        let filter = if self.options.filter {
            // Also the keys of one more block.
            filter::size(self.rows + self.options.block_bytes as u64 / T::ROW_BYTES)
        } else {
            0
        };
        let size =
            self.offset + filter + (self.index.len() + self.options.block_bytes) as u64 + SLACK;
        Ok(size >= self.options.file_bytes)
    }

    fn write(&mut self) -> Result<(), Error> {
        let sum = crc32c(0, &self.bytes);
        self.bytes.extend_from_slice(&sum.to_be_bytes());
        self.out
            .write_all(&self.bytes)
            .map_err(Error::io(&self.temporary))?;
        self.offset += self.bytes.len() as u64;
        Ok(())
    }

    fn end_block(&mut self) -> Result<(), Error> {
        let Some(first) = self.first.take() else {
            return Ok(());
        };
        T::put_key(&first, &mut self.index);
        self.index.extend_from_slice(&self.offset.to_be_bytes());

        self.bytes.clear();
        T::finish(&mut self.block, &mut self.bytes);
        self.write()
    }

    /// Writes the filter, index and footer, syncs and renames the file. A
    /// writer gets at least one row.
    pub(crate) fn finish(mut self) -> Result<FileMeta, Error> {
        self.end_block()?;
        if let Some(last) = self.last {
            T::put_key(&last, &mut self.index);
        }
        let filter_offset = self.offset;
        if self.options.filter {
            self.bytes = filter::build(&self.hashes);
            self.write()?;
        }

        let mut tail = std::mem::take(&mut self.index);
        let index_length = tail.len();
        tail.extend_from_slice(&self.rows.to_be_bytes());
        tail.extend_from_slice(&filter_offset.to_be_bytes());
        tail.extend_from_slice(&self.offset.to_be_bytes());
        debug_assert_eq!(tail.len(), index_length + 24);
        let sum = crc32c(crc32c(0, &header::<T>()), &tail);
        tail.extend_from_slice(&sum.to_be_bytes());
        tail.extend_from_slice(MAGIC);

        self.out
            .write_all(&tail)
            .map_err(Error::io(&self.temporary))?;
        let file = self
            .out
            .into_inner()
            .map_err(|error| Error::io(&self.temporary)(error.into_error()))?;
        file.sync_all().map_err(Error::io(&self.temporary))?;
        // A rename would replace a file of the same name without a word.
        if self.path.try_exists().map_err(Error::io(&self.path))? {
            return Err(Error::io(&self.path)(io::ErrorKind::AlreadyExists.into()));
        }
        fs::rename(&self.temporary, &self.path).map_err(Error::io(&self.path))?;

        Ok(FileMeta {
            id: self.id,
            bytes: self.offset + tail.len() as u64,
            checksum: sum,
        })
    }
}

/// First key and offset of each block.
type Index<T> = Vec<(<T as Table>::Key, u64)>;

/// An open file, with its index in memory, and its filter while it is loaded.
/// A replaced file that only readers hold may lose its index too, and then
/// no longer reads.
pub(crate) struct Reader<T: Table> {
    pub(crate) meta: FileMeta,
    path: PathBuf,
    file: File,
    /// First key and offset of each block, until the views cap takes it.
    index: RwLock<Option<Index<T>>>,
    index_bytes: u64,
    blocks: usize,
    first: T::Key,
    filter_offset: u64,
    index_offset: u64,
    rows: u64,
    pub(crate) last: T::Key,
    filter: RwLock<Option<Vec<u8>>>,
}

impl<T: Table> Reader<T> {
    pub(crate) fn open(dir: &Path, meta: FileMeta) -> Result<Self, Error> {
        Self::open_within(dir, meta, u64::MAX)
    }

    /// [`Reader::open`], refusing with [`Error::Share`] a block index of
    /// more than `room` bytes before memory is taken for it.
    pub(crate) fn open_within(dir: &Path, meta: FileMeta, room: u64) -> Result<Self, Error> {
        let path = path_of(dir, meta.id);
        let damaged = |what| Error::Damaged {
            path: path.clone(),
            what,
        };
        let file = File::open(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                Error::Gone(path.clone())
            } else {
                Error::io(&path)(error)
            }
        })?;
        let length = file.metadata().map_err(Error::io(&path))?.len();
        if length != meta.bytes || length < (HEADER + FOOTER) as u64 {
            return Err(damaged("wrong length"));
        }

        let mut start = [0; HEADER];
        file.read_exact_at(&mut start, 0)
            .map_err(Error::io(&path))?;
        if start != header::<T>() {
            return Err(damaged("wrong header"));
        }

        let mut footer = [0; FOOTER];
        file.read_exact_at(&mut footer, length - FOOTER as u64)
            .map_err(Error::io(&path))?;
        let (numbers, rest) = footer.split_at(24);
        let (sum, magic) = rest.split_at(CHECKSUM);
        if magic != MAGIC {
            return Err(damaged("no footer"));
        }
        let rows = number(&numbers[..8]);
        let filter_offset = number(&numbers[8..16]);
        let index_offset = number(&numbers[16..]);

        let size = (length - FOOTER as u64)
            .checked_sub(index_offset)
            .filter(|_| index_offset >= HEADER as u64)
            .and_then(|size| usize::try_from(size).ok())
            .ok_or_else(|| damaged("index out of place"))?;
        let blocks = size.saturating_sub(T::KEY_LEN) / (T::KEY_LEN + 8);
        let needed = (blocks * size_of::<(T::Key, u64)>()) as u64;
        if needed > room {
            return Err(Error::Share {
                path: dir.to_path_buf(),
                share: room,
                needed,
            });
        }
        let mut bytes = vec![0; size];
        file.read_exact_at(&mut bytes, index_offset)
            .map_err(Error::io(&path))?;

        let expected = crc32c(crc32c(crc32c(0, &start), &bytes), numbers);
        if sum != expected.to_be_bytes() || meta.checksum != expected {
            return Err(damaged("wrong checksum"));
        }
        if filter_offset < HEADER as u64 || filter_offset > index_offset {
            return Err(damaged("filter out of place"));
        }

        let entry = T::KEY_LEN + 8;
        let entries = bytes
            .len()
            .checked_sub(T::KEY_LEN)
            .filter(|size| *size > 0 && size % entry == 0)
            .ok_or_else(|| damaged("wrong index size"))?;
        let (entries, last) = bytes.split_at(entries);
        let mut index = entries
            .chunks_exact(entry)
            .map(|chunk| {
                let (key, offset) = chunk.split_at(T::KEY_LEN);
                Some((T::read_key(key)?, number(offset)))
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| damaged("bad index"))?;
        let last = T::read_key(last).ok_or_else(|| damaged("bad index"))?;
        // Collected without knowing the count, it may have room for twice.
        index.shrink_to_fit();
        let first = index[0].0;

        Ok(Self {
            meta,
            path,
            file,
            index_bytes: (index.capacity() * size_of::<(T::Key, u64)>()) as u64,
            blocks: index.len(),
            first,
            index: RwLock::new(Some(index)),
            filter_offset,
            index_offset,
            rows,
            last,
            filter: RwLock::new(None),
        })
    }

    /// The table's folder.
    pub(crate) fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }

    pub(crate) fn first_key(&self) -> T::Key {
        self.first
    }

    pub(crate) fn blocks(&self) -> usize {
        self.blocks
    }

    /// Bytes of memory the index takes while it is there.
    pub(crate) fn index_bytes(&self) -> u64 {
        self.index_bytes
    }

    pub(crate) fn has_index(&self) -> bool {
        self.with_index(|_| ()).is_ok()
    }

    /// Frees the index, after which the file no longer reads, and says
    /// whether it did. While a read is in it, it stays.
    pub(crate) fn drop_index(&self) -> bool {
        let old = match self.index.try_write() {
            Ok(mut held) => held.take(),
            Err(TryLockError::Poisoned(held)) => held.into_inner().take(),
            Err(TryLockError::WouldBlock) => return false,
        };
        drop(old);
        true
    }

    /// Runs `find` on the index. It never waits: the index is only locked
    /// for writing to be taken away.
    fn with_index<R>(&self, find: impl FnOnce(&[(T::Key, u64)]) -> R) -> Result<R, Error> {
        let held = match self.index.try_read() {
            Ok(held) => Some(held),
            Err(TryLockError::Poisoned(held)) => Some(held.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        held.as_ref()
            .and_then(|held| held.as_deref())
            .map(find)
            .ok_or_else(|| Error::StaleView(self.path.clone()))
    }

    /// Stands for a read that is inside the index.
    #[cfg(test)]
    pub(crate) fn hold_index(&self) -> impl Drop + '_ {
        self.index.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Bytes of memory the filter takes once loaded, 0 without one.
    pub(crate) fn filter_bytes(&self) -> u64 {
        (self.index_offset - self.filter_offset).saturating_sub(CHECKSUM as u64)
    }

    pub(crate) fn rows(&self) -> u64 {
        self.rows
    }

    /// The file's size, or 0 if the system cannot say.
    pub(crate) fn file_bytes(&self) -> u64 {
        self.file.metadata().map_or(0, |metadata| metadata.len())
    }

    pub(crate) fn filter_loaded(&self) -> bool {
        self.filter
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Sets the filter unless a lookup is in it, and says whether it did.
    /// It never waits: the system may have parked the thread that looks up.
    fn try_set_filter(&self, filter: Option<Vec<u8>>) -> bool {
        let old = match self.filter.try_write() {
            Ok(mut held) => std::mem::replace(&mut *held, filter),
            Err(TryLockError::Poisoned(held)) => std::mem::replace(&mut *held.into_inner(), filter),
            Err(TryLockError::WouldBlock) => return false,
        };
        drop(old);
        true
    }

    /// Frees the filter, for every holder of the file, and says whether it
    /// did. While a lookup is in it, it stays.
    pub(crate) fn drop_filter(&self) -> bool {
        self.try_set_filter(None)
    }

    /// Stands for a lookup that is inside the filter.
    #[cfg(test)]
    pub(crate) fn hold_filter(&self) -> std::sync::RwLockReadGuard<'_, Option<Vec<u8>>> {
        self.filter.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_filter(&self) -> Result<Vec<u8>, Error> {
        let damaged = |what| Error::Damaged {
            path: self.path.clone(),
            what,
        };
        let mut bytes = usize::try_from(self.index_offset - self.filter_offset)
            .ok()
            .filter(|size| *size > CHECKSUM)
            .map(|size| vec![0; size])
            .ok_or_else(|| damaged("filter out of place"))?;
        self.file
            .read_exact_at(&mut bytes, self.filter_offset)
            .map_err(Error::io(&self.path))?;
        let sum = bytes.split_off(bytes.len() - CHECKSUM);
        if sum != crc32c(0, &bytes).to_be_bytes() {
            return Err(damaged("wrong filter checksum"));
        }
        Ok(bytes)
    }

    /// Reads and checks the filter, if the file has one. While a lookup is
    /// in the empty place, it stays unloaded.
    pub(crate) fn load_filter(&self) -> Result<(), Error> {
        if self.filter_bytes() > 0 && !self.filter_loaded() {
            let filter = self.read_filter()?;
            self.try_set_filter(Some(filter));
        }
        Ok(())
    }

    /// Whether `key` may be in the file. Without a loaded filter it may.
    ///
    /// This never waits. While the filter is being loaded or dropped, the
    /// answer is that the key may be there.
    pub(crate) fn may_hold(&self, key: &T::Key) -> bool {
        let mut bytes = Vec::with_capacity(T::KEY_LEN);
        T::put_key(key, &mut bytes);
        let hash = filter::hash(&bytes);

        self.filter.try_read().map_or(true, |filter| {
            filter
                .as_ref()
                .is_none_or(|filter| filter::may_hold(filter, hash))
        })
    }

    /// The block that holds `key` if the file has it: the last one that
    /// starts at or before it, or the first.
    pub(crate) fn block_of(&self, key: &T::Key) -> Result<usize, Error> {
        self.with_index(|index| {
            index
                .partition_point(|(first, _)| first <= key)
                .saturating_sub(1)
        })
    }

    /// Reads and checks block `number`, into `rows`.
    pub(crate) fn read_block(
        &self,
        number: usize,
        rows: &mut Vec<(T::Key, T::Value)>,
    ) -> Result<(), Error> {
        let damaged = |what| Error::Damaged {
            path: self.path.clone(),
            what,
        };
        let ((first, offset), next) =
            self.with_index(|index| (index[number], index.get(number + 1).copied()))?;
        let end = next.map_or(self.filter_offset, |(_, offset)| offset);
        let size = end
            .checked_sub(offset)
            .filter(|_| end <= self.filter_offset)
            .and_then(|size| usize::try_from(size).ok())
            .filter(|size| *size > CHECKSUM)
            .ok_or_else(|| damaged("block out of place"))?;
        let mut bytes = vec![0; size];
        self.file
            .read_exact_at(&mut bytes, offset)
            .map_err(Error::io(&self.path))?;

        let (bytes, sum) = bytes.split_at(size - CHECKSUM);
        if sum != crc32c(0, bytes).to_be_bytes() {
            return Err(damaged("wrong block checksum"));
        }

        rows.clear();
        T::decode(bytes, rows).ok_or_else(|| damaged("bad block"))?;
        if rows.first().is_none_or(|(key, _)| *key != first) {
            return Err(damaged("block does not match the index"));
        }

        Ok(())
    }

    /// Reads the whole file and checks blocks, filter, order and row count.
    pub(crate) fn verify(&self) -> Result<(), Error> {
        let damaged = |what| Error::Damaged {
            path: self.path.clone(),
            what,
        };
        if self.filter_offset < self.index_offset {
            self.read_filter()?;
        }
        let mut rows = Vec::new();
        let mut count = 0;
        let mut previous = None;
        for number in 0..self.blocks() {
            self.read_block(number, &mut rows)?;
            for &(key, _) in &rows {
                if previous.is_some_and(|previous| key <= previous) {
                    return Err(damaged("rows out of order"));
                }
                previous = Some(key);
            }
            count += rows.len() as u64;
        }
        if count != self.rows || previous != Some(self.last) {
            return Err(damaged("rows missing"));
        }

        Ok(())
    }
}

/// A u64 from 8 big-endian bytes.
fn number(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |number, &byte| number << 8 | u64::from(byte))
}
