//! [`BlockSource`] that downloads from several public peers at once.
//!
//! Each worker thread has one peer and asks it for one chunk of consecutive
//! blocks at a time, and [`MultiPeerSource::next_block`] puts the blocks
//! back in order. A chunk holds about [`CHUNK_BYTES`] going by the recent
//! blocks: up to [`CHUNK_BLOCKS`] small ones, or a single big one, which
//! then holds up nothing but itself, and one until a block has said how
//! large they are. Blocks are only handed out up to a window ahead of the
//! next one, of [`BLOCKS_AHEAD`] or two chunks a peer, whichever is more,
//! so that every peer can have work.
//!
//! The memory is bounded by a budget. A peer at work counts as its chunk at
//! the size expected from the recent blocks, so with more peers, or a
//! smaller budget, the chunks get shorter. A peer says how large each block
//! is before it sends it: if a larger one than expected does not fit, the
//! chunk is dropped before the block is read, and fetched again when there
//! is room. Only the chunk the reader needs next is never dropped or
//! refused, or the download could stop.
//!
//! If the reader is waiting for a block that takes much longer than usual,
//! one free worker downloads it as well, so a slow peer cannot hold up the
//! others. If the helper is faster, the slow peer is replaced.
//!
//! Peers should each send at least [`MIN_SPEED`], which is judged once
//! they have sent enough data in large chunks to tell. A peer under it is
//! replaced, but only if the reader had to wait for a block since that
//! peer's measure began: while the indexer sets the pace, the peers share
//! the connection in bursts, and their speed says nothing about them. Whether the local connection has room for more peers is told
//! by the bytes received from all of them over the last [`RATE_WINDOW`]:
//! a quarter more are added, slow ones or not, and after [`SETTLE_TIME`]
//! the total should have grown by half of what they bring, and by more
//! than its own unevenness. If it did, a quarter more are added again. If
//! not, the connection is full: the number goes back to what it was,
//! by not replacing the next peers that leave, and stays there for
//! [`HOLD_TIME`] before more are tried. Peers that have not connected yet
//! are waited for, up to twice [`SETTLE_TIME`]. When the peers had to wait
//! for the indexer, because the queue of downloaded blocks was full, their
//! speed says nothing about the connection, so the number is held: no more
//! are added and none are taken away.
//!
//! The download starts with the number of peers asked for,
//! [`DEFAULT_PEERS`] unless told, never goes below it, and adds at most as
//! many again.

use std::collections::{HashMap, VecDeque};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin::p2p::{Magic, ServiceFlags};
use bitcoin::{Block, BlockHash};

use crate::block_source::BlockSource;
use crate::fetch::{FetchError, P2pBlockSource};
use crate::handshake;

/// Blocks per chunk, at most. Bitcoin Core also asks one peer for at most
/// 16 blocks at a time.
const CHUNK_BLOCKS: usize = 16;

/// Bytes a chunk aims at.
const CHUNK_BYTES: f64 = 1_000_000.0;

/// Blocks handed out ahead of the next one, at least, however few the
/// peers.
const BLOCKS_AHEAD: usize = 250;

/// Peers used at once, at least, if no number is asked for.
pub const DEFAULT_PEERS: usize = 100;

/// Memory the blocks of a chunk take, decoded.
fn chunk_bytes(blocks: &[Block]) -> u64 {
    blocks
        .iter()
        .map(|block| block.total_size() as u64 * crate::memory::DECODED)
        .sum()
}

/// Speed under which a peer is replaced, in bytes per second.
pub const MIN_SPEED: f64 = 500_000.0;

/// Only chunks at least this big count toward a peer's speed. Smaller ones
/// take mostly the round trip.
const MEASURED_CHUNK: usize = 500_000;

/// Bytes of measured blocks after which a peer's speed is judged.
const JUDGE_AFTER: usize = 8_000_000;

/// Time over which the bytes received from all peers are counted.
const RATE_WINDOW: Duration = Duration::from_secs(10);

/// Time a change in the number of peers is given to show in the bytes
/// received: to connect, send their first chunks, and fill a
/// [`RATE_WINDOW`].
const SETTLE_TIME: Duration = Duration::from_secs(20);

/// Time the number of peers stays the same after the connection was found
/// full.
const HOLD_TIME: Duration = Duration::from_mins(1);

/// Share of the total by which it must grow to count, whatever the peers
/// added bring: more than the unevenness of chunks of 1 MB arriving.
const MIN_GROWTH: f64 = 0.1;

/// A chunk is never considered slow before this time.
const MIN_SLOW_AFTER: Duration = Duration::from_secs(3);

/// Longest a block that waits for room sleeps before it looks again,
/// besides being woken when the reader takes blocks.
const ROOM_WAIT: Duration = Duration::from_secs(1);

/// Pause of a worker whose peer failed, before it tries the next one.
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// Without a block from any peer for this long, no peer works.
const STALL_LIMIT: Duration = Duration::from_mins(2);

/// Downloads a fixed list of blocks from several peers.
pub struct MultiPeerSource {
    shared: Arc<Shared>,

    /// Blocks of the current chunk that are still to be returned.
    current: std::vec::IntoIter<Block>,
}

/// Watches and stops a [`MultiPeerSource`] from the outside.
#[derive(Clone)]
pub struct Handle(Arc<Shared>);

struct Shared {
    magic: Magic,
    hashes: Vec<BlockHash>,
    state: Mutex<State>,

    /// Signalled on every change that a worker or the reader waits for.
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// The blocks of each chunk handed out so far, in order and without
    /// gaps.
    chunks: Vec<Range<usize>>,

    /// Moving average of the size of a block.
    block_size: Option<f64>,

    /// Peers to try, in turn. One in use is not in the list.
    peers: VecDeque<SocketAddr>,

    /// Next chunk that nobody has started.
    next_new: usize,

    /// Next chunk the reader needs.
    next_read: usize,

    /// Chunks that were started and are not finished.
    running: HashMap<usize, Running>,

    /// Finished chunks the reader has not reached.
    done: HashMap<usize, Vec<Block>>,

    /// Bytes the blocks of `done` take in memory.
    done_bytes: u64,

    /// Bytes the blocks handed out may take, on their way or done (#60).
    ahead_budget: u64,

    /// The most [`State::held_bytes`] has been.
    most_held: u64,

    /// When a block last arrived, from any peer.
    last_block: Option<Instant>,

    /// Bytes of the blocks received from all peers, copies and blocks
    /// dropped later included.
    downloaded: u64,

    /// The chunk each worker is downloading, by worker.
    receiving: HashMap<usize, Receiving>,

