//! [`BlockSource`] that downloads from several public peers at once.
//!
//! Each worker thread has one peer and asks it for one chunk of consecutive
//! blocks at a time, and [`MultiPeerSource::next_block`] puts the blocks
//! back in order. A chunk holds about [`CHUNK_BYTES`] going by the recent
//! blocks: up to [`CHUNK_BLOCKS`] small ones, or a single big one, which
//! then holds up nothing but itself. Blocks are only handed out up to a
//! limit ahead of the next one, which bounds the memory.
//!
//! If the reader is waiting for a block that takes much longer than usual,
//! one free worker downloads it as well, so a slow peer cannot hold up the
//! others. If the helper is faster, the slow peer is replaced.
//!
//! Peers should each send at least [`MIN_SPEED`], which is judged once
//! they have sent enough data in large chunks to tell. A peer under it is
//! replaced. The bytes received from all peers together tell whether the
//! local connection has room: while it does, peers are added a quarter
//! more at a time, slow ones or not, and each time they are given
//! [`SETTLE_TIME`] to show up in the total. If the total did not grow by
//! at least half of [`MIN_SPEED`] since then, the connection is full, and
//! a slow peer leaves without a replacement, so that fewer peers get more
//! of it each. A peer at the speed always makes room for one more. The download starts with
//! [`START_WORKERS`] peers and keeps between [`MIN_WORKERS`] and
//! [`WORKERS`].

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

/// Blocks handed out ahead of the next one, at most: under 1 GB of the
/// largest ones (4 MB each).
const BLOCKS_AHEAD: usize = 250;

/// Peers used at once, at most.
const WORKERS: usize = 50;

/// Peers used at first.
const START_WORKERS: usize = 16;

/// Peers used at once, at least, even if they are all slow.
const MIN_WORKERS: usize = 4;

/// Speed under which a peer is replaced, in bytes per second.
pub const MIN_SPEED: f64 = 500_000.0;

/// Only chunks at least this big count toward a peer's speed. Smaller ones
/// take mostly the round trip.
const MEASURED_CHUNK: usize = 500_000;

/// Bytes of measured blocks after which a peer's speed is judged.
const JUDGE_AFTER: usize = 8_000_000;

/// Time over which the bytes received from all peers are counted.
const RATE_WINDOW: Duration = Duration::from_secs(10);

/// Time a new peer is given to show up in those bytes: to connect, send
/// its first chunks, and fill a [`RATE_WINDOW`].
const SETTLE_TIME: Duration = Duration::from_secs(20);

/// A chunk is never considered slow before this time.
const MIN_SLOW_AFTER: Duration = Duration::from_secs(3);

/// Pause of a worker whose peer failed, before it tries the next one.
const RETRY_DELAY: Duration = Duration::from_millis(500);

/// Without a new block for this long, no peer works.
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

    /// When a peer was last added, and the rate of `received` then.
    added: Option<(Instant, f64)>,

    closed: bool,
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

    /// It only helped, and lost. The rest of the chunk is still on its way,
    /// so it needs a new connection.
    Reconnect,
}

