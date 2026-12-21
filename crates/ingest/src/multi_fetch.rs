//! [`BlockSource`] that downloads from several public peers at once.
//!
//! The blocks are cut into chunks of consecutive ones. Each worker thread
//! has one peer and downloads one chunk at a time, and
//! [`MultiPeerSource::next_block`] puts the blocks back in order.
//!
//! Chunks are only handed out up to a limit ahead of the next block, which
//! bounds the memory. If the reader is waiting for a chunk that takes long, a
//! free worker downloads it as well, so a slow peer cannot hold up the others.
//! The peer that loses such a race is replaced.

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

/// Time after which another worker may join on the chunk the reader needs.
const SLOW_AFTER: Duration = Duration::from_secs(3);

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

/// Cuts the connections of a [`MultiPeerSource`] and makes it fail.
#[derive(Clone)]
pub struct Closer(Arc<Shared>);

struct Shared {
    magic: Magic,
    chunks: Vec<Vec<BlockHash>>,
    state: Mutex<State>,

    /// Signalled on every change that a worker or the reader waits for.
    changed: Condvar,
}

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

    /// Open connections, by worker.
    connections: HashMap<usize, TcpStream>,

    closed: bool,
}

/// A chunk being downloaded.
struct Running {
    workers: usize,

    /// When the last worker started on it.
    since: Instant,
}

impl MultiPeerSource {
    /// Starts to download `hashes`, in order, from `peers`.
    #[must_use]
    pub fn new(peers: Vec<SocketAddr>, magic: Magic, hashes: &[BlockHash]) -> Self {
        let shared = Arc::new(Shared {
            magic,
            chunks: hashes.chunks(CHUNK_BLOCKS).map(<[_]>::to_vec).collect(),
            state: Mutex::new(State {
                next_new: 0,
                next_read: 0,
                running: HashMap::new(),
                done: HashMap::new(),
                connections: HashMap::new(),
                closed: false,
                peers: peers.into(),
            }),
            changed: Condvar::new(),
        });

        let workers = WORKERS
            .min(shared.lock().peers.len())
            .min(shared.chunks.len());
        for worker in 0..workers {
            let shared = Arc::clone(&shared);
            thread::spawn(move || shared.work(worker));
        }

        Self {
            shared,
            current: Vec::new().into_iter(),
        }
    }

    /// Returns a handle that can stop the download from another thread.
    #[must_use]
    pub fn closer(&self) -> Closer {
        Closer(Arc::clone(&self.shared))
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

impl Closer {
    /// Stops the download.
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
            let _ = self.use_peer(worker, peer);

            let mut state = self.lock();
            state.connections.remove(&worker);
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
    fn use_peer(&self, worker: usize, peer: SocketAddr) -> Result<(), FetchError> {
        let Ok((mut stream, version)) = handshake::connect(peer, self.magic) else {
            return Err(FetchError::NoPeer);
        };

        // Pruned nodes do not have the old blocks.
        if !version.services.has(ServiceFlags::NETWORK) {
            return Err(FetchError::NoPeer);
        }

        {
            let mut state = self.lock();
            if state.closed {
                return Ok(());
            }
            let connection = stream.try_clone().map_err(bitcoin::io::Error::from)?;
            state.connections.insert(worker, connection);
        }

        while let Some(index) = self.take_chunk() {
            let result = self.download(&mut stream, index);

            let mut state = self.lock();
            if let Some(running) = state.running.get_mut(&index) {
                running.workers -= 1;
            }
            self.changed.notify_all();

            let Some(blocks) = result? else {
                return Ok(());
            };

            // Someone else may have finished it in the meantime.
            if index < state.next_read || state.done.contains_key(&index) {
                return Ok(());
            }
            state.running.remove(&index);
            state.done.insert(index, blocks);
        }

        Ok(())
    }

    /// Waits for a chunk to download, or returns `None` if there is no work
    /// left.
    fn take_chunk(&self) -> Option<usize> {
        let mut state = self.lock();

        loop {
            if state.closed || state.next_read == self.chunks.len() {
                return None;
            }

            let limit = self.chunks.len().min(state.next_read + CHUNKS_AHEAD);
            // A chunk whose worker failed, then a new one, then the one the
            // reader needs if it takes long.
            let index = state
                .oldest_abandoned()
                .or_else(|| (state.next_new < limit).then_some(state.next_new))
                .or_else(|| {
                    let running = state.running.get(&state.next_read)?;
                    (running.since.elapsed() >= SLOW_AFTER).then_some(state.next_read)
                });

            if let Some(index) = index {
                state.next_new = state.next_new.max(index + 1);
                let since = Instant::now();
                let running = state
                    .running
                    .entry(index)
                    .or_insert(Running { workers: 0, since });
                running.workers += 1;
                running.since = since;
                return Some(index);
            }

            // Wakes up by itself too, since a chunk may become slow.
            state = self
                .changed
                .wait_timeout(state, SLOW_AFTER)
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

            let state = self.lock();
            if index < state.next_read || state.done.contains_key(&index) {
                return Ok(None);
            }
        }

        Ok(Some(blocks))
    }
}

impl State {
    /// The oldest unfinished chunk that no worker is on any more.
    fn oldest_abandoned(&self) -> Option<usize> {
        self.running
            .iter()
            .filter(|(_, running)| running.workers == 0)
            .map(|(&index, _)| index)
            .min()
    }
}