    /// Number of workers that should have a peer, at least.
    floor: usize,

    /// Moving average of the time a chunk takes. It follows the size of the
    /// blocks, which grows a lot along the chain.
    average: Option<Duration>,

    /// Open connections, by worker.
    connections: HashMap<usize, TcpStream>,

    /// Number of workers that should have a peer.
    workers: usize,

    /// Number of worker threads.
    threads: usize,

    /// Number of workers that have a peer, or are connecting to one.
    active: usize,

    /// Peers replaced since the last [`Handle::take_replaced`].
    replaced: Vec<Replaced>,

    /// When each chunk of the last [`RATE_WINDOW`] arrived, and its bytes,
    /// from all peers.
    received: VecDeque<(Instant, usize)>,

    /// Whether a worker had nothing left to fetch since the last change.
    starved: bool,

    /// Whether a worker had to wait for the reader to take blocks, because
    /// the queue of downloaded blocks was full, since the last change.
    queue_full: bool,

    /// When the reader last had to wait for a block.
    reader_waited: Option<Instant>,

    /// The last change in the number of workers.
    change: Option<Change>,

    closed: bool,
}

/// A change in the number of workers, and the peers' total speed before it.
#[derive(Clone, Copy)]
struct Change {
    at: Instant,
    /// Number of workers added, 0 if they were taken away again.
    added: usize,
    /// Number of workers after the change.
    workers: usize,
    total: f64,
    connected: usize,
}

/// What a worker's chunk takes in memory.
struct Receiving {
    /// Bytes expected of it.
    expected: u64,

    /// Bytes of its blocks that have arrived.
    arrived: u64,

    /// Bytes the block it is receiving takes, until it has arrived.
    incoming: u64,
}

/// A chunk being downloaded.
struct Running {
    workers: usize,

    /// When the first of them started.
    since: Instant,
}

/// A peer that was connected and gave up its place to another one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replaced {
    /// Address of the peer.
    pub peer: SocketAddr,
    /// Why it was replaced.
    pub reason: String,
}

/// Why a worker is done with its peer.
enum Outcome {
    /// There is no work left.
    Finished,

    /// The peer was too slow, and another one should take its place.
    Slow(String),

    /// It only helped, and lost, or its chunk no longer fits in memory. The
    /// rest of the chunk is still on its way, so it needs a new connection.
    Reconnect,
}

impl MultiPeerSource {
    /// Starts to download `hashes`, in order, from `peers`, with today's
    /// ceiling of memory for the blocks ahead.
    #[must_use]
    pub fn new(peers: Vec<SocketAddr>, magic: Magic, hashes: &[BlockHash]) -> Self {
        Self::within(
            peers,
            magic,
            hashes,
            crate::memory::CEILING.ahead,
            DEFAULT_PEERS,
        )
    }

    /// The same, with the blocks handed out ahead taking at most
    /// `ahead_bytes` of memory, besides the one the reader needs next, and
    /// `min_peers` peers at least, as far as there are that many.
    #[must_use]
    pub fn within(
        peers: Vec<SocketAddr>,
        magic: Magic,
        hashes: &[BlockHash],
        ahead_bytes: u64,
        min_peers: usize,
    ) -> Self {
        let shared = Arc::new(Shared {
            magic,
            hashes: hashes.to_vec(),
            state: Mutex::new(State {
                peers: peers.into(),
                ahead_budget: ahead_bytes,
                ..State::default()
            }),
            changed: Condvar::new(),
        });

        let floor = min_peers.max(1);
        let threads = floor
            .saturating_mul(2)
            .min(shared.lock().peers.len())
            .min(shared.hashes.len());
        {
            let mut state = shared.lock();
            state.floor = floor;
            state.threads = threads;
            state.workers = floor.min(threads);
        }
        for worker in 0..threads {
            let shared = Arc::clone(&shared);
            thread::spawn(move || shared.work(worker));
        }

        Self {
            shared,
            current: Vec::new().into_iter(),
        }
    }

    /// Returns a handle to watch or stop the download from another thread.
    #[must_use]
    pub fn handle(&self) -> Handle {
        Handle(Arc::clone(&self.shared))
    }
}

/// How many peers can be at work at once within `ahead_bytes` of memory,
/// when blocks are large enough for a chunk of [`CHUNK_BYTES`].
#[must_use]
pub fn peers_that_fit(ahead_bytes: u64) -> usize {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a megabyte"
    )]
    let chunk = CHUNK_BYTES as u64 * (crate::memory::DECODED + 1);

    usize::try_from(ahead_bytes / chunk).unwrap_or(usize::MAX)
}

impl BlockSource for MultiPeerSource {
    type Error = FetchError;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        if let Some(block) = self.current.next() {
            return Ok(Some(block));
        }

        let Some(chunk) = self.shared.wait_for_next_chunk()? else {
            return Ok(None);
        };
        self.current = chunk.into_iter();

        Ok(self.current.next())
    }
}

impl Drop for MultiPeerSource {
    fn drop(&mut self) {
        self.shared.close();
    }
}

impl Handle {
    /// Number of peers connected now.
    #[must_use]
    pub fn connected(&self) -> usize {
        self.0.lock().connections.len()
    }

    /// Number of peers the download tries to have.
    #[must_use]
    pub fn wanted(&self) -> usize {
        self.0.lock().workers
    }

    /// Bytes of the blocks received from all peers so far.
    #[must_use]
    pub fn downloaded(&self) -> u64 {
        self.0.lock().downloaded
    }

    /// Returns the peers replaced since the last call.
    #[must_use]
    pub fn take_replaced(&self) -> Vec<Replaced> {
        std::mem::take(&mut self.0.lock().replaced)
    }

    /// The most memory the download has counted for its blocks so far.
    #[must_use]
    pub fn most_held_bytes(&self) -> u64 {
        self.0.lock().most_held
    }

    /// Changes the memory the blocks handed out ahead may take, as given to
    /// [`MultiPeerSource::within`]. Workers that wait for room look again at
    /// once.
    pub fn set_ahead_bytes(&self, bytes: u64) {
        self.0.lock().ahead_budget = bytes;
        self.0.changed.notify_all();
    }

    /// Cuts the connections and makes the download fail.
    pub fn close(&self) {
        self.0.close();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;

        for connection in state.connections.values() {
            // Fails only if the connection is already closed.
            let _ = connection.shutdown(Shutdown::Both);
        }

        self.changed.notify_all();
    }

