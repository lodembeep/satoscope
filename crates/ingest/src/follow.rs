//! Catches up with the network, then indexes new blocks as a peer announces
//! them.
//!
//! One async connection only listens for announcements. An announcement is
//! just a wake-up: the blocks themselves come from a new catch-up, which
//! asks for headers, so a missed announcement does no harm.
//!
//! The network has no message for a reorg. One shows up as headers that
//! leave our chain. If the peer's chain has more work, counted from the
//! headers' `bits`, the blocks that left it are rolled back. Otherwise the
//! peer is left for another one.

use std::collections::VecDeque;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bitcoin::consensus::encode::{deserialize_partial, serialize};
use bitcoin::p2p::Magic;
use bitcoin::p2p::message::{NetworkMessage, RawNetworkMessage};
use bitcoin::p2p::message_blockdata::Inventory;
use bitcoin::pow::Work;
use bitcoin::{Block, BlockHash};
use codec::primitives::Height;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::{sleep, timeout};

use crate::block_source::BlockSource;
use crate::command::EngineArgs;
use crate::engine_store::EngineStore;
use crate::fetch::{FetchError, P2pBlockSource};
use crate::handshake::{self, HandshakeError};
use crate::header_sync::{HeaderSyncError, sync_headers};
use crate::memory::{self, EngineMemory, Memory, MemoryError};
use crate::multi_fetch::{Handle, MultiPeerSource, Replaced, peers_that_fit};
use crate::peers::{self, PeersError};
use crate::rollback::{RollbackError, work_of};
use crate::store::{Store, Writer};
use crate::sync::{ResumeError, SaveTimes, SyncError, Writing, WritingNow};

/// Longest time a peer may take to answer a `getheaders` when there are other
/// peers. A good one answers with 2,000 headers in well under a second.
const HEADERS_REPLY_LIMIT: Duration = Duration::from_secs(2);

/// Pause before connecting again after the connection is lost.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// Bitcoin Core pings every 2 minutes, so a longer silence means that the
/// connection is dead.
const SILENCE_LIMIT: Duration = Duration::from_mins(5);

/// Time between two [`Event::Fetched`].
const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// Time the download speed is taken over.
const SPEED_WINDOW: Duration = Duration::from_secs(5);

/// Magic, command, payload length and checksum.
const MESSAGE_HEADER_SIZE: usize = 24;

/// Largest payload accepted, the same limit as Bitcoin Core.
const MAX_PAYLOAD_SIZE: usize = 4_000_000;