impl MultiPeerSource {
    /// Starts to download `hashes`, in order, from `peers`.
    #[must_use]
    pub fn new(peers: Vec<SocketAddr>, magic: Magic, hashes: &[BlockHash]) -> Self {
        let shared = Arc::new(Shared {
            magic,
            hashes: hashes.to_vec(),
            state: Mutex::new(State {
                peers: peers.into(),
                ..State::default()
            }),
            changed: Condvar::new(),
        });

        let threads = WORKERS
            .min(shared.lock().peers.len())
            .min(shared.hashes.len());
        {
            let mut state = shared.lock();
            state.threads = threads;
            state.workers = START_WORKERS.min(threads);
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

    /// Returns the peers replaced since the last call.
    #[must_use]
    pub fn take_replaced(&self) -> Vec<Replaced> {
        std::mem::take(&mut self.0.lock().replaced)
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
        let deadline = Instant::now() + STALL_LIMIT;
        let mut state = self.lock();

        loop {
            let next = state.next_read;
            if state.finished(self.hashes.len()) {
                return Ok(None);
            }

            if let Some(chunk) = state.done.remove(&next) {
                state.next_read += 1;
                self.changed.notify_all();
                return Ok(Some(chunk));
            }

            let left = deadline.saturating_duration_since(Instant::now());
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

        // Bytes of measured blocks, and the time they took.
        let (mut bytes, mut time) = (0, Duration::ZERO);

        while let Some((index, is_helper)) = self.take_chunk() {
            let start = Instant::now();
            let result = self.download(&mut stream, index);

            let mut state = self.lock();
            if let Some(running) = state.running.get_mut(&index) {
                running.workers -= 1;
            }
            self.changed.notify_all();

            match result? {
                Some(blocks) if !state.is_done(index) => {
                    let took = start.elapsed();
                    let size: usize = blocks.iter().map(Block::total_size).sum();
                    state.add_size(size, blocks.len());
                    state.running.remove(&index);
                    state.done.insert(index, blocks);
                    state.add_time(took);

                    state.add_received(Instant::now(), size);
                    if size >= MEASURED_CHUNK {
                        (bytes, time) = (bytes + size, time + took);
                    }
                    if bytes >= JUDGE_AFTER {
                        let verdict = state.judge(bytes, time, Instant::now());
                        self.changed.notify_all();
                        if let Some(reason) = verdict {
                            return Ok(Outcome::Slow(reason));
                        }
                        (bytes, time) = (0, Duration::ZERO);
                    }
                }
                // The other worker was faster.
                _ if !is_helper => return Ok(Outcome::Slow("too slow".to_string())),
                Some(_) => {}
                None => return Ok(Outcome::Reconnect),
            }
        }

        Ok(Outcome::Finished)
    }

    /// Waits for a chunk to download, and tells whether it is to help another
    /// worker. Returns `None` if there is no work left.
    fn take_chunk(&self) -> Option<(usize, bool)> {
        let mut state = self.lock();

        loop {
            if state.closed || state.finished(self.hashes.len()) {
                return None;
            }

            // A chunk whose worker failed, then a new one.
            let index = state
                .oldest_abandoned()
                .or_else(|| state.new_chunk(self.hashes.len()));

            if let Some(index) = index {
                state.next_new = state.next_new.max(index + 1);
                let since = Instant::now();
                state.running.insert(index, Running { workers: 1, since });
                return Some((index, false));
            }

            // Otherwise, the one the reader needs if it takes long.
            let (next, slow_after) = (state.next_read, state.slow_after());
            if let Some(running) = state.running.get_mut(&next)
                && running.workers == 1
                && running.since.elapsed() >= slow_after
            {
                running.workers += 1;
                return Some((next, true));
            }

            // Wakes up by itself too, since a chunk may become slow.
            state = self
                .changed
                .wait_timeout(state, Duration::from_secs(1))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// Downloads one chunk, or returns `None` once another worker has it.
    fn download(
        &self,
        stream: &mut TcpStream,
        index: usize,
    ) -> Result<Option<Vec<Block>>, FetchError> {
        let hashes = &self.hashes[self.lock().chunks[index].clone()];
        let mut source =
            P2pBlockSource::new(stream, self.magic, hashes.iter().copied(), CHUNK_BLOCKS);
        let mut blocks = Vec::with_capacity(hashes.len());

        while let Some(block) = source.next_block()? {
            blocks.push(block);

            if blocks.len() < hashes.len() && self.lock().is_done(index) {
                return Ok(None);
            }
        }

        Ok(Some(blocks))
    }
}

impl State {
    /// Whether the reader has every block.
    fn finished(&self, blocks: usize) -> bool {
        self.next_read == self.chunks.len()
            && self.chunks.last().map_or(0, |last| last.end) == blocks
    }

    /// Hands out the next chunk of `blocks`, if it is not too far ahead.
    fn new_chunk(&mut self, blocks: usize) -> Option<usize> {
        let start = self.chunks.last().map_or(0, |last| last.end);
        let reading = self
            .chunks
            .get(self.next_read)
            .map_or(start, |next| next.start);
        if start == blocks || start >= reading + BLOCKS_AHEAD {
            return None;
        }

        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the ratio is clamped to a small positive count"
        )]
        let len = self
            .block_size
            .map_or(CHUNK_BLOCKS, |size| (CHUNK_BYTES / size) as usize)
            .clamp(1, CHUNK_BLOCKS)
            .min(blocks - start);
        self.chunks.push(start..start + len);
        Some(self.chunks.len() - 1)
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

    /// Takes the speed of a peer, `bytes` in `time`, changes the number of
    /// workers to match, and returns why the peer should go, if it should.
    /// See the module documentation.
    fn judge(&mut self, bytes: usize, time: Duration, now: Instant) -> Option<String> {
        #[expect(clippy::cast_precision_loss, reason = "a speed needs no precision")]
        let speed = bytes as f64 / time.as_secs_f64().max(f64::MIN_POSITIVE);

        // The peers last added should have raised the total by at least half
        // the minimum, if the connection has room.
        let rate = self.rate(now);
        let settled = self
            .added
            .is_none_or(|(at, _)| now.duration_since(at) >= SETTLE_TIME);
        let full = settled
            && self
                .added
                .is_some_and(|(_, before)| rate < before + MIN_SPEED / 2.0);

        let more = if speed >= MIN_SPEED {
            1
        } else if settled && !full {
            (self.workers / 4).max(1)
        } else {
            0
        };
        if more > 0 && self.workers < self.threads {
            self.workers = (self.workers + more).min(self.threads);
            self.added = Some((now, rate));
        }

        let (speed_mb, min_mb) = (speed / 1e6, MIN_SPEED / 1e6);
        if speed >= MIN_SPEED {
            None
        } else if full && self.workers > MIN_WORKERS {
            self.workers -= 1;
            Some(format!(
                "{speed_mb:.2} MB/s, under {min_mb:.1} MB/s with the connection full: one peer fewer"
            ))
        } else if !self.peers.is_empty() {
            Some(format!("{speed_mb:.2} MB/s, under {min_mb:.1} MB/s"))
        } else {
            None
        }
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

    fn state(workers: usize) -> State {
        State {
            peers: [SocketAddr::from(([10, 0, 0, 1], 8333))].into(),
            workers,
            threads: 50,
            ..State::default()
        }
    }

    /// `rate` bytes per second received over the window that ends at `now`,
    /// in one chunk per second.
    fn receive(state: &mut State, now: Instant, rate: usize) {
        for second in (0..10).rev() {
            state.add_received(now.checked_sub(Duration::from_secs(second)).unwrap(), rate);
        }
    }

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_peer_at_the_speed_makes_room_for_one_more() {
        let mut state = state(16);
        assert_eq!(state.judge(1_000_000, SECOND, Instant::now()), None);
        assert_eq!(state.workers, 17);
    }

    #[test]
    fn slow_peers_on_a_free_connection_are_replaced_and_added_up_to_the_cap() {
        // Peers at 0.2 MB/s each, on a 12.5 MB/s connection that has room
        // for all 50: the total follows the number of peers, with a delay.
        let mut state = state(16);
        let mut now = Instant::now();
        let mut peers_before = 16;
        for _ in 0..60 {
            now += SECOND * 5;
            receive(&mut state, now, peers_before * 200_000);
            peers_before = state.workers;
            let reason = state.judge(8_000_000, SECOND * 40, now).unwrap();
            assert!(!reason.contains("fewer"), "{reason}");
        }
        assert_eq!(state.workers, 50, "the cap");
    }

    #[test]
    fn a_mixed_pool_on_a_free_connection_grows() {
        // 12 MB/s connection, 8 MB/s used. A fast peer makes room for one
        // more, which brings 1 MB/s.
        let mut state = state(16);
        let start = Instant::now();
        receive(&mut state, start, 8_000_000);
        assert_eq!(state.judge(8_000_000, SECOND * 4, start), None);
        assert_eq!(state.workers, 17);

        // A slow one, before the new one shows up in the total: replaced,
        // and no more are added yet.
        let soon = start + SECOND * 5;
        receive(&mut state, soon, 8_000_000);
        let reason = state.judge(8_000_000, SECOND * 40, soon).unwrap();
        assert!(!reason.contains("fewer"), "{reason}");
        assert_eq!(state.workers, 17);

        // After, with the total grown: replaced, and a quarter more added.
        let later = start + SECOND * 30;
        receive(&mut state, later, 9_000_000);
        let reason = state.judge(8_000_000, SECOND * 40, later).unwrap();
        assert!(!reason.contains("fewer"), "{reason}");
        assert_eq!(state.workers, 21);
    }

    #[test]
    fn a_full_connection_means_fewer_peers() {
        // 12 MB/s, all of it. A peer at the speed makes room for one more.
        let mut state = state(16);
        let start = Instant::now();
        receive(&mut state, start, 12_000_000);
        assert_eq!(state.judge(8_000_000, SECOND * 8, start), None);
        assert_eq!(state.workers, 17);

        // The total did not grow: a slow peer leaves for good.
        let later = start + SECOND * 30;
        receive(&mut state, later, 12_100_000);
        let reason = state.judge(8_000_000, SECOND * 20, later).unwrap();
        assert!(reason.contains("one peer fewer"), "{reason}");
        assert_eq!(state.workers, 16);

        // Never under the minimum.
        state.workers = MIN_WORKERS;
        let reason = state.judge(8_000_000, SECOND * 20, later).unwrap();
        assert!(!reason.contains("fewer"), "{reason}");
        assert_eq!(state.workers, MIN_WORKERS, "replaced instead");
    }

    #[test]
    fn the_rate_counts_only_the_last_seconds() {
        let mut state = State::default();
        let start = Instant::now();
        state.add_received(start, 50_000_000);
        state.add_received(start + SECOND * 5, 10_000_000);
        let rate = state.rate(start + SECOND * 12);
        assert!((rate - 1_000_000.0).abs() < 1.0, "{rate}");
    }

    #[test]
    fn chunks_hold_about_a_megabyte() {
        let mut state = State::default();
        assert_eq!(state.new_chunk(1000), Some(0), "unknown size: 16 blocks");
        assert_eq!(state.chunks[0], 0..16);

        state.add_size(16 * 200, 16);
        state.new_chunk(1000);
        assert_eq!(state.chunks[1], 16..32, "small blocks: 16");

        for _ in 0..50 {
            state.add_size(1_500_000, 1);
        }
        state.new_chunk(1000);
        assert_eq!(state.chunks[2], 32..33, "big blocks: one");

        state.add_size(250_000, 1);
        state.block_size = Some(250_000.0);
        state.new_chunk(1000);
        assert_eq!(state.chunks[3], 33..37, "in between: about 1 MB");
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