    /// Waits for the next chunk in order, or returns `None` after the last.
    fn wait_for_next_chunk(&self) -> Result<Option<Vec<Block>>, FetchError> {
        let start = Instant::now();
        let mut state = self.lock();

        loop {
            let next = state.next_read;
            if state.finished(self.hashes.len()) {
                return Ok(None);
            }

            if let Some(chunk) = state.done.remove(&next) {
                state.done_bytes -= chunk_bytes(&chunk);
                state.next_read += 1;
                self.changed.notify_all();
                return Ok(Some(chunk));
            }

            let now = Instant::now();
            state.reader_waited = Some(now);
            // A chunk of many peers on a slow line can take longer than
            // the limit, while blocks keep arriving.
            let left = state.stalls_at(start).saturating_duration_since(now);
            if state.closed || left.is_zero() {
                return Err(FetchError::NoPeer);
            }

            state = self
                .changed
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// One worker: waits for its turn to have a peer, then takes peers in
    /// turn, and downloads from each one until it fails or is too slow.
    fn work(&self, worker: usize) {
        loop {
            let peer = {
                let mut state = self.lock();
                while state.active >= state.workers
                    && !state.closed
                    && !state.finished(self.hashes.len())
                {
                    state = self
                        .changed
                        .wait_timeout(state, Duration::from_secs(1))
                        .unwrap_or_else(PoisonError::into_inner)
                        .0;
                }
                if state.closed || state.finished(self.hashes.len()) {
                    return;
                }
                let peer = state.peers.pop_front();
                state.active += usize::from(peer.is_some());
                peer
            };
            let Some(peer) = peer else {
                return;
            };

            // Any failure has the same remedy, which is another peer.
            let reason = loop {
                match self.use_peer(worker, peer) {
                    Ok(Outcome::Reconnect) => {}
                    Ok(Outcome::Finished) => break None,
                    Ok(Outcome::Slow(reason)) => break Some(reason),
                    Err(error) => break Some(error.to_string()),
                }
            };

            let mut state = self.lock();
            state.active -= 1;
            self.changed.notify_all();
            let was_connected = state.connections.remove(&worker).is_some();
            if let Some(reason) = reason
                && was_connected
                && !state.closed
            {
                state.replaced.push(Replaced { peer, reason });
            }
            // Its turn comes again once all the others were tried.
            state.peers.push_back(peer);

            if state.closed || state.finished(self.hashes.len()) {
                return;
            }
            drop(state);
            thread::sleep(RETRY_DELAY);
        }
    }

    /// Downloads chunks from `peer` until none is left, it fails, or it is
    /// too slow.
    fn use_peer(&self, worker: usize, peer: SocketAddr) -> Result<Outcome, FetchError> {
        let Ok((mut stream, version)) = handshake::connect(peer, self.magic) else {
            return Err(FetchError::NoPeer);
        };

        // Pruned peers do not have the old blocks.
        if !version.services.has(ServiceFlags::NETWORK) {
            return Err(FetchError::NoPeer);
        }

        {
            let mut state = self.lock();
            if state.closed {
                return Ok(Outcome::Finished);
            }
            let connection = stream.try_clone().map_err(bitcoin::io::Error::from)?;
            state.connections.insert(worker, connection);
        }

        // Bytes of measured blocks, the time they took, and since when.
        let (mut bytes, mut time, mut since) = (0, Duration::ZERO, Instant::now());

        while let Some((index, is_helper)) = self.take_chunk(worker) {
            let start = Instant::now();
            let (result, waited) = match self.download(&mut stream, worker, index) {
                Ok((blocks, waited)) => (Ok(blocks), waited),
                Err(error) => (Err(error), Duration::ZERO),
            };

            let mut state = self.lock();
            state.receiving.remove(&worker);
            if let Some(running) = state.running.get_mut(&index) {
                running.workers -= 1;
            }
            self.changed.notify_all();

            match result? {
                Some(blocks) if !state.is_done(index) => {
                    // Waiting for room is not the peer's time.
                    let took = start.elapsed().saturating_sub(waited);
                    let size: usize = blocks.iter().map(Block::total_size).sum();
                    state.add_size(size, blocks.len());
                    state.running.remove(&index);
                    state.done_bytes += chunk_bytes(&blocks);
                    state.done.insert(index, blocks);
                    state.add_time(took);

                    state.add_received(Instant::now(), size);
                    if size >= MEASURED_CHUNK {
                        (bytes, time) = (bytes + size, time + took);
                    }
                    if bytes >= JUDGE_AFTER {
                        let connected = state.connections.len();
                        let verdict = state.judge(bytes, time, since, Instant::now(), connected);
                        self.changed.notify_all();
                        if let Some(reason) = verdict {
                            return Ok(Outcome::Slow(reason));
                        }
                        (bytes, time, since) = (0, Duration::ZERO, Instant::now());
                    }
                }
                // Closed while it waited for room.
                None if !state.is_done(index) => return Ok(Outcome::Reconnect),
                // The other worker was faster.
                _ if !is_helper => return Ok(Outcome::Slow("too slow".to_string())),
                Some(_) => {}
                None => return Ok(Outcome::Reconnect),
            }
        }

        Ok(Outcome::Finished)
    }

    /// Waits for a chunk for `worker` to download, and tells whether it is
    /// to help another one. Returns `None` if there is no work left.
    fn take_chunk(&self, worker: usize) -> Option<(usize, bool)> {
        let mut state = self.lock();

        loop {
            if state.closed || state.finished(self.hashes.len()) {
                return None;
            }

            // A chunk whose worker failed. Then the one the reader needs
            // if it takes long, or a slow peer would hold up all others
            // while there is new work. Then a new one.
            let abandoned = state
                .oldest_abandoned()
                .filter(|&index| index == state.next_read || state.fits(state.chunks[index].len()));
            let (next, slow_after) = (state.next_read, state.slow_after());
            if abandoned.is_none()
                && let Some(running) = state.running.get_mut(&next)
                && running.workers == 1
                && running.since.elapsed() >= slow_after
            {
                running.workers += 1;
                state.receive(worker, next);
                return Some((next, true));
            }

            if let Some(index) = abandoned.or_else(|| state.new_chunk(self.hashes.len())) {
                state.next_new = state.next_new.max(index + 1);
                let since = Instant::now();
                state.running.insert(index, Running { workers: 1, since });
                state.receive(worker, index);
                return Some((index, false));
            }

            // Nothing to do until the reader takes some blocks, or nothing
            // left at all.
            if state.chunks.last().map_or(0, |last| last.end) == self.hashes.len() {
                state.starved = true;
            } else {
                state.queue_full = true;
            }

            // Wakes up by itself too, since a chunk may become slow.
            state = self
                .changed
                .wait_timeout(state, Duration::from_secs(1))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Waits until the block of `length` bytes that `worker` is about to
    /// receive for the chunk `index` fits the budget, and returns `true`,
    /// or `false` once another worker has the chunk or the download is
    /// closed. The peer keeps its connection while it waits: the block the
    /// reader needs next always fits, and the others fit as the reader
    /// takes blocks. The time waited is added to `waited`, and does not
    /// count against the chunk, which waits for us and not for its peer.
    fn wait_for_room(
        &self,
        worker: usize,
        index: usize,
        length: usize,
        waited: &mut Duration,
    ) -> bool {
        let mut state = self.lock();
        loop {
            if state.closed || state.is_done(index) {
                return false;
            }
            if state.incoming(worker, index, length) {
                return true;
            }
            // The indexer sets the pace, as with a full queue.
            state.queue_full = true;
            let start = Instant::now();
            state = self
                .changed
                .wait_timeout(state, ROOM_WAIT)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            let wait = start.elapsed();
            *waited += wait;
            // The chunk is not slow for it: a helper starts later.
            if let Some(running) = state.running.get_mut(&index) {
                running.since += wait;
            }
        }
    }

    /// Downloads one chunk, or returns `None` once another worker has it,
    /// with the time spent waiting for room.
    fn download(
        &self,
        stream: &mut TcpStream,
        worker: usize,
        index: usize,
    ) -> Result<(Option<Vec<Block>>, Duration), FetchError> {
        let hashes = &self.hashes[self.lock().chunks[index].clone()];
        let mut source =
            P2pBlockSource::new(stream, self.magic, hashes.iter().copied(), CHUNK_BLOCKS);
        let mut blocks = Vec::with_capacity(hashes.len());
        let mut waited = Duration::ZERO;

        loop {
            let room = |length| self.wait_for_room(worker, index, length, &mut waited);
            let block = match source.next_block_within(room) {
                Ok(Some(block)) => block,
                Ok(None) => break,
                Err(FetchError::NoRoom) => return Ok((None, waited)),
                Err(error) => return Err(error),
            };
            let bytes = block.total_size();
            blocks.push(block);

            let mut state = self.lock();
            state.arrived(worker, bytes);
            if blocks.len() < hashes.len() && state.is_done(index) {
                return Ok((None, waited));
            }
        }

        Ok((Some(blocks), waited))
    }
}

impl State {
    /// Whether the reader has every block.
    fn finished(&self, blocks: usize) -> bool {
        self.next_read == self.chunks.len()
            && self.chunks.last().map_or(0, |last| last.end) == blocks
    }

    /// Hands out the next chunk of `blocks`, if it is not too far ahead and
    /// fits the budget.
    ///
    /// The budget is checked here, as each block arrives
    /// ([`State::arrived`]) and for an abandoned chunk, but the chunk the
    /// reader needs next is always handed out, or a full budget of later
    /// chunks could keep the reader from it.
    fn new_chunk(&mut self, blocks: usize) -> Option<usize> {
        let start = self.chunks.last().map_or(0, |last| last.end);
        let reading = self
            .chunks
            .get(self.next_read)
            .map_or(start, |next| next.start);
        let window = BLOCKS_AHEAD.max(self.workers * CHUNK_BLOCKS * 2);
        if start == blocks || start >= reading + window {
            return None;
        }

        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the ratio is clamped to a small positive count"
        )]
        let len = self
            .block_size
            // One until a block says how large they are.
            .map_or(1, |size| (CHUNK_BYTES / size) as usize)
            .clamp(1, CHUNK_BLOCKS)
            .min(blocks - start);
        // Half the budget among all the peers, the other half for what
        // has arrived and waits for the reader.
        let share = self.ahead_budget / 2 / self.workers.max(1) as u64;
        let len = len.min(self.blocks_in(share).max(1));
        let fit = self.blocks_in(self.room());
        let needed = self.chunks.len() == self.next_read;
        let len = match len.min(fit) {
            0 if !needed => return None,
            len => len.max(1),
        };
        self.chunks.push(start..start + len);
        Some(self.chunks.len() - 1)
    }

    /// The size a block is expected to have, going by the recent ones.
    fn block_estimate(&self) -> u64 {
        #[expect(clippy::cast_precision_loss, reason = "a chunk has few blocks")]
        let unknown = CHUNK_BYTES / CHUNK_BLOCKS as f64;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a block is at most a few MB"
        )]
        let size = self.block_size.unwrap_or(unknown) as u64;

        size.max(1)
    }

