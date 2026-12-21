//! [`BlockSource`] that downloads from several public peers at once.
//!
//! The blocks are cut into chunks of consecutive ones. Each worker thread
//! has one peer and downloads one chunk at a time, and
//! [`MultiPeerSource::next_block`] puts the blocks back in order.
//!
//! Chunks are only handed out up to a limit ahead of the next block, which
//! bounds the memory. If the reader is waiting for a chunk that takes much
//! longer than usual, one free worker helps by downloading it as well, so a
//! slow peer cannot hold up the others. If the helper is faster, the slow
//! peer is replaced.

use std::collections::{HashMap, VecDeque};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use bitcoin::p2p::{Magic, ServiceFlags};
use bitcoin::{Block, BlockHash};

use crate::block_source::BlockSource;
use crate::fetch::{FetchError, P2pBlockSource};
use crate::handshake;

/// Blocks per chunk. Bitcoin Core also asks one peer for at most 16 blocks
/// at a time.
const CHUNK_BLOCKS: usize = 16;

/// Chunks handed out ahead of the next block, at most: 512 blocks, about
/// 1 GB of the largest ones.
const CHUNKS_AHEAD: usize = 32;

/// Peers used at once.
const WORKERS: usize = 16;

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
    chunks: Vec<Vec<BlockHash>>,
    state: Mutex<State>,

    /// Signalled on every change that a worker or the reader waits for.
    changed: Condvar,
}

#[derive(Default)]
struct State {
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

    /// Number of workers.
    workers: usize,

    /// Peers replaced since the last [`Handle::take_replaced`].
    replaced: Vec<Replaced>,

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
    Slow,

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
            chunks: hashes.chunks(CHUNK_BLOCKS).map(<[_]>::to_vec).collect(),
            state: Mutex::new(State {
                peers: peers.into(),
                ..State::default()
            }),
            changed: Condvar::new(),
        });

        let workers = WORKERS
            .min(shared.lock().peers.len())
            .min(shared.chunks.len());
        shared.lock().workers = workers;
        for worker in 0..workers {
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
            if next == self.chunks.len() {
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

    /// One worker: takes peers in turn, and downloads from each one until it
    /// fails or is too slow.
    fn work(&self, worker: usize) {
        loop {
            let peer = {
                let mut state = self.lock();
                if state.closed {
                    return;
                }
                state.peers.pop_front()
            };
            let Some(peer) = peer else {
                return;
            };

            // Any failure has the same remedy, which is another peer.
            let reason = loop {
                match self.use_peer(worker, peer) {
                    Ok(Outcome::Reconnect) => {}
                    Ok(Outcome::Finished) => break None,
                    Ok(Outcome::Slow) => break Some("too slow".to_string()),
                    Err(error) => break Some(error.to_string()),
                }
            };

            let mut state = self.lock();
            let was_connected = state.connections.remove(&worker).is_some();
            if let Some(reason) = reason
                && was_connected
                && !state.closed
            {
                state.replaced.push(Replaced { peer, reason });
            }
            // Its turn comes again once all the others were tried.
            state.peers.push_back(peer);

            if state.closed || state.next_read == self.chunks.len() {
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
                    state.running.remove(&index);
                    state.done.insert(index, blocks);
                    state.add_time(start.elapsed());
                }
                // The other worker was faster.
                _ if !is_helper => return Ok(Outcome::Slow),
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
            if state.closed || state.next_read == self.chunks.len() {
                return None;
            }

            let limit = self.chunks.len().min(state.next_read + CHUNKS_AHEAD);
            // A chunk whose worker failed, then a new one.
            let index = state
                .oldest_abandoned()
                .or_else(|| (state.next_new < limit).then_some(state.next_new));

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
        let hashes = &self.chunks[index];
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