/// Error produced while following the chain.
#[derive(Debug, thiserror::Error)]
pub enum FollowError {
    /// Connecting to a peer failed.
    #[error("could not connect: {0}")]
    Connect(#[from] HandshakeError),

    /// The connection that listens for announcements was lost.
    #[error("connection lost: {0}")]
    Lost(#[from] std::io::Error),

    /// The headers could not be synced.
    #[error("could not sync headers: {0}")]
    Headers(#[from] HeaderSyncError),

    /// The databases do not fit the peer's chain, or cannot be opened.
    #[error(transparent)]
    Resume(#[from] ResumeError),

    /// The peer's chain leaves ours, but has no more work.
    #[error("the peer is on a chain with less work than ours")]
    LessWork,

    /// The blocks that left the chain could not be rolled back.
    #[error("could not roll back: {0}")]
    Rollback(#[from] RollbackError),

    /// Fetching or indexing blocks failed.
    #[error(transparent)]
    Sync(#[from] SyncError<FetchError>),

    /// The engine's folder could not be opened, read or written.
    #[error(transparent)]
    Engine(#[from] engine::Error),
}

impl FollowError {
    /// Whether connecting again can help.
    fn is_connection(&self) -> bool {
        match self {
            Self::Connect(_)
            | Self::Lost(_)
            | Self::LessWork
            | Self::Sync(SyncError::Source(_)) => true,
            Self::Headers(error) => !matches!(error, HeaderSyncError::NotOnChain { .. }),
            Self::Resume(_) | Self::Rollback(_) | Self::Sync(_) | Self::Engine(_) => false,
        }
    }
}

/// Something worth telling the user.
#[derive(Debug)]
pub enum Event<'a> {
    /// Connected to a peer, to catch up with it.
    Connected {
        /// What the peer calls itself.
        user_agent: &'a str,
        /// Height of the peer's tip, as it says.
        height: i32,
    },

    /// More headers arrived.
    Headers {
        /// Height of the last one.
        height: usize,
        /// Height of the peer's tip, as it says.
        target: i32,
    },

    /// A reorg: blocks that left the chain were rolled back.
    RolledBack {
        /// Height of the last block kept.
        height: u32,
        /// Number of blocks rolled back.
        blocks: u32,
    },

    /// The engine's folder is open, and the limit shared. Sent once, at the
    /// start of a run into it.
    Opened(EngineMemory),

    /// The engine's folder has groups made with another `CoinJoin` limit than
    /// the one asked for, and keeps them. Sent once, after
    /// [`Event::Opened`].
    CoinJoinKept {
        /// The limit asked for.
        asked: u32,
        /// The limit of the groups.
        stored: u32,
    },

    /// The memory limit holds fewer downloads at once than the peers asked
    /// for, when blocks are large. Sent once.
    FewerPeers { fit: usize, wanted: usize },

    /// Blocks are arriving. Sent a few times per second at most.
    Fetched {
        /// Height of the last block received.
        height: usize,
        /// Height of the last block to fetch.
        target: usize,
        /// Peers that blocks are downloaded from now.
        connected_peers: usize,
        /// Peers to download from, once all are connected.
        wanted_peers: usize,
        /// Blocks received during this catch-up.
        blocks: usize,
        /// Their total size in bytes.
        bytes: usize,
        /// Time since the first one was asked for.
        elapsed: Duration,
    },

    /// A peer failed or was too slow, and another one takes its place.
    PeerReplaced(&'a Replaced),

    /// What the writer is doing. Sent a few times per second.
    Indexing {
        /// The writer's state.
        now: WritingNow,
        /// Height of the last block to index.
        target: usize,
        /// Bytes per second received from all peers, over the last few
        /// seconds.
        download: u64,
    },

    /// Blocks were committed.
    Committed {
        /// Height of the last one.
        height: Height,
        /// Spent coins found in memory during this catch-up.
        hits: u64,
        /// Spent coins read from disk during this catch-up.
        misses: u64,
        /// How long each part of the save took.
        took: SaveTimes,
    },

    /// Every block the peer has, up to `last_height`, is indexed.
    UpToDate {
        /// Height of the last one.
        height: usize,
    },

    /// The connection failed and is about to be tried again.
    Retrying(&'a FollowError),
}

/// What to follow, and how.
#[derive(Debug, Clone)]
pub struct Config {
    /// Peers to use. Blocks are downloaded from several at once, and the
    /// rest comes from one of them.
    pub peers: Vec<SocketAddr>,
    /// Magic of its network.
    pub magic: Magic,
    /// Genesis block of its network.
    pub genesis: BlockHash,
    /// Most block requests in flight at once, if there is a single peer.
    pub window: usize,
    /// Peers to download from at once, at least, if there are several.
    pub min_peers: usize,
    /// Transactions per commit while catching up.
    pub batch_txs: usize,
    /// A commit is also made once this long has passed since the last one,
    /// while catching up, if it is given.
    pub save_every: Option<Duration>,
    /// Height of the last block to index, or `None` to follow the tip.
    pub last_height: Option<usize>,
    /// How much memory the sync is given.
    pub memory: Memory,
}

/// Why what was asked for makes no [`Config`].
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// A batch of no transaction was entered.
    #[error(
        "the batch must hold at least one transaction: see --batch-txs, or `batch_txs` in the file"
    )]
    EmptyBatch,
    /// No peer was asked for.
    #[error("there must be at least one peer: see --peers, or `peers` in the file")]
    NoPeers,
    /// The memory does not hold what was asked for.
    #[error(transparent)]
    Memory(#[from] MemoryError),
    /// The batch is past what this machine can count.
    #[error("the batch does not fit in this machine's addresses")]
    BatchTooBig,
    /// There is no peer to ask.
    #[error(transparent)]
    Peers(#[from] PeersError),
}

impl Config {
    /// The sync that `args` ask for in `memory_gb` of memory, which is
    /// `args.memory_gb` unless something else takes a part of that, saving
    /// also every `save_every` if it is given. The peers are looked up last,
    /// and with `seeds` that waits for the DNS.
    ///
    /// # Errors
    ///
    /// Returns an error if a setting is wrong, the memory does not hold the
    /// sync, or there is no peer.
    pub fn from_args(
        args: &EngineArgs,
        memory_gb: u64,
        save_every: Option<Duration>,
    ) -> Result<Self, SettingsError> {
        if args.batch_txs == Some(0) {
            return Err(SettingsError::EmptyBatch);
        }
        if args.peers == 0 {
            return Err(SettingsError::NoPeers);
        }
        // A batch that the memory cannot hold is refused here.
        let memory = Memory::new(memory_gb, memory::machine(), args.batch_txs)?;
        let batch_txs = usize::try_from(args.batch_txs.unwrap_or(memory.save_txs()))
            .map_err(|_| SettingsError::BatchTooBig)?;

        Ok(Self {
            peers: peers::named(&args.addr, args.network)?,
            magic: args.network.magic(),
            genesis: bitcoin::constants::genesis_block(args.network).block_hash(),
            window: args.window,
            min_peers: args.peers,
            batch_txs,
            save_every,
            last_height: args.last_height,
            memory,
        })
    }
}

/// Ends when a sync is asked to stop: Ctrl+C, or `SIGTERM` on Linux. It is
/// waited for in a tokio runtime, and from the first wait on neither ends the
/// process by itself.
pub async fn asked_to_stop() {
    tokio::select! {
        () = ctrl_c() => {}
        () = os::terminated() => {}
    }
}

/// Ends when Ctrl+C is pressed.
async fn ctrl_c() {
    if tokio::signal::ctrl_c().await.is_err() {
        // Without a handler, Ctrl+C simply ends the process.
        std::future::pending::<()>().await;
    }
}

/// What the end of a run into the engine did with the clusters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grouped {
    /// The chain is too short to group.
    TooShort,

    /// The groups already went through this block.
    Unchanged(u32),

    /// New groups.
    New {
        /// The block they go through.
        through: u32,
        /// The likely `CoinJoin`s they leave out.
        coinjoins: u64,
        /// The limit that made a transaction one.
        coinjoin_min: u32,
    },
}

/// Indexes every block the peers have into the engine's folder at `dir`,
/// made if it is not there, then each new one, until `shutdown` completes.
/// With a `last_height`, it returns once that block, or the tip if it is
/// lower, is indexed.
///
/// A lost connection is retried, with the next peer if there are several.
/// With a single one, the first connection has to succeed.
///
/// The limit entered, of [`Config::memory`], is shared by the engine
/// ([`engine::ram::split`]), and nothing else of `config.memory` is used.
///
/// `coinjoin_min` is the `CoinJoin` limit asked for, if one is: it is used
/// for a folder with no groups yet. A folder with groups keeps its own, which
/// [`Event::CoinJoinKept`] tells.
///
/// However it ends, what was appended is saved. A run that reached its
/// last height also waits for the days that have closed and groups the
/// addresses, and says what that did: `None` for a run that stopped before.
///
/// # Errors
///
/// Returns an error if a single peer refuses the first connection, the peer's
/// chain no longer holds the last indexed block, the folder cannot be
/// opened, read or written, or the limit is too small for it.
///
/// # Panics
///
/// Panics if there is no peer, or if indexing a block panics.
pub async fn follow_engine(
    config: Config,
    dir: &Path,
    coinjoin_min: Option<u32>,
    shutdown: impl Future<Output = ()>,
    mut on_event: impl FnMut(Event<'_>) + Send + 'static,
) -> Result<Option<Grouped>, FollowError> {
    let limit = config.memory.target_bytes();
    let store = EngineStore::open(dir, limit, coinjoin_min)?;
    on_event(Event::Opened(EngineMemory {
        limit,
        shares: store.shares(),
    }));
    if let (Some(asked), Some(stored)) = (coinjoin_min, store.kept_coinjoin_min()) {
        on_event(Event::CoinJoinKept { asked, stored });
    }
    // Boxed: the engine is large, and the future holds it.
    let (store, result) = Box::pin(follow_in(config, store, shutdown, on_event)).await;
    match result {
        Ok(reached) => store.end(reached),
        Err(error) => {
            // The first error is the one to tell.
            let _ = store.end(false);
            Err(error)
        }
    }
}

/// Makes the groups of the engine's folder at `dir` again, with no peer and
/// no new block: with `coinjoin_min` if one is asked for, else with the limit
/// they have.
///
/// # Errors
///
/// [`FollowError::Engine`] if the folder cannot be opened, read or written,
/// or the limit is too small for it.
pub fn regroup_engine(
    dir: &Path,
    memory: &Memory,
    coinjoin_min: Option<u32>,
) -> Result<Grouped, FollowError> {
    EngineStore::open(dir, memory.target_bytes(), coinjoin_min)?.regroup()
}

/// The loop of [`follow_engine`]. It gives the store back, and says
/// whether the run reached its last height.
async fn follow_in<S: Store>(
    config: Config,
    mut store: S,
    shutdown: impl Future<Output = ()>,
    on_event: impl FnMut(Event<'_>) + Send + 'static,
) -> (S, Result<bool, FollowError>) {
    assert!(!config.peers.is_empty(), "there is no peer to follow");

    let stop = Arc::new(Stop::default());
    let (peers, magic) = (config.peers.clone(), config.magic);
    let last_height = config.last_height;
    let mut peers = peers.iter().copied().cycle();
    let mut peer = config.peers[0];
    let several = config.peers.len() > 1;
    let hashes = match store.indexed_chain(config.genesis) {
        Ok(hashes) => hashes,
        Err(error) => return (store, Err(error)),
    };
    let mut follower = Follower {
        store,
        bits: vec![0; hashes.len()],
        hashes,
        config,
        stop: Arc::clone(&stop),
        on_event,
        said_fit: false,
    };
    tokio::pin!(shutdown);

    // Listening starts before catching up, so no block falls in between.
    let mut listener = if several {
        None
    } else {
        match Listener::connect(peer, magic).await {
            Ok(listener) => Some(listener),
            Err(error) => return (follower.store, Err(error)),
        }
    };

    loop {
        let result = if let Some(listener) = &mut listener {
            let mut task = spawn_blocking(move || {
                let result = follower.catch_up(peer);
                (follower, result)
            });
            let done = tokio::select! {
                done = &mut task => done,
                () = &mut shutdown => {
                    stop.set();
                    task.await
                }
            };
            let result;
            (follower, result) = done.expect("indexing panicked");

            if stop.is_set() {
                return (follower.store, result.map(|()| false));
            }

            match result {
                Ok(()) if last_height.is_some() => return (follower.store, Ok(true)),
                Ok(()) => tokio::select! {
                    result = listener.announcement() => result,
                    () = &mut shutdown => return (follower.store, Ok(false)),
                },
                Err(error) => Err(error),
            }
        } else {
            peer = peers.next().expect("there is a peer");
            tokio::select! {
                connected = Listener::connect(peer, magic) => connected.map(|new| listener = Some(new)),
                () = &mut shutdown => return (follower.store, Ok(false)),
            }
        };

        if let Err(error) = result {
            if !error.is_connection() {
                return (follower.store, Err(error));
            }

            (follower.on_event)(Event::Retrying(&error));
            listener = None;

            tokio::select! {
                () = sleep(RETRY_DELAY) => {}
                () = &mut shutdown => return (follower.store, Ok(false)),
            }
        }
    }
}

fn no_work() -> Work {
    Work::from_be_bytes([0; 32])
}

/// The blocking side: everything that touches the databases.
struct Follower<S, F> {
    config: Config,
    store: S,

    /// The chain as last seen, from genesis up.
    hashes: Vec<BlockHash>,

    /// The `bits` of each header in `hashes`, to weigh it against another
    /// chain. Only those above a fork are needed, and they come from the
    /// peer's headers, so the ones of indexed blocks are left at 0.
    bits: Vec<u32>,

    stop: Arc<Stop>,
    on_event: F,

    /// Whether [`Event::FewerPeers`] was sent.
    said_fit: bool,
}

impl<S: Store, F: FnMut(Event<'_>) + Send> Follower<S, F> {
    /// Work of the known chain above the block at `at`.
    fn work_above(&self, at: usize) -> Work {
        self.bits[at + 1..]
            .iter()
            .fold(no_work(), |work, &bits| work + work_of(bits))
    }

    /// Indexes every block the peer has and the index does not.
    fn catch_up(&mut self, peer: SocketAddr) -> Result<(), FollowError> {
        match self.try_catch_up(peer) {
            // Stopping cuts the connection, which is then no error.
            Err(error) if self.stop.is_set() && error.is_connection() => Ok(()),
            result => result,
        }
    }

    /// Extends the known chain with the peer's headers. Where they leave it,
    /// the peer's branch replaces ours: whether the index follows is
    /// decided by [`Follower::drop_left_blocks`].
    fn sync_headers(
        &mut self,
        stream: &mut TcpStream,
        reply_limit: Option<Duration>,
        target: i32,
    ) -> Result<(), FollowError> {
        let magic = self.config.magic;
        loop {
            let (bits, on_event) = (&mut self.bits, &mut self.on_event);
            let result = sync_headers(
                stream,
                magic,
                &mut self.hashes,
                reply_limit,
                |headers, count| {
                    bits.extend(headers.iter().map(|header| header.bits.to_consensus()));
                    on_event(Event::Headers {
                        height: count - 1,
                        target,
                    });
                },
            );
            match result {
                Ok(()) => break,
                Err(HeaderSyncError::Fork { at, headers }) => {
                    self.hashes.truncate(at + 1);
                    self.bits.truncate(at + 1);
                    self.hashes
                        .extend(headers.iter().map(bitcoin::block::Header::block_hash));
                    self.bits
                        .extend(headers.iter().map(|header| header.bits.to_consensus()));
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Rolls back the indexed blocks that left the known chain, if it has
    /// more work.
    fn drop_left_blocks(&mut self) -> Result<(), FollowError> {
        if let Some(fork) = self.store.fork(&self.hashes)? {
            let at = usize::try_from(fork.height).expect("a height fits in usize");
            if self.work_above(at) <= fork.work {
                return Err(FollowError::LessWork);
            }
            if let Some(height) = fork.too_deep {
                return Err(RollbackError::TooDeep { height }.into());
            }
            self.store.roll_back(Height(fork.height))?;
            (self.on_event)(Event::RolledBack {
                height: fork.height,
                blocks: fork.blocks,
            });
        }
        Ok(())
    }

    fn try_catch_up(&mut self, peer: SocketAddr) -> Result<(), FollowError> {
        let magic = self.config.magic;

        let (mut stream, version) = handshake::connect(peer, magic)?;
        let connection = stream.try_clone()?;
        self.stop.cut_on_stop(move || {
            // Fails only if the connection is already closed.
            let _ = connection.shutdown(Shutdown::Both);
        });
        (self.on_event)(Event::Connected {
            user_agent: &version.user_agent,
            height: version.start_height,
        });

        // With other peers to turn to, a slow one is not waited for.
        let reply_limit = (self.config.peers.len() > 1).then_some(HEADERS_REPLY_LIMIT);
        stream.set_read_timeout(reply_limit.or(Some(handshake::READ_TIMEOUT)))?;
        self.sync_headers(&mut stream, reply_limit, version.start_height)?;
        stream.set_read_timeout(Some(handshake::READ_TIMEOUT))?;

        self.drop_left_blocks()?;
        let writer = self.store.writer(self.hashes.len())?;

        let tip = self.hashes.len() - 1;
        let last = self.config.last_height.map_or(tip, |last| last.min(tip));

        let mut missing = writer.missing(&self.hashes)?.to_vec();
        missing.truncate(missing.len().saturating_sub(tip - last));
        let first_height = last + 1 - missing.len();
        let mut handle = None;
        // To change what the download holds ahead while it runs.
        let mut download = None;
        let source: Box<dyn BlockSource<Error = FetchError> + Send> = if self.config.peers.len() > 1
        {
            let wanted = self.config.min_peers.min(self.config.peers.len());
            let fit = peers_that_fit(writer.ahead_bytes());
            if fit < wanted && !self.said_fit {
                self.said_fit = true;
                (self.on_event)(Event::FewerPeers { fit, wanted });
            }
            let source = MultiPeerSource::within(
                self.config.peers.clone(),
                magic,
                &missing,
                writer.ahead_bytes(),
                self.config.min_peers,
            );
            let stop_handle = source.handle();
            self.stop.cut_on_stop(move || stop_handle.close());
            handle = Some(source.handle());
            download = Some(source.handle());
            Box::new(source)
        } else {
            let window = self.config.window;
            Box::new(P2pBlockSource::new(&mut stream, magic, missing, window))
        };

        // Fetching and committing report from two different threads.
        let on_event = Mutex::new(&mut self.on_event);
        let send = |event: Event<'_>| {
            (on_event.lock().unwrap_or_else(PoisonError::into_inner))(event);
        };

        let start = Instant::now();
        // What one peer sent: several count their own.
        let single = Arc::new(AtomicU64::new(0));
        let mut source = Progress {
            single: Arc::clone(&single),
            first_height,
            last_height: last,
            source,
            handle,
            blocks: 0,
            bytes: 0,
            start,
            last_event: start,
            on_event: send,
        };

        let writing = writer.writing();
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| report(send, &writing, last, &done, download.as_ref(), &single));

            // Set even if `run` panics, since the scope waits for the
            // reporter before passing the panic on.
            let _done = SetOnDrop(&done);
            writer.run(
                &mut source,
                self.config.batch_txs,
                self.config.save_every,
                &self.stop.flag,
                |bytes| {
                    if let Some(download) = &download {
                        download.set_ahead_bytes(bytes);
                    }
                },
                |saved| {
                    send(Event::Committed {
                        height: saved.height,
                        hits: saved.hits,
                        misses: saved.misses,
                        took: writing.now().last_save,
                    });
                },
            )
        })?;

        if !self.stop.is_set() {
            (self.on_event)(Event::UpToDate { height: last });
        }

        Ok(())
    }
}

/// Reports the writer and the download speed until `done`, also while nothing
/// arrives, during a save. The bytes come from `several` peers, or else are
/// what `single` counts of one.
fn report(
    send: impl Fn(Event<'_>),
    writing: &Writing,
    target: usize,
    done: &AtomicBool,
    several: Option<&Handle>,
    single: &AtomicU64,
) {
    let mut speed = Speed::default();
    while !done.load(Ordering::Relaxed) {
        let total = several.map_or_else(|| single.load(Ordering::Relaxed), Handle::downloaded);
        send(Event::Indexing {
            now: writing.now(),
            target,
            download: speed.at(Instant::now(), total),
        });
        std::thread::sleep(PROGRESS_INTERVAL);
    }
}

/// Reports how fast blocks arrive from `source`.
struct Progress<S, F> {
    source: S,

    /// Set if `source` uses several peers.
    handle: Option<Handle>,

    /// Height of the last block of `source`.
    last_height: usize,

    /// Height of the first block of `source`.
    first_height: usize,

    /// Bytes of the blocks handed out, for the speed from one peer.
    single: Arc<AtomicU64>,

    blocks: usize,
    bytes: usize,
    start: Instant,
    last_event: Instant,
    on_event: F,
}

impl<S, F> BlockSource for Progress<Box<S>, F>
where
    S: BlockSource + ?Sized,
    F: FnMut(Event<'_>),
{
    type Error = S::Error;

    fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
        let Some(block) = self.source.next_block()? else {
            return Ok(None);
        };

        self.blocks += 1;
        self.bytes += block.total_size();
        self.single
            .fetch_add(block.total_size() as u64, Ordering::Relaxed);

        if self.last_event.elapsed() >= PROGRESS_INTERVAL {
            self.last_event = Instant::now();

            let mut peers = (1, 1);
            if let Some(handle) = &self.handle {
                peers = (handle.connected(), handle.wanted());
                for replaced in handle.take_replaced() {
                    (self.on_event)(Event::PeerReplaced(&replaced));
                }
            }

            (self.on_event)(Event::Fetched {
                height: self.first_height + self.blocks - 1,
                target: self.last_height,
                connected_peers: peers.0,
                wanted_peers: peers.1,
                blocks: self.blocks,
                bytes: self.bytes,
                elapsed: self.start.elapsed(),
            });
        }

        Ok(Some(block))
    }
}

/// Bytes per second over the last [`SPEED_WINDOW`], from the total
/// downloaded, read now and then.
#[derive(Default)]
struct Speed {
    /// When the total was read, and what it was.
    seen: VecDeque<(Instant, u64)>,
}

impl Speed {
    /// Takes the total `bytes` at `now`, and returns the speed.
    fn at(&mut self, now: Instant, bytes: u64) -> u64 {
        self.seen.push_back((now, bytes));
        // The oldest kept is the last from before the window.
        while self
            .seen
            .get(1)
            .is_some_and(|&(at, _)| now.duration_since(at) >= SPEED_WINDOW)
        {
            self.seen.pop_front();
        }
        let &(since, before) = self.seen.front().expect("just pushed");
        let millis = now.duration_since(since).as_millis().max(1);
        let speed = u128::from(bytes - before) * 1000 / millis;

        u64::try_from(speed).unwrap_or(u64::MAX)
    }
}

/// Sets its flag when dropped.
struct SetOnDrop<'a>(&'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Tells the blocking side to stop, even while it waits for a peer.
#[derive(Default)]
struct Stop {
    flag: AtomicBool,
    cut: Mutex<Option<Box<dyn Fn() + Send>>>,
}

impl Stop {
    fn is_set(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    fn set(&self) {
        let cut = self.cut.lock().unwrap_or_else(PoisonError::into_inner);
        self.flag.store(true, Ordering::Relaxed);

        if let Some(cut) = &*cut {
            cut();
        }
    }

    /// Sets how to cut the connections in use, and does it at once if
    /// already stopped.
    fn cut_on_stop(&self, new: impl Fn() + Send + 'static) {
        let mut cut = self.cut.lock().unwrap_or_else(PoisonError::into_inner);

        if self.is_set() {
            new();
        }
        *cut = Some(Box::new(new));
    }
}

/// Listens for block announcements on its own connection and task, so that
/// no message is ever read halfway.
struct Listener {
    announced: Arc<Notify>,

    /// Holds the one listening task, and aborts it on drop.
    task: JoinSet<std::io::Error>,
}

impl Listener {
    async fn connect(peer: SocketAddr, magic: Magic) -> Result<Self, FollowError> {
        let stream = spawn_blocking(move || {
            let (stream, _version) = handshake::connect(peer, magic)?;
            stream.set_nonblocking(true)?;
            Ok::<_, FollowError>(stream)
        })
        .await
        .expect("the handshake panicked")?;

        let mut stream = tokio::net::TcpStream::from_std(stream)?;
        let announced = Arc::new(Notify::new());
        let mut task = JoinSet::new();

        task.spawn({
            let announced = Arc::clone(&announced);
            async move {
                loop {
                    if let Err(error) = listen(&mut stream, magic, &announced).await {
                        return error;
                    }
                }
            }
        });

        Ok(Self { announced, task })
    }

    /// Waits for a new block. Several announcements in a row may count as
    /// one.
    async fn announcement(&mut self) -> Result<(), FollowError> {
        tokio::select! {
            () = self.announced.notified() => Ok(()),
            Some(error) = self.task.join_next() => {
                Err(FollowError::Lost(error.expect("the listener panicked")))
            }
        }
    }
}

/// Reads one message, and handles it if it is a `ping` or announces a block.
async fn listen(
    stream: &mut tokio::net::TcpStream,
    magic: Magic,
    announced: &Notify,
) -> std::io::Result<()> {
    let mut header = [0; MESSAGE_HEADER_SIZE];
    timeout(SILENCE_LIMIT, stream.read_exact(&mut header)).await??;

    let length = u32::from_le_bytes(header[16..20].try_into().expect("4 bytes"));
    let length = usize::try_from(length).unwrap_or(usize::MAX);
    if header[..4] != magic.to_bytes() || length > MAX_PAYLOAD_SIZE {
        return Err(std::io::Error::other("invalid message header"));
    }

    let mut payload = vec![0; length];
    timeout(SILENCE_LIMIT, stream.read_exact(&mut payload)).await??;

    match &header[4..16] {
        b"ping\0\0\0\0\0\0\0\0" => {
            let (nonce, _) = deserialize_partial(&payload).map_err(std::io::Error::other)?;
            let pong = RawNetworkMessage::new(magic, NetworkMessage::Pong(nonce));
            stream.write_all(&serialize(&pong)).await?;
        }
        b"inv\0\0\0\0\0\0\0\0\0" => {
            let (items, _): (Vec<Inventory>, _) =
                deserialize_partial(&payload).map_err(std::io::Error::other)?;

            if items
                .iter()
                .any(|item| matches!(item, Inventory::Block(_) | Inventory::WitnessBlock(_)))
            {
                announced.notify_one();
            }
        }
        _ => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use bitcoin::Network;
    use bitcoin::constants::genesis_block;

    use super::*;

    struct Blocks(usize);

    impl BlockSource for Blocks {
        type Error = std::convert::Infallible;

        fn next_block(&mut self) -> Result<Option<Block>, Self::Error> {
            if self.0 == 0 {
                return Ok(None);
            }

            self.0 -= 1;
            Ok(Some(genesis_block(Network::Regtest)))
        }
    }

    #[test]
    fn the_speed_is_that_of_the_last_seconds() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut speed = Speed::default();
        assert_eq!(speed.at(at(0), 0), 0);
        assert_eq!(speed.at(at(2), 4_000_000), 2_000_000);
        assert_eq!(speed.at(at(5), 10_000_000), 2_000_000);
        // What came before the window does not count.
        assert_eq!(speed.at(at(10), 10_500_000), 100_000);
        assert_eq!(speed.at(at(15), 10_500_000), 0, "nothing arrives");
    }

    #[test]
    fn progress_counts_blocks_from_the_first_height() {
        let mut events = Vec::new();
        let long_ago = Instant::now()
            .checked_sub(PROGRESS_INTERVAL)
            .expect("the machine has been up for a few seconds");
        let mut source = Progress {
            source: Box::new(Blocks(3)),
            handle: None,
            single: Arc::default(),
            first_height: 100,
            last_height: 102,
            blocks: 0,
            bytes: 0,
            start: long_ago,
            last_event: long_ago,
            on_event: |event: Event<'_>| {
                if let Event::Fetched {
                    height,
                    blocks,
                    bytes,
                    ..
                } = event
                {
                    events.push((height, blocks, bytes));
                }
            },
        };

        source.next_block().unwrap();
        source.next_block().unwrap();
        source.last_event = long_ago;
        source.next_block().unwrap();
        assert!(source.next_block().unwrap().is_none());

        let size = genesis_block(Network::Regtest).total_size();
        assert_eq!(events, [(100, 1, size), (102, 3, 3 * size)]);
    }
}