    /// Bytes a chunk of `blocks` blocks is expected to take: each decoded,
    /// and one as it was sent while it is decoded.
    fn expected(&self, blocks: usize) -> u64 {
        self.block_estimate() * (crate::memory::DECODED * blocks as u64 + 1)
    }

    /// The longest chunk expected to take no more than `bytes`.
    fn blocks_in(&self, bytes: u64) -> usize {
        let blocks = (bytes / self.block_estimate()).saturating_sub(1) / crate::memory::DECODED;

        usize::try_from(blocks).unwrap_or(usize::MAX)
    }

    /// Bytes of the budget not taken.
    fn room(&self) -> u64 {
        self.ahead_budget.saturating_sub(self.held_bytes())
    }

    /// Whether a chunk of `blocks` blocks fits the budget.
    fn fits(&self, blocks: usize) -> bool {
        self.room() >= self.expected(blocks)
    }

    /// Counts the chunk `worker` starts on.
    fn receive(&mut self, worker: usize, index: usize) {
        let expected = self.expected(self.chunks[index].len());
        let receiving = Receiving {
            expected,
            arrived: 0,
            incoming: 0,
        };
        self.receiving.insert(worker, receiving);
        self.most_held = self.most_held.max(self.held_bytes());
    }

    /// Counts a block of `length` bytes that `worker` is about to receive
    /// for the chunk `index`, and returns whether to: not if it takes the
    /// download past its budget, unless the reader needs the chunk next.
    fn incoming(&mut self, worker: usize, index: usize, length: usize) -> bool {
        if let Some(receiving) = self.receiving.get_mut(&worker) {
            receiving.incoming = length as u64 * (crate::memory::DECODED + 1);
        }
        let held = self.held_bytes();
        let fits = index == self.next_read || held <= self.ahead_budget;
        if fits {
            self.most_held = self.most_held.max(held);
        } else if let Some(receiving) = self.receiving.get_mut(&worker) {
            // A block that waits for room holds none.
            receiving.incoming = 0;
        }
        fits
    }

    /// When the download counts as stalled, for a reader waiting since
    /// `start`.
    fn stalls_at(&self, start: Instant) -> Instant {
        self.last_block.map_or(start, |at| at.max(start)) + STALL_LIMIT
    }

    /// Counts the block of `bytes` that `worker` was receiving as arrived.
    fn arrived(&mut self, worker: usize, bytes: usize) {
        self.last_block = Some(Instant::now());
        self.downloaded += bytes as u64;
        // Or the chunks handed out before one is finished are too long.
        #[expect(clippy::cast_precision_loss, reason = "a size needs no precision")]
        self.block_size.get_or_insert(bytes as f64);
        if let Some(receiving) = self.receiving.get_mut(&worker) {
            receiving.arrived += bytes as u64 * crate::memory::DECODED;
            receiving.incoming = 0;
        }
    }

    /// Adds the blocks of a finished chunk to the average block size.
    fn add_size(&mut self, bytes: usize, blocks: usize) {
        #[expect(clippy::cast_precision_loss, reason = "a size needs no precision")]
        let size = bytes as f64 / blocks.max(1) as f64;
        self.block_size = Some(
            self.block_size
                .map_or(size, |average| (average * 7.0 + size) / 8.0),
        );
    }

    fn is_done(&self, index: usize) -> bool {
        index < self.next_read || self.done.contains_key(&index)
    }

    /// Adds the time of a finished chunk to the average.
    fn add_time(&mut self, time: Duration) {
        self.average = Some(
            self.average
                .map_or(time, |average| (average * 7 + time) / 8),
        );
    }

    /// Time after which a chunk counts as slow.
    fn slow_after(&self) -> Duration {
        (self.average.unwrap_or_default() * 2).max(MIN_SLOW_AFTER)
    }

    /// Counts `bytes` received from any peer at `now`.
    fn add_received(&mut self, now: Instant, bytes: usize) {
        self.received.push_back((now, bytes));
        while self
            .received
            .front()
            .is_some_and(|&(at, _)| now.duration_since(at) > RATE_WINDOW)
        {
            self.received.pop_front();
        }
    }

    /// Bytes per second received from all peers over the last
    /// [`RATE_WINDOW`].
    fn rate(&self, now: Instant) -> f64 {
        let bytes: usize = self
            .received
            .iter()
            .filter(|&&(at, _)| now.duration_since(at) <= RATE_WINDOW)
            .map(|&(_, bytes)| bytes)
            .sum();
        #[expect(clippy::cast_precision_loss, reason = "a speed needs no precision")]
        let bytes = bytes as f64;
        bytes / RATE_WINDOW.as_secs_f64()
    }

    /// Takes the speed of a peer, `bytes` in `time`, with `connected` peers
    /// in all, changes the number of workers to match, and returns why the
    /// peer should go, if it should. See the module documentation.
    fn judge(
        &mut self,
        bytes: usize,
        time: Duration,
        since: Instant,
        now: Instant,
        connected: usize,
    ) -> Option<String> {
        #[expect(clippy::cast_precision_loss, reason = "a speed needs no precision")]
        let speed = bytes as f64 / time.as_secs_f64().max(f64::MIN_POSITIVE);
        let total = self.rate(now);
        let (speed_mb, min_mb) = (speed / 1e6, MIN_SPEED / 1e6);

        let settled = self.change.is_none_or(|change| {
            let wait = if change.added == 0 {
                HOLD_TIME
            } else {
                SETTLE_TIME
            };
            now.duration_since(change.at) >= wait
        });
        if settled {
            // A full queue says the indexer sets the pace, unless the
            // reader also had to wait for a block: then the peers did too.
            let reader_waited = self
                .reader_waited
                .is_some_and(|at| self.change.is_none_or(|change| at >= change.at));
            // `None` while too few of the peers added have connected, or
            // when the queue was full and the reader never waited.
            let room = match self.change {
                _ if self.queue_full && !reader_waited => None,
                _ if self.queue_full => Some(true),
                _ if self.starved => Some(true),
                None => Some(true),
                Some(change) if change.added == 0 => Some(true),
                Some(change) => {
                    let new = connected.saturating_sub(change.connected);
                    #[expect(clippy::cast_precision_loss, reason = "peer counts are small")]
                    let brought = change.total / change.connected.max(1) as f64 * new as f64;
                    let needed = (brought / 2.0).max(change.total * MIN_GROWTH);
                    // Peers over the number wanted may still be leaving.
                    if 2 * connected + change.added >= 2 * change.workers {
                        Some(total - change.total >= needed)
                    } else {
                        // Dead addresses say nothing about the connection.
                        (now.duration_since(change.at) >= SETTLE_TIME * 2).then_some(true)
                    }
                }
            };
            let mut change = Change {
                at: now,
                added: 0,
                workers: 0,
                total,
                connected,
            };

            match room {
                Some(true) => {
                    change.added = (self.workers / 4).max(1).min(self.threads - self.workers);
                    self.workers += change.added;
                    change.workers = self.workers;
                    self.change = Some(change);
                    self.starved = false;
                    self.queue_full = false;
                }
                Some(false) => {
                    let added = self.change.map_or(0, |last| last.added);
                    self.workers = self
                        .workers
                        .saturating_sub(added)
                        .max(self.floor.min(self.threads));
                    self.change = Some(change);
                    self.starved = false;
                    self.queue_full = false;
                }
                // A full queue holds the number, and its measure starts
                // again, as after a change that added none.
                None if self.queue_full => {
                    change.workers = self.workers;
                    self.change = Some(change);
                    self.starved = false;
                    self.queue_full = false;
                }
                None => {}
            }
        }

        // While the reader has blocks, the peers are not what holds it up.
        let waited = self.reader_waited.is_some_and(|at| at >= since);
        (waited && speed < MIN_SPEED && !self.peers.is_empty())
            .then(|| format!("{speed_mb:.2} MB/s, under {min_mb:.1} MB/s"))
    }

    /// Bytes the blocks handed out take: the finished chunks, and what each
    /// worker at work counts as. See the module documentation.
    fn held_bytes(&self) -> u64 {
        let at_work: u64 = self
            .receiving
            .values()
            .map(|chunk| chunk.expected.max(chunk.arrived + chunk.incoming))
            .sum();
        self.done_bytes + at_work
    }

    /// The oldest unfinished chunk that no worker is on any more.
    fn oldest_abandoned(&self) -> Option<usize> {
        self.running
            .iter()
            .filter(|(_, running)| running.workers == 0)
            .map(|(&index, _)| index)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sizes the models of the growth rule run with.
    const WORKERS: usize = 100;
    const START_WORKERS: usize = 16;
    const MIN_WORKERS: usize = 4;

    /// A model of the download, run by the real judging code: a connection
    /// shared by the peers, chunks of 1 MB, peers that connect late or not
    /// at all, and an indexer that may hold the download back.
    struct Model {
        /// Bytes per second of the connection.
        link: f64,
        /// Bytes per second each address can send, `None` if it is dead.
        pool: Vec<Option<f64>>,
        /// Each peer's speed varies by up to this share, at random.
        noise: f64,
        /// Bytes per second the indexer takes, `None` if it keeps up.
        indexer: Option<f64>,
        /// The indexer takes nothing during this time, in seconds.
        pause: Option<(f64, f64)>,
        /// Seed of the noise.
        seed: u64,
        /// Every so many seconds, the indexer saves for this many, and
        /// takes nothing meanwhile.
        saves: Option<(f64, f64)>,
        /// From this second on, the connection has this many bytes per
        /// second instead: another download on it ended.
        freed: Option<(f64, f64)>,
        /// The peers asked for, `None` for 4 at least and 16 at first.
        asked: Option<usize>,
    }

    /// One worker's peer in the model.
    struct Slot {
        address: usize,
        /// Seconds until it is connected, or fails.
        connecting: f64,
        /// Bytes of the current chunk received, and seconds it has taken.
        chunk: (f64, f64),
        /// Bytes and time of measured chunks since it was last judged,
        /// and when that began.
        measured: (usize, Duration, Instant),
    }

    /// Small random numbers, the same on every run.
    struct Random(u64);

    impl Random {
        fn next(&mut self) -> f64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            #[expect(clippy::cast_precision_loss, reason = "a test needs no precision")]
            let value = (self.0 >> 11) as f64 / (1u64 << 53) as f64;
            value
        }
    }

    const CHUNK: usize = 1_000_000;
    const STEP: f64 = 0.1;

    impl Model {
        /// Runs for `seconds`, and returns the number of workers wanted
        /// every second.
        fn run(&self, seconds: u32) -> Vec<usize> {
            self.run_counting(seconds).0
        }

        /// The number of workers each second, and how many peers were
        /// replaced for their speed.
        #[expect(
            clippy::too_many_lines,
            reason = "one step of the model reads best whole"
        )]
        fn run_counting(&self, seconds: u32) -> (Vec<usize>, usize) {
            let mut random = Random(self.seed);
            let mut state = State {
                peers: (0..self.pool.len())
                    .map(|address| {
                        SocketAddr::from(([10, 0, 0, 1], u16::try_from(address).unwrap()))
                    })
                    .collect(),
                floor: self.asked.unwrap_or(MIN_WORKERS),
                workers: self.asked.unwrap_or(START_WORKERS),
                threads: self.asked.map_or(WORKERS, |asked| asked * 2),
                ..State::default()
            };
            let start = Instant::now();
            let mut next_address = 0;
            let mut take_address = || {
                next_address += 1;
                next_address % self.pool.len()
            };
            let mut slots: Vec<Slot> = Vec::new();
            let mut buffer = 0.0_f64;
            let mut wanted = Vec::new();
            let mut replaced = 0;

            for step in 0..seconds * 10 {
                let time = f64::from(step) * STEP;
                let now = start + Duration::from_secs_f64(time);
                if step % 10 == 0 {
                    wanted.push(state.workers);
                }

                // Peers come and go with the number of workers.
                while slots.len() < state.workers {
                    slots.push(Slot {
                        address: take_address(),
                        connecting: 1.0,
                        chunk: (0.0, 0.0),
                        measured: (0, Duration::ZERO, now),
                    });
                }

                // The indexer frees room in the buffer of 250 MB.
                let paused = self
                    .pause
                    .is_some_and(|(from, to)| (from..to).contains(&time))
                    || self
                        .saves
                        .is_some_and(|(every, takes)| time % every >= every - takes);
                let taken = match self.indexer {
                    _ if paused => 0.0,
                    Some(rate) => rate * STEP,
                    None => f64::INFINITY,
                };
                if !paused && buffer < taken {
                    state.reader_waited = Some(now);
                }
                buffer = (buffer - taken).max(0.0);
                let room = buffer < 250e6;
                state.queue_full |= !room;

                // The connection is shared fairly among the peers that send.
                let mut wants: Vec<(usize, f64)> = Vec::new();
                for (index, slot) in slots.iter_mut().enumerate() {
                    if slot.connecting > 0.0 {
                        slot.connecting -= STEP;
                        if slot.connecting <= 0.0 && self.pool[slot.address].is_none() {
                            // Dead: the connection times out, and the next
                            // address is tried.
                            slot.address = take_address();
                            slot.connecting = 5.0;
                        }
                        continue;
                    }
                    if room {
                        let speed = self.pool[slot.address].unwrap();
                        let noise = 1.0 + self.noise * (random.next() * 2.0 - 1.0);
                        wants.push((index, speed * noise));
                    }
                }
                wants.sort_by(|a, b| a.1.total_cmp(&b.1));
                let connected_slots = slots.iter().filter(|slot| slot.connecting <= 0.0).count();
                let mut left = match self.freed {
                    Some((from, link)) if time >= from => link,
                    _ => self.link,
                };
                let count = wants.len();
                let mut verdicts = Vec::new();
                for (rank, &(index, want)) in wants.iter().enumerate() {
                    #[expect(clippy::cast_precision_loss, reason = "a test needs no precision")]
                    let fair = left / (count - rank) as f64;
                    let got = want.min(fair);
                    left -= got;
                    let slot = &mut slots[index];
                    slot.chunk.0 += got * STEP;
                    slot.chunk.1 += STEP;
                    if slot.chunk.0 >= 1e6 {
                        buffer += 1e6;
                        let took = Duration::from_secs_f64(slot.chunk.1);
                        slot.chunk = (0.0, 0.0);
                        state.add_received(now, CHUNK);
                        slot.measured.0 += CHUNK;
                        slot.measured.1 += took;
                        if slot.measured.0 >= JUDGE_AFTER {
                            let (bytes, time, since) = slot.measured;
                            slot.measured = (0, Duration::ZERO, now);
                            let connected = connected_slots;
                            if let Some(reason) = state.judge(bytes, time, since, now, connected) {
                                let _ = reason;
                                verdicts.push(index);
                            }
                        }
                    }
                }

                // A peer that goes is replaced by the next address, unless
                // there are more peers than workers.
                replaced += verdicts.len();
                verdicts.sort_unstable();
                for &index in verdicts.iter().rev() {
                    if slots.len() > state.workers {
                        slots.remove(index);
                    } else {
                        slots[index] = Slot {
                            address: take_address(),
                            connecting: 1.0,
                            chunk: (0.0, 0.0),
                            measured: (0, Duration::ZERO, now),
                        };
                    }
                }
            }
            (wanted, replaced)
        }
    }

    /// `count` addresses, the share `dead` of them dead, the others between
    /// 0.1 and 1 MB/s, most of them under the minimum.
    fn pool(count: usize, dead: f64) -> Vec<Option<f64>> {
        let mut random = Random(3);
        (0..count)
            .map(|_| (random.next() > dead).then(|| 100_000.0 + random.next() * 900_000.0))
            .collect()
    }

    fn free_link() -> Model {
        Model {
            link: 100e6,
            pool: pool(200, 0.33),
            noise: 0.3,
            indexer: None,
            pause: None,
            seed: 7,
            freed: None,
            saves: None,
            asked: None,
        }
    }

    /// Runs `model` for 30 minutes with five different seeds.
    fn seeds(model: &Model) -> impl Iterator<Item = Vec<usize>> + '_ {
        (1..=5).map(move |seed| {
            Model {
                seed,
                pool: model.pool.clone(),
                ..*model
            }
            .run(1800)
        })
    }

    /// Reaches the most peers within 5 minutes, and stays at 40 or more.
    fn climbs_and_holds(wanted: &[usize]) {
        let reached = wanted.iter().position(|&count| count == WORKERS);
        assert!(reached.is_some_and(|second| second < 300), "{wanted:?}");
        let after = &wanted[reached.unwrap()..];
        assert!(after.iter().all(|&count| count >= 40), "{after:?}");
    }

    #[test]
    fn with_room_slow_peers_climb_to_the_most_and_stay() {
        seeds(&free_link()).for_each(|wanted| climbs_and_holds(&wanted));
    }

    #[test]
    fn half_the_addresses_dead_still_gives_the_most_peers() {
        for dead in [0.5, 0.7] {
            // As many addresses as the seeds give.
            let model = Model {
                pool: pool(212, dead),
                ..free_link()
            };
            seeds(&model).for_each(|wanted| climbs_and_holds(&wanted));
        }
    }

    #[test]
    fn an_indexer_pause_does_not_lose_peers() {
        let model = Model {
            pause: Some((600.0, 660.0)),
            ..free_link()
        };
        seeds(&model).for_each(|wanted| climbs_and_holds(&wanted));
    }

    #[test]
    fn a_slow_indexer_does_not_lose_peers() {
        let model = Model {
            indexer: Some(5e6),
            ..free_link()
        };
        for wanted in seeds(&model) {
            assert!(
                wanted.iter().all(|&count| count >= START_WORKERS),
                "{wanted:?}"
            );
        }
    }

    fn budgeted(blocks: usize, budget: u64, block_size: f64) -> Shared {
        use bitcoin::hashes::Hash;
        Shared {
            magic: Magic::REGTEST,
            hashes: vec![BlockHash::all_zeros(); blocks],
            state: Mutex::new(State {
                ahead_budget: budget,
                block_size: Some(block_size),
                ..State::default()
            }),
            changed: Condvar::new(),
        }
    }

    /// What a chunk of `blocks` blocks of 100 kB counts as.
    fn charge(blocks: u64) -> u64 {
        100_000 * (crate::memory::DECODED * blocks + 1)
    }

    #[test]
    fn a_chunk_is_cut_to_the_budget_and_the_reader_always_gets_one() {
        // Blocks of 100 kB: a chunk takes half the budget at most, and then
        // what is left.
        let shared = budgeted(100, 2 * charge(3), 100_000.0);
        assert_eq!(shared.take_chunk(0), Some((0, false)));
        assert_eq!(shared.lock().chunks[0], 0..3);
        assert_eq!(shared.take_chunk(1), Some((1, false)));
        assert_eq!(shared.lock().chunks[1], 3..6);
        assert_eq!(shared.lock().new_chunk(100), None, "the budget is full");

        let shared = budgeted(100, 0, 100_000.0);
        assert_eq!(shared.take_chunk(0), Some((0, false)));
        assert_eq!(shared.lock().chunks[0], 0..1, "the reader needs it");
        assert_eq!(shared.lock().new_chunk(100), None);

        let handle = Handle(Arc::new(shared));
        handle.set_ahead_bytes(charge(1) + charge(2));
        assert_eq!(handle.0.take_chunk(1), Some((1, false)));
        assert_eq!(handle.0.lock().chunks[1], 1..2, "a share of the new budget");
    }

    #[test]
    fn every_peer_has_a_chunk_however_many_share_the_budget() {
        let shared = budgeted(2000, 200 * charge(2), 100_000.0);
        shared.lock().workers = 100;
        for worker in 0..100 {
            assert!(shared.take_chunk(worker).is_some(), "worker {worker}");
        }
        let state = shared.lock();
        assert!(state.held_bytes() <= state.ahead_budget);
    }

    #[test]
    fn a_block_larger_than_expected_is_refused_without_room_unless_needed() {
        let shared = budgeted(100, 2 * charge(1), 100_000.0);
        assert_eq!(shared.take_chunk(0), Some((0, false)));
        assert_eq!(shared.take_chunk(1), Some((1, false)));
        let mut state = shared.lock();

        assert!(state.incoming(1, 1, 100_000), "as expected");
        state.arrived(1, 100_000);
        assert!(!state.incoming(1, 1, 4_000_000), "far larger");
        assert!(state.incoming(0, 0, 4_000_000), "the reader's chunk");
    }

    #[test]
    fn a_slow_next_chunk_gets_a_helper_while_there_is_new_work() {
        let shared = budgeted(1000, crate::memory::CEILING.ahead, 100_000.0);
        assert_eq!(shared.take_chunk(0), Some((0, false)));
        assert_eq!(shared.take_chunk(1), Some((1, false)));

        let long_ago = Instant::now()
            .checked_sub(2 * MIN_SLOW_AFTER)
            .expect("the machine has been up for longer");
        shared.lock().running.get_mut(&0).unwrap().since = long_ago;
        assert_eq!(shared.take_chunk(2), Some((0, true)));
        assert_eq!(shared.take_chunk(3), Some((2, false)), "one helper only");
    }

    #[test]
    fn an_abandoned_chunk_is_taken_again_when_the_budget_is_full() {
        // Chunks of one block, three of which fill the budget.
        let shared = budgeted(10, 3 * charge(1), 100_000.0);
        for index in 0..3 {
            assert_eq!(shared.take_chunk(index), Some((index, false)));
        }
        assert_eq!(
            shared.lock().new_chunk(10),
            None,
            "the later chunks fill it"
        );

        // The worker on the chunk the reader needs fails.
        shared.lock().receiving.remove(&0);
        shared.lock().running.get_mut(&0).unwrap().workers = 0;
        assert_eq!(shared.take_chunk(0), Some((0, false)), "taken again");

        // Its blocks arrive and the reader takes them: room again.
        let mut state = shared.lock();
        state.receiving.remove(&0);
        state.running.remove(&0);
        state.done.insert(0, Vec::new());
        state.next_read = 1;
        state.done.remove(&0);
        assert_eq!(state.new_chunk(10), Some(3));
    }

    #[test]
    fn a_hundred_peers_stay_on_a_full_connection() {
        for seed in 1..=12 {
            let wanted = Model {
                seed,
                asked: Some(DEFAULT_PEERS),
                ..free_link()
            }
            .run(1800);
            assert!(
                wanted.iter().all(|&count| count >= DEFAULT_PEERS),
                "{wanted:?}"
            );
        }
    }

    #[test]
    fn a_fast_indexer_with_regular_saves_still_gets_more_peers() {
        // Peers of 0.1 to 1 MB/s on a free link: the queue fills during each
        // save and empties after it.
        for (every, takes) in [(40.0, 30.0), (60.0, 50.0), (45.0, 20.0), (90.0, 60.0)] {
            for seed in 1..=12 {
                let wanted = Model {
                    seed,
                    indexer: Some(50e6),
                    saves: Some((every, takes)),
                    ..free_link()
                }
                .run(1800);
                let most = wanted.iter().copied().max().unwrap_or(0);
                assert!(
                    most >= 40,
                    "saves of {takes} s every {every} s, seed {seed}: {wanted:?}"
                );
            }
        }
    }

    #[test]
    fn a_queue_that_stays_full_holds_the_peer_count() {
        // The indexer takes far less than the peers send, so the queue of
        // downloaded blocks fills within the first minute and stays full.
        let model = Model {
            indexer: Some(2e5),
            ..free_link()
        };
        for wanted in seeds(&model) {
            let held = wanted[60];
            assert!(
                wanted[60..].iter().all(|&count| count == held),
                "{wanted:?}"
            );
        }
    }

    #[test]
    fn a_full_connection_keeps_fewer_peers_and_never_collapses() {
        // 6 MB/s, which 6 to 60 of these peers can fill.
        let model = Model {
            link: 6e6,
            ..free_link()
        };
        for wanted in seeds(&model) {
            let late = &wanted[600..];
            assert!(late.iter().all(|&count| count < WORKERS), "{late:?}");
            assert!(late.iter().all(|&count| count >= 8), "{late:?}");
        }
    }

    #[test]
    fn a_connection_that_frees_up_gets_more_peers() {
        let model = Model {
            link: 6e6,
            freed: Some((900.0, 100e6)),
            ..free_link()
        };
        for wanted in seeds(&model) {
            assert!(
                wanted[1500..].iter().all(|&count| count >= 40),
                "{wanted:?}"
            );
        }
    }

    #[test]
    fn peers_are_not_replaced_while_a_slow_indexer_saves() {
        // 5 MB/s taken, with a save of 50 s every 2 minutes, on a link of
        // 12.5 MB/s: the peers mostly wait, and share the link when they
        // fill the buffer again.
        let model = Model {
            link: 12.5e6,
            indexer: Some(5e6),
            saves: Some((120.0, 50.0)),
            ..free_link()
        };
        for seed in 1..=5 {
            let (wanted, replaced) = Model {
                seed,
                pool: model.pool.clone(),
                ..model
            }
            .run_counting(1800);
            assert!(replaced <= 10, "{replaced} replaced, {wanted:?}");
            assert!(
                wanted.iter().all(|&count| count >= START_WORKERS),
                "{wanted:?}"
            );
        }
    }

    #[test]
    fn fast_peers_on_a_full_connection_get_at_least_the_minimum() {
        // 12 MB/s, peers of 1 to 3 MB/s: under 25 fit at 0.5 MB/s each.
        let model = Model {
            link: 12e6,
            pool: (0..200)
                .map(|i| Some(1e6 + f64::from(i % 20) * 1e5))
                .collect(),
            ..free_link()
        };
        for wanted in seeds(&model) {
            let late = &wanted[600..];
            assert!(
                late.iter()
                    .all(|&count| (MIN_WORKERS..=30).contains(&count)),
                "{late:?}"
            );
        }
    }

    #[test]
    fn chunks_hold_about_a_megabyte() {
        let mut state = State {
            ahead_budget: crate::memory::CEILING.ahead,
            ..State::default()
        };
        assert_eq!(state.new_chunk(1000), Some(0), "unknown size: one block");
        assert_eq!(state.chunks[0], 0..1);

        state.add_size(16 * 200, 16);
        state.new_chunk(1000);
        assert_eq!(state.chunks[1], 1..17, "small blocks: 16");

        for _ in 0..50 {
            state.add_size(1_500_000, 1);
        }
        state.new_chunk(1000);
        assert_eq!(state.chunks[2], 17..18, "big blocks: one");

        state.add_size(250_000, 1);
        state.block_size = Some(250_000.0);
        state.new_chunk(1000);
        assert_eq!(state.chunks[3], 18..22, "in between: about 1 MB");
    }

    #[test]
    fn the_first_block_tells_the_size_and_every_block_counts() {
        let mut state = State::default();
        state.arrived(0, 1_500_000);
        // A copy of the same block, from a helper.
        state.arrived(1, 1_500_000);
        assert_eq!(state.downloaded, 3_000_000);
        assert_eq!(state.block_size, Some(1_500_000.0));
    }

    #[test]
    fn a_download_stalls_only_without_any_block() {
        let start = Instant::now();
        let mut state = State::default();
        assert_eq!(state.stalls_at(start), start + STALL_LIMIT);

        // A block of any chunk, the last one too, puts it off.
        state.arrived(0, 100);
        assert!(state.stalls_at(start) > start + STALL_LIMIT);

        // With none after it, the download is dead that long after it.
        let last = state.last_block.expect("a block");
        assert_eq!(state.stalls_at(start), last + STALL_LIMIT);
    }

    #[test]
    fn slow_means_twice_the_recent_average() {
        let mut state = State::default();
        assert_eq!(state.slow_after(), MIN_SLOW_AFTER, "nothing finished yet");

        state.add_time(Duration::from_millis(100));
        assert_eq!(state.slow_after(), MIN_SLOW_AFTER, "small blocks");

        for _ in 0..100 {
            state.add_time(Duration::from_secs(30));
        }
        assert!(state.slow_after() > Duration::from_secs(59), "big blocks");
        assert!(state.slow_after() <= Duration::from_secs(60));
    }
}
