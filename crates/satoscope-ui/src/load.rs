//! Reads the blocks of the index on a thread of its own, through the same
//! read-only [`Reader`] as `satoscope query`, so that the window never waits
//! for the disk, and follows a sync that writes meanwhile. It also reads what
//! the window asks for: the coins of the blocks in view, its scope.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bitcoin::Address;
use bitcoin::address::NetworkUnchecked;
use bitcoin::hashes::{Hash, sha256};
use codec::primitives::AddrId;
use codec::records::links::{LinksEntry, LinksValue};
use codec::records::threads::{ThreadsKey, ThreadsValue};
use engine::{Height, Reader, TxIndex};
use logs::LogError;

use crate::coins::At;
use crate::kept::{Cache, Kept};
use crate::rows::Flow;
use crate::saved::{self, Saved};
use crate::tree::{Node, Tree};

/// How often it looks for new saves.
const REFRESH: Duration = Duration::from_secs(2);

/// The most blocks of one [`Update::Blocks`], so that a long index shows up
/// piece by piece.
const BATCH: u32 = 1_000;
/// A batch also ends once it holds this many transactions, so that a scope
/// that is asked meanwhile does not wait long.
const BATCH_TXS: u32 = 20_000;
/// The transactions whose outgoing coins are looked up for one
/// [`Update::Outgoing`].
const OUTGOING_TXS: usize = 2_000;
/// The most transactions a path goes through.
pub(crate) const PATH_TXS: usize = 500;
/// The most transactions of a searched address sent at once.
const PIECE: usize = 50_000;

/// The blocks of one [`Update::Busy`], so that lines show as they are read.
const BUSY_PIECE: u32 = 16;
/// The most threads that read a scope at once.
const READERS: usize = 8;
/// While nothing is asked, as many scopes as this are read ahead of the newest
/// one.
const AHEAD_SCOPES: u64 = 4;
/// A scope that took longer than this to read is told of.
const SLOW: Duration = Duration::from_millis(500);

/// The newest blocks a saved copy leaves out, as a reorg can change them.
const UNSAVED: u32 = 100;
/// A copy is saved again once it can hold this many blocks more, or a tenth
/// more: so all that is ever written stays in proportion to the chain. It is
/// written once [`UNSAVED`] blocks have come after those it holds.
const SAVE_STEP: u32 = 1_000;

/// When copies of the map are saved.
#[derive(Debug, Clone, Copy)]
struct Marks {
    /// [`UNSAVED`].
    unsaved: u32,
    /// [`SAVE_STEP`].
    step: u32,
}

impl Marks {
    /// The block count to mark next, of an index of `blocks` of which the
    /// last copy holds `saved`. It may be more than there are yet: a sync
    /// that is followed gets there.
    fn next(self, blocks: u32, saved: u32) -> u32 {
        let step = self.step.max(saved / 10);

        saved
            .saturating_add(step)
            .max(blocks.saturating_sub(self.unsaved))
    }
}

/// What the window asks for.
#[derive(Debug)]
enum Ask {
    Scope(Range<u32>),
    /// The blocks, and how many coins of each.
    Busy(Range<u32>, usize),
    Path(At),
    Tree(At),
    Card(At),
    Search(String),
    Newer(String, At),
    Flows(Range<u32>),
    History(Vec<u32>),
    Save(Vec<u8>),
}

/// A coin a transaction of a block spends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coin {
    /// The place in the block of the transaction that spends it.
    pub tx: u32,
    /// The block height and place of the one that made it.
    pub maker: (u32, u32),
    /// Its value, in satoshis.
    pub amount: u64,
}

/// What one transaction spends of the coins another made, all of them
/// together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spend {
    /// The one that made them.
    pub maker: At,
    /// The one that spends them.
    pub spender: At,
    /// Their value, in satoshis.
    pub amount: u64,
}

/// An address on one side of a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Side {
    /// Its id in the index.
    pub id: u32,
    /// What it spent or got there, in satoshis.
    pub amount: u64,
    /// How many transactions its thread has.
    pub txs: u64,
    /// On the input side, the transactions that made the coins spent here;
    /// on the output side, those that spend what it got here. In chain order,
    /// each once.
    pub ties: Vec<At>,
}

/// The addresses of one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Card {
    pub at: At,
    pub inputs: Vec<Side>,
    pub outputs: Vec<Side>,
}

/// An address searched for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Its id in the index.
    pub id: u32,
    /// In satoshis.
    pub balance: u64,
    /// Its transactions among the blocks sent, in chain order: the first of
    /// them if there are `more`.
    pub txs: Vec<At>,
    /// True if more of them follow, as [`Update::More`].
    pub more: bool,
}

/// What the map needs of one block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// Its height.
    pub height: u32,
    /// The time of its header, or of the block before if that is later: time
    /// never runs backwards on the map.
    pub time: u32,
    /// The time of its header as it is, which can be earlier than that of the
    /// block before.
    pub clock: u32,
    /// The seconds from the time of the block before to this one's, zero for
    /// the first block.
    pub gap: u32,
    /// How many transactions it has.
    pub txs: u32,
    /// The satoshis of all its outputs, `OP_RETURN` excluded, at most
    /// [`u64::MAX`].
    pub out: u64,
    /// The coins its transactions spend, in block order.
    pub coins: Vec<Coin>,
}

/// What the loader tells the window.
#[derive(Debug, PartialEq, Eq)]
pub enum Update {
    /// The blocks that follow those already sent. It also ends a
    /// [`Update::Waiting`], with no blocks if there are no new ones.
    Blocks(Vec<Block>),
    /// The coins spent in the blocks asked with [`Loader::ask`], one list for
    /// each block, and what each of their transactions pays, `OP_RETURN`
    /// excluded, in block order.
    Scope {
        blocks: Range<u32>,
        coins: Vec<Vec<Coin>>,
        outs: Vec<Vec<u64>>,
    },
    /// The coins that `blocks` of the scope made and that are spent after the
    /// scope. They follow it, a few blocks at a time and in order.
    Outgoing {
        blocks: Range<u32>,
        coins: Vec<Spend>,
    },
    /// The coins on the ways into and out of the transaction asked with
    /// [`Loader::ask_path`], nearest first. `left_out` is how many
    /// transactions next to those of the ways it stopped short of at its
    /// limit, at least.
    Path {
        at: At,
        coins: Vec<Spend>,
        left_out: u32,
    },
    /// The blocks of a saved copy of the map, in place of all sent before:
    /// only those after them follow.
    Restored(Box<Saved>),
    /// The blocks sent so far are to be saved, the hash of the last being
    /// `hash`: give [`Map::save`](crate::map::Map::save) of it to
    /// [`Loader::save`].
    Mark { hash: [u8; 32] },
    /// The addresses of the transaction asked with [`Loader::ask_card`].
    Card(Card),
    /// What `text`, asked with [`Loader::ask_search`], stands for: `None` if
    /// it is no address or id that the index has.
    Search { text: String, found: Option<Found> },
    /// The transactions that follow those sent of the address `text` stands
    /// for, in chain order, and its balance now. After an
    /// [`Update::Search`], or asked with [`Loader::ask_newer`].
    More {
        text: String,
        balance: u64,
        txs: Vec<At>,
        /// True if more of them follow.
        more: bool,
    },
    /// The written address of `id`, as a public peer's block has it: `None`
    /// for one with no written form, such as a bare public key.
    Text { id: u32, text: Option<String> },
    /// The id of the transaction `at`, as a public peer's block has it, in
    /// the hex it is written in.
    Txid { at: At, txid: String },
    /// Why written addresses and transaction ids are not coming, or `None`
    /// once they do again.
    TextTrouble(Option<&'static str>),
    /// The addresses of each transaction of `blocks`, asked with
    /// [`Loader::ask_flows`], in chain order.
    Flows { blocks: Range<u32>, txs: Vec<Flow> },
    /// The balance of the address `id` after each of its transactions among
    /// the blocks sent, in chain order: asked with [`Loader::ask_history`].
    History { id: u32, steps: Vec<(At, u64)> },
    /// The money tree of the transaction asked with [`Loader::ask_tree`].
    Tree(Tree),
    /// Of the blocks from `start` on, asked with [`Loader::ask_busy`]: the
    /// biggest coins each spends, what each of its transactions pays, and how
    /// many coins it spends in all.
    Busy {
        start: u32,
        coins: Vec<Vec<Coin>>,
        outs: Vec<Vec<u64>>,
        all: Vec<usize>,
    },
    /// The chain changed below what was sent (a reorg): forget all of it, as
    /// it comes again.
    Reset,
    /// There is nothing to read, and why. The loader keeps looking.
    Waiting(String),
    /// How many blocks the index has, sent before those not sent yet are
    /// read, so that the window can say how far it is.
    Reading { total: u32 },
}

/// How often the loader looks whether the newer reader is made.
const REREAD_LOOK: Duration = Duration::from_millis(50);

/// What [`Reader::newer`] gave.
type Reread = Result<Option<Reader>, engine::Error>;

/// The reader the loader answers with, `None` while it has none. Take the
/// [`Arc`] and let the lock go.
pub type SharedReader = Arc<Mutex<Option<Arc<Reader>>>>;

/// The thread that reads the index. Dropping it stops the thread.
pub struct Loader {
    /// What is asked for. Dropped to stop: the thread waits on the other end.
    asks: Option<Sender<Ask>>,
    thread: Option<JoinHandle<()>>,
    reader: SharedReader,
}

impl fmt::Debug for Loader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The reader has nothing to say.
        f.debug_struct("Loader").finish_non_exhaustive()
    }
}

impl Loader {
    /// The reader this answers with, for who else reads the index: one
    /// reader holds its indexes and newest blocks once.
    #[must_use]
    pub fn reader(&self) -> SharedReader {
        Arc::clone(&self.reader)
    }

    /// Starts to read the index in `folder`, keeping what the reader holds
    /// within `ram_bytes`. `wake` is called after each update is sent.
    ///
    /// # Panics
    ///
    /// Panics if the system cannot start a thread.
    pub fn spawn(
        folder: PathBuf,
        ram_bytes: u64,
        updates: Sender<Update>,
        wake: impl Fn() + Send + 'static,
    ) -> Self {
        let marks = Marks {
            unsaved: UNSAVED,
            step: SAVE_STEP,
        };

        Self::marking(folder, ram_bytes, updates, wake, marks)
    }

    fn marking(
        folder: PathBuf,
        ram_bytes: u64,
        updates: Sender<Update>,
        wake: impl Fn() + Send + 'static,
        marks: Marks,
    ) -> Self {
        let (asks, asked) = mpsc::channel();
        let reader = SharedReader::default();
        let mut follow = Follow {
            folder,
            ram_bytes,
            updates,
            wake,
            asked,
            scope: None,
            busy: None,
            outgoing: None,
            scoped: 0,
            cache: Cache::new(ram_bytes / 4),
            ahead: None,
            timed: None,
            path: None,
            tree: None,
            card: None,
            search: None,
            flows: None,
            history: VecDeque::new(),
            marks,
            saved: 0,
            copy: None,
            tip: 0,
            reader: None,
            shared: Arc::clone(&reader),
            reread: None,
            read_next: Instant::now(),
            before: Weak::new(),
            stale: false,
            unfiltered: false,
            sent: None,
            waiting: None,
        };
        let thread = thread::Builder::new()
            .name("loader".to_owned())
            .spawn(move || follow.run())
            .expect("a thread for the loader");

        Self {
            asks: Some(asks),
            thread: Some(thread),
            reader,
        }
    }

    /// Asks for the coins spent in `blocks`, which were sent before: they
    /// come as an [`Update::Scope`]. Only the newest ask is answered.
    pub fn ask(&self, blocks: Range<u32>) {
        self.send(Ask::Scope(blocks));
    }

    /// Asks for the ways into and out of the transaction, through the whole
    /// chain: they come as an [`Update::Path`]. Only the newest ask is
    /// answered.
    pub fn ask_path(&self, at: At) {
        self.send(Ask::Path(at));
    }

    /// Writes `bytes`, which [`Map::save`](crate::map::Map::save) made for
    /// an [`Update::Mark`], as the saved copy.
    pub fn save(&self, bytes: Vec<u8>) {
        self.send(Ask::Save(bytes));
    }

    /// Asks for the addresses of the transaction: they come as an
    /// [`Update::Card`]. Only the newest ask is answered.
    pub fn ask_card(&self, at: At) {
        self.send(Ask::Card(at));
    }

    /// Asks what an address or an id (`id 1234`) stands for: it comes as an
    /// [`Update::Search`], with an [`Update::More`] for each further piece of
    /// the transactions of a very busy address. Only the newest ask is
    /// answered: an empty `text` stops the one under way.
    pub fn ask_search(&self, text: String) {
        self.send(Ask::Search(text));
    }

    /// Asks for the transactions after `after` of the address found as
    /// `text`, and its balance: they come as [`Update::More`]. In place of
    /// any other search.
    pub fn ask_newer(&self, text: String, after: At) {
        self.send(Ask::Newer(text, after));
    }

    /// Asks for the addresses of the transactions of `blocks`: they come as
    /// an [`Update::Flows`]. Only the newest ask is answered.
    pub fn ask_flows(&self, blocks: Range<u32>) {
        self.send(Ask::Flows(blocks));
    }

    /// Asks for the sizes and the `most` biggest coins of each of `blocks`,
    /// in place of those asked before: they come as [`Update::Busy`], a few
    /// blocks at a time.
    pub fn ask_busy(&self, blocks: Range<u32>, most: usize) {
        self.send(Ask::Busy(blocks, most));
    }

    /// Asks for the balances over time of the addresses `ids`, in place of
    /// those asked before: each comes as an [`Update::History`].
    pub fn ask_history(&self, ids: Vec<u32>) {
        self.send(Ask::History(ids));
    }

    /// Asks for the money tree of the transaction `at`: it comes as an
    /// [`Update::Tree`]. Only the newest ask is answered.
    pub fn ask_tree(&self, at: At) {
        self.send(Ask::Tree(at));
    }

    fn send(&self, ask: Ask) {
        if let Some(asks) = &self.asks {
            // The thread is gone only once nothing is read any more.
            let _ = asks.send(ask);
        }
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.asks = None;
        if let Some(thread) = self.thread.take() {
            // A panic of the loader was already printed.
            let _ = thread.join();
        }
    }
}

/// The last block sent.
#[derive(Debug, Clone, Copy)]
struct Sent {
    height: u32,
    hash: [u8; 32],
    time: u32,
}

/// Nobody listens any more, or the loader was dropped.
struct Stopped;

/// What the thread holds.
/// A search under way.
#[derive(Debug, Clone)]
struct Searching {
    text: String,
    /// The last transaction the window has of it, if it has any.
    after: Option<At>,
}

/// The history rows of the address searched, partly read.
struct Walking<'a> {
    addr_id: AddrId,
    rows: Box<dyn Iterator<Item = Result<(ThreadsKey, ThreadsValue), engine::Error>> + 'a>,
}

struct Follow<W> {
    folder: PathBuf,
    ram_bytes: u64,
    updates: Sender<Update>,
    wake: W,
    asked: Receiver<Ask>,
    /// The newest scope asked and not yet sent.
    scope: Option<Range<u32>>,
    /// What is left of the busy blocks asked for.
    busy: Option<(Range<u32>, usize)>,
    /// The blocks of the scope sent last whose outgoing coins are to come.
    outgoing: Option<Range<u32>>,
    /// The transactions of the scope sent last.
    scoped: u64,
    /// What has been read of blocks: by default a quarter of what the reader
    /// may take.
    cache: Cache,
    /// What to read before it is asked, and since when the newest scope is
    /// being read, with how many of its blocks were kept.
    ahead: Option<Ahead>,
    timed: Option<(Instant, usize, usize)>,
    /// The newest path asked and not yet sent.
    path: Option<At>,
    tree: Option<At>,
    /// The newest card and search asked and not yet sent.
    card: Option<At>,
    search: Option<Searching>,
    /// The newest blocks whose flows are asked and not yet sent.
    flows: Option<Range<u32>>,
    /// The addresses whose history is asked and not yet sent.
    history: VecDeque<u32>,
    marks: Marks,
    /// The blocks the last copy marked or read back holds.
    saved: u32,
    /// The bytes of the copy marked last, until enough blocks came after it.
    copy: Option<Vec<u8>>,
    /// The blocks the index had at the last look.
    tip: u32,
    reader: Option<Arc<Reader>>,
    /// The reader that answers, for the other threads.
    shared: SharedReader,
    /// The reader of a newer save while it is made, and since when.
    reread: Option<(Receiver<Reread>, Instant)>,
    /// When the next one may start.
    read_next: Instant,
    /// The reader before this one, for as long as anything holds it.
    before: Weak<Reader>,
    /// Whether the newest save does not fit beside the reader, so what is
    /// shown is older.
    stale: bool,
    /// Whether the reader still has to read its filters.
    unfiltered: bool,
    sent: Option<Sent>,
    /// Why nothing can be read, as last sent.
    waiting: Option<String>,
}

impl<W: Fn()> Follow<W> {
    fn run(&mut self) {
        while self.look().is_ok() {
            if self.wait_for_asks().is_err() {
                break;
            }
        }
    }

    /// Answers what is asked until it is time to look again.
    fn wait_for_asks(&mut self) -> Result<(), Stopped> {
        let again = Instant::now() + REFRESH;
        loop {
            let mut left = again.saturating_duration_since(Instant::now());
            if self.reread.is_some() {
                left = left.min(REREAD_LOOK);
            }
            match self.asked.recv_timeout(left) {
                Ok(ask) => self.note(ask),
                Err(RecvTimeoutError::Timeout) if Instant::now() >= again => return Ok(()),
                Err(RecvTimeoutError::Timeout) => {
                    if self.take_reread()? {
                        return Ok(());
                    }
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => return Err(Stopped),
            }
            if let Some(reader) = self.reader.take() {
                let answered = self.answer(&reader);
                self.reader = Some(reader);
                match answered {
                    Ok(()) => {}
                    Err(Failed::Stopped) => return Err(Stopped),
                    // The next look sees what is wrong, and it is read again.
                    Err(Failed::Read(_)) => return Ok(()),
                }
            }
        }
    }

    /// Notes what is asked: the newest of each kind counts.
    fn note(&mut self, ask: Ask) {
        match ask {
            Ask::Scope(blocks) => {
                // A scope is asked for a view that is busy no more.
                self.busy = None;
                self.scope = Some(blocks);
                self.outgoing = None;
                self.ahead = None;
            }
            Ask::Path(at) => self.path = Some(at),
            Ask::Tree(at) => self.tree = Some(at),
            Ask::Card(at) => self.card = Some(at),
            Ask::Search(text) => {
                self.search = (!text.trim().is_empty()).then_some(Searching { text, after: None });
            }
            Ask::Newer(text, after) => {
                self.search = Some(Searching {
                    text,
                    after: Some(after),
                });
            }
            Ask::Busy(blocks, most) => {
                self.busy = Some((blocks, most));
                self.ahead = None;
            }
            Ask::Flows(blocks) => self.flows = Some(blocks),
            Ask::History(ids) => self.history = ids.into(),
            Ask::Save(bytes) => self.copy = Some(bytes),
        }
    }

    /// Sends what is asked and not sent yet, the outgoing coins of a scope
    /// last. What cannot be read stays asked. Also how the thread learns to
    /// stop while it reads.
    fn answer(&mut self, reader: &Reader) -> Result<(), Failed> {
        // The rows of the search under way, kept from one piece to the next.
        let mut walk = None;
        loop {
            match self.asked.try_recv() {
                Ok(ask) => {
                    if matches!(ask, Ask::Search(_) | Ask::Newer(..)) {
                        walk = None;
                    }
                    self.note(ask);
                    continue;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return Err(Failed::Stopped),
            }
            self.write_copy();
            // Only what was sent: the rest went with a reorg, or is to come.
            let Some(sent) = self.sent.map(|sent| sent.height + 1) else {
                return Ok(());
            };
            if let Some(at) = self.path {
                let walk = path(reader, at, PATH_TXS, sent)?;
                let left_out = walk.left_out_txs();
                let coins = walk.coins;
                self.send(Update::Path {
                    at,
                    coins,
                    left_out,
                })?;
                self.path = None;
            } else if let Some(at) = self.tree {
                let tree = tree(reader, at, PATH_TXS, sent)?;
                self.send(Update::Tree(tree))?;
                self.tree = None;
            } else if let Some(at) = self.card {
                let card = card(reader, at, sent)?;
                self.send(Update::Card(card))?;
                self.card = None;
            } else if let Some(blocks) = self.scope.clone().filter(|blocks| blocks.end <= sent) {
                self.scope_of(reader, blocks)?;
            } else if let Some(blocks) = self.flows.clone().filter(|blocks| blocks.end <= sent) {
                let txs = flows(reader, blocks.clone())?;
                self.send(Update::Flows { blocks, txs })?;
                self.flows = None;
            } else if let Some(&id) = self.history.front() {
                let steps = history(reader, AddrId(id), sent)?;
                self.send(Update::History { id, steps })?;
                self.history.pop_front();
            } else if let Some(rest) = self.outgoing.clone().filter(|rest| rest.end <= sent) {
                self.later_of(reader, rest, sent)?;
            } else if let Some((blocks, most)) =
                self.busy.clone().filter(|(blocks, _)| blocks.end <= sent)
            {
                // Read in pieces: whatever else is asked goes between them.
                self.busy_of(reader, blocks, most)?;
            } else if let Some(search) = self.search.clone() {
                // Last, so that the view does not wait for a long history.
                let found = piece(reader, &mut walk, &search, PIECE, sent)?;
                let next = found
                    .as_ref()
                    .filter(|found| found.more)
                    .and_then(|found| found.txs.last())
                    .map(|&after| Searching {
                        text: search.text.clone(),
                        after: Some(after),
                    });
                self.send(told(search, found))?;
                if next.is_none() {
                    walk = None;
                }
                self.search = next;
            } else if !self.read_ahead(reader, sent)? {
                return Ok(());
            }
        }
    }

    /// Sends the scope of `blocks`, reading those not kept.
    fn scope_of(&mut self, reader: &Reader, blocks: Range<u32>) -> Result<(), Failed> {
        let started = Instant::now();
        let lacking = self.cache.lacks(blocks.clone(), false);
        let had = blocks.len() - lacking.len();
        for (height, kept) in in_parallel(&lacking, |heights| read_kept(reader, heights))? {
            self.cache.put(height, kept, &blocks);
        }
        let mut coins = Vec::with_capacity(blocks.len());
        let mut outs = Vec::with_capacity(blocks.len());
        for height in blocks.clone() {
            let kept = self
                .cache
                .get(height)
                .ok_or(engine::Error::from(LogError::Reorged))?;
            coins.push(kept.coins.clone());
            outs.push(kept.outs.clone());
        }
        self.scoped = outs.iter().map(|txs| txs.len() as u64).sum();
        self.send(Update::Scope {
            blocks: blocks.clone(),
            coins,
            outs,
        })?;
        self.timed = Some((started, had, blocks.len()));
        self.scope = None;
        self.outgoing = Some(blocks);

        Ok(())
    }

    /// Sends the first few of the busy blocks asked for, with the `most`
    /// biggest coins of each.
    fn busy_of(&mut self, reader: &Reader, blocks: Range<u32>, most: usize) -> Result<(), Failed> {
        let end = blocks.end.min(blocks.start.saturating_add(BUSY_PIECE));
        let piece = blocks.start..end;
        let lacking = self.cache.lacks(piece.clone(), false);
        for (height, kept) in in_parallel(&lacking, |heights| read_kept(reader, heights))? {
            self.cache.put(height, kept, &piece);
        }
        let (mut coins, mut outs, mut all) = (Vec::new(), Vec::new(), Vec::new());
        for height in piece {
            let kept = self
                .cache
                .get(height)
                .ok_or(engine::Error::from(LogError::Reorged))?;
            // One line for all a transaction spends of another's.
            let mut of = kept.coins.clone();
            of.sort_unstable_by_key(|coin| (coin.tx, coin.maker));
            of.dedup_by(|next, first| {
                let same = (next.tx, next.maker) == (first.tx, first.maker);
                if same {
                    first.amount = first.amount.saturating_add(next.amount);
                }
                same
            });
            all.push(of.len());
            if of.len() > most {
                of.select_nth_unstable_by_key(most, |coin| std::cmp::Reverse(coin.amount));
                of.truncate(most);
            }
            coins.push(of);
            outs.push(kept.outs.clone());
        }
        self.send(Update::Busy {
            start: blocks.start,
            coins,
            outs,
            all,
        })?;
        self.busy = (end < blocks.end).then_some((end..blocks.end, most));

        Ok(())
    }

    /// Sends the next of the coins that the blocks of `rest`, the last of a
    /// scope, made and that are spent after it, or reads some of them.
    fn later_of(&mut self, reader: &Reader, rest: Range<u32>, sent: u32) -> Result<(), Failed> {
        let cache = &self.cache;
        let read = |height: &u32| cache.get(*height).is_some_and(|kept| kept.later.is_some());
        let end = rest
            .clone()
            .find(|height| !read(height))
            .unwrap_or(rest.end);
        // A scope of no blocks has nothing to read, and is answered.
        if end == rest.start && end < rest.end {
            let lacking = self.cache.lacks(rest.clone(), true);
            let lacking = self.some_of(reader, &lacking)?;
            let found = in_parallel(&lacking, |heights| read_later(reader, heights, sent))?;
            for (height, later) in found {
                // Kept, unless the scope's own reading was cut off.
                if self.cache.get(height).is_none() {
                    for (height, kept) in read_kept(reader, &[height])? {
                        self.cache.put(height, kept, &rest);
                    }
                }
                self.cache.set_later(height, later);
            }
            return Ok(());
        }
        let coins = (rest.start..end)
            .filter_map(|height| self.cache.get(height)?.later.as_ref())
            .flatten()
            .filter(|spend| spend.spender.0 >= rest.end)
            .copied()
            .collect();
        self.send(Update::Outgoing {
            blocks: rest.start..end,
            coins,
        })?;
        self.outgoing = (end < rest.end).then_some(end..rest.end);
        if self.outgoing.is_none() {
            if let Some((started, had, blocks)) = self.timed.take() {
                let took = started.elapsed();
                if took > SLOW {
                    eprintln!(
                        "satoscope-ui: {blocks} blocks read in {:.1} s, {had} of them from memory",
                        took.as_secs_f64()
                    );
                }
            }
            self.ahead = Some(Ahead {
                next: rest.end,
                left: AHEAD_SCOPES * self.scoped,
                bytes: 0,
            });
        }

        Ok(())
    }

    /// The first of `heights` that hold enough transactions for every thread
    /// to read [`OUTGOING_TXS`].
    fn some_of(&self, reader: &Reader, heights: &[u32]) -> Result<Vec<u32>, engine::Error> {
        let most = OUTGOING_TXS * readers();
        let mut held = 0;
        let mut some = Vec::new();
        for &height in heights {
            if held >= most {
                break;
            }
            held += match self.cache.get(height) {
                Some(kept) => kept.outs.len(),
                None => reader
                    .links_block(Height(height))?
                    .map_or(0, |txs| txs.len()),
            };
            some.push(height);
        }

        Ok(some)
    }

    /// Reads some of the blocks after the newest scope, so that the scope that
    /// follows finds them. False once there is no more to do.
    fn read_ahead(&mut self, reader: &Reader, sent: u32) -> Result<bool, Failed> {
        let Some(mut ahead) = self.ahead.take() else {
            return Ok(false);
        };
        // Half the room at most, so that what is in view stays.
        if ahead.next >= sent || ahead.left == 0 || ahead.bytes >= self.cache.room() / 2 {
            return Ok(false);
        }
        let coming: Vec<u32> = (ahead.next..sent.min(ahead.next + BATCH)).collect();
        let some = self.some_of(reader, &coming)?;
        let Some(&last) = some.last() else {
            return Ok(false);
        };
        let lacking = self.cache.lacks(ahead.next..last + 1, true);
        let kept = in_parallel(&lacking, |heights| read_kept(reader, heights))?;
        let later = in_parallel(&lacking, |heights| read_later(reader, heights, sent))?;
        for (height, kept) in kept {
            ahead.left = ahead.left.saturating_sub(kept.outs.len() as u64);
            ahead.bytes += (kept.coins.len() * 2 * size_of::<Spend>()) as u64;
            self.cache.put(height, kept, &(ahead.next..last + 1));
        }
        for (height, later) in later {
            self.cache.set_later(height, later);
        }
        ahead.next = last + 1;
        self.ahead = Some(ahead);

        Ok(true)
    }

    /// Takes in what was saved since the last look, and sends what is new.
    fn look(&mut self) -> Result<(), Stopped> {
        self.take_reread()?;
        self.read_filters();
        // A reader that was given up may still be held: never a third.
        if self.reader.is_none() && self.before.strong_count() > 0 {
            return Ok(());
        }
        let reader = match self.reader.take() {
            Some(reader) => {
                self.start_reread(&reader);
                reader
            }
            None => match open(&self.folder, self.ram_bytes) {
                Ok(reader) => {
                    let reader = Arc::new(reader);
                    self.share(Some(&reader));
                    reader
                }
                Err(error) => return self.wait(error),
            },
        };

        match self.follow(&reader).and_then(|()| self.answer(&reader)) {
            Ok(()) => self.reader = Some(reader),
            Err(Failed::Stopped) => return Err(Stopped),
            // The chain changed while it was read: the next look sees how.
            Err(Failed::Read(engine::Error::Logs(LogError::Reorged))) => {
                self.reader = Some(reader);
            }
            // It is given up, for the others too, and opened again once they
            // have let it go.
            Err(Failed::Read(error)) => {
                self.before = Arc::downgrade(&reader);
                self.share(None);
                return self.wait(error.to_string());
            }
        }

        Ok(())
    }

    /// Starts to make the reader of a newer save on a thread of its own, so
    /// that what is asked is answered meanwhile. One at a time, and none
    /// while the one before the last is still held: there are never more
    /// than two.
    fn start_reread(&mut self, reader: &Arc<Reader>) {
        if self.reread.is_some()
            || Instant::now() < self.read_next
            || self.before.strong_count() > 0
        {
            return;
        }
        let (made, coming) = mpsc::channel();
        let old = Arc::clone(reader);
        // Without the thread, the next look tries again.
        let started = thread::Builder::new()
            .name("reread".to_owned())
            .spawn(move || {
                let newer = old.newer();
                drop(old);
                let _ = made.send(newer);
            });
        if started.is_ok() {
            self.reread = Some((coming, Instant::now()));
        }
    }

    /// Takes the reader made of a newer save, if it is there, and says
    /// whether it is to be followed at once.
    fn take_reread(&mut self) -> Result<bool, Stopped> {
        let Some((coming, since)) = &self.reread else {
            return Ok(false);
        };
        let made = match coming.try_recv() {
            Ok(made) => Some(made),
            Err(TryRecvError::Empty) => return Ok(false),
            Err(TryRecvError::Disconnected) => None,
        };
        // As long a pause as it took, so that a running sync has the disk
        // half of the time at least.
        self.read_next = Instant::now() + since.elapsed();
        self.reread = None;
        match made {
            Some(Ok(Some(newer))) => {
                let newer = Arc::new(newer);
                self.before = self.reader.as_ref().map_or_else(Weak::new, Arc::downgrade);
                self.share(Some(&newer));
                self.reader = Some(Arc::clone(&newer));
                self.unfiltered = true;
                self.read_filters();
                self.stale = false;

                Ok(true)
            }
            Some(Ok(None)) => Ok(false),
            Some(Err(
                error
                @ (engine::Error::Ram(_) | engine::Error::Tables(sorted::Error::Share { .. })),
            )) => {
                self.stale = true;
                self.wait(format!(
                    "new blocks are not shown: they do not fit in the RAM beside what is read: {error}"
                ))?;

                Ok(false)
            }
            // It is opened again, and says what is wrong if it cannot be.
            Some(Err(_)) | None => {
                self.before = self.reader.as_ref().map_or_else(Weak::new, Arc::downgrade);
                self.share(None);
                self.reader = None;

                Ok(true)
            }
        }
    }

    /// Reads the filters of a newer reader, once the one before it is gone
    /// and they fit. Answers are right without them.
    fn read_filters(&mut self) {
        if !self.unfiltered || self.before.strong_count() > 0 {
            return;
        }
        if let Some(reader) = &self.reader {
            self.unfiltered = false;
            if let Err(error) = reader.read_filters() {
                eprintln!("some of the index is read more slowly: {error}");
            }
        }
    }

    fn share(&self, reader: Option<&Arc<Reader>>) {
        *self.shared.lock().unwrap_or_else(PoisonError::into_inner) = reader.map(Arc::clone);
    }

    /// Writes the marked copy, once the newest blocks it leaves out are in
    /// the index: a reorg that goes below them is seen first.
    fn write_copy(&mut self) {
        if self.tip >= self.saved.saturating_add(self.marks.unsaved)
            && let Some(bytes) = self.copy.take()
            && let Err(error) = saved::write(&self.folder, &bytes)
        {
            // Nothing is lost: the next launch reads the index.
            eprintln!("the map was not saved: {error}");
        }
    }

    /// Sends the blocks of `reader` that were not sent, after a
    /// [`Update::Reset`] if the last one sent is not in it any more.
    fn follow(&mut self, reader: &Reader) -> Result<(), Failed> {
        let blocks = reader.tip()?.map_or(0, |tip| tip.0 + 1);
        self.tip = blocks;
        if let Some(sent) = self.sent {
            let now = reader.block(Height(sent.height))?;
            if now.is_none_or(|now| now.hash != sent.hash) {
                self.send(Update::Reset)?;
                self.sent = None;
                self.scope = None;
                self.busy = None;
                self.outgoing = None;
                self.cache.clear();
                self.ahead = None;
                self.path = None;
                self.card = None;
                self.tree = None;
                self.search = None;
                self.flows = None;
                self.history.clear();
                self.saved = 0;
                self.copy = None;
            }
        }
        if blocks == 0 {
            self.wait("the index has no blocks yet".to_owned())?;
            return Ok(());
        }
        let first = self.sent.is_none();
        if first {
            self.restore(reader, blocks)?;
        }

        let mut next = self.sent.map_or(0, |sent| sent.height + 1);
        let mark = self.marks.next(blocks, self.saved);
        // What each save of a running sync adds is read at once: it is not
        // told, or the bar would flash over the map.
        if next < blocks && (first || blocks - next > BATCH) {
            self.send(Update::Reading { total: blocks })?;
        }
        while next < blocks {
            // What is asked does not wait for the whole chain.
            self.answer(reader)?;
            // A batch ends where the copy is to be saved.
            let end = if next < mark {
                blocks.min(mark)
            } else {
                blocks
            };
            let (batch, last) = read(reader, next..end.min(next + BATCH), self.sent)?;
            next += u32::try_from(batch.len()).unwrap_or(BATCH);
            self.cache.add(&batch);
            self.send(Update::Blocks(batch))?;
            self.sent = last;
            if !self.stale {
                self.waiting = None;
            }
            if let Some(last) = last.filter(|_| next == mark) {
                self.send(Update::Mark { hash: last.hash })?;
                self.saved = next;
            }
        }
        if !self.stale && self.waiting.take().is_some() {
            self.send(Update::Blocks(Vec::new()))?;
        }

        Ok(())
    }

    /// Sends the saved copy of the map, if there is one of the first of the
    /// `blocks` of the index.
    fn restore(&mut self, reader: &Reader, blocks: u32) -> Result<(), Failed> {
        self.saved = 0;
        let Some(saved) = saved::read(&self.folder) else {
            return Ok(());
        };
        // With more room than it was made with, arcs it lacks may now fit.
        let lacks = saved.folds.dropped_before().is_some() && self.ram_bytes > saved.room;
        let count = saved.blocks();
        let Some(last) = saved.blocks.last().filter(|_| count <= blocks && !lacks) else {
            return Ok(());
        };
        let time = last.time;
        let height = count - 1;
        let record = reader.block(Height(height))?;
        if record.is_none_or(|record| record.hash != saved.hash) {
            return Ok(());
        }
        let hash = saved.hash;
        self.send(Update::Restored(Box::new(saved)))?;
        self.sent = Some(Sent { height, hash, time });
        self.saved = count;

        Ok(())
    }

    /// Says why nothing can be read, once for each reason.
    fn wait(&mut self, why: String) -> Result<(), Stopped> {
        if self.waiting.as_ref() != Some(&why) {
            self.send(Update::Waiting(why.clone()))?;
            self.waiting = Some(why);
        }

        Ok(())
    }

    fn send(&self, update: Update) -> Result<(), Stopped> {
        self.updates.send(update).map_err(|_| Stopped)?;
        (self.wake)();

        Ok(())
    }
}

/// Why [`Follow::follow`] ended early.
enum Failed {
    Stopped,
    Read(engine::Error),
}

impl From<engine::Error> for Failed {
    fn from(error: engine::Error) -> Self {
        Self::Read(error)
    }
}

impl From<Stopped> for Failed {
    fn from(Stopped: Stopped) -> Self {
        Self::Stopped
    }
}

/// Opens the index, or says why not.
fn open(folder: &Path, ram_bytes: u64) -> Result<Reader, String> {
    if !engine::is_engine_folder(folder) {
        return Err(format!("there is no index at {}", folder.display()));
    }

    Reader::open(folder, ram_bytes)
        .map_err(|error| format!("could not open the index {}: {error}", folder.display()))
}

/// The coins spent by the transactions of `spenders`, in chain order and each
/// there once, that `keep` wants by their maker, one for each maker.
fn spent_by(
    reader: &Reader,
    spenders: &[At],
    keep: impl Fn(At) -> bool,
) -> Result<Vec<Spend>, engine::Error> {
    let mut rows = Vec::with_capacity(spenders.len());
    for block in spenders.chunk_by(|a, b| a.0 == b.0) {
        let height = Height(block[0].0);
        if let [(_, tx)] = block {
            rows.extend(reader.sources_each([(height, TxIndex(*tx))], |sources| sources)?);
        } else {
            let all = reader.sources_block(height)?;
            let mut all = all.ok_or(LogError::Reorged)?;
            rows.extend(
                block
                    .iter()
                    .map(|&(_, tx)| all.get_mut(tx as usize).map(std::mem::take)),
            );
        }
    }
    let mut spends = Vec::new();
    for (&spender, sources) in spenders.iter().zip(rows) {
        let mut made: Vec<_> = sources
            .ok_or(LogError::Reorged)?
            .into_iter()
            .map(|source| {
                let maker = (source.made.height.0, source.made.tx_index.0);
                (maker, source.amount)
            })
            .filter(|&(maker, _)| keep(maker))
            .collect();
        made.sort_unstable_by_key(|&(maker, _)| maker);
        spends.extend(made.chunk_by(|a, b| a.0 == b.0).map(|coins| {
            Spend {
                maker: coins[0].0,
                spender,
                amount: coins
                    .iter()
                    .fold(0u64, |sum, &(_, amount)| sum.saturating_add(amount)),
            }
        }));
    }

    Ok(spends)
}

/// The transactions below `end` that spend coins of `maker`, which has the row
/// `links`, added to `spenders`.
macro_rules! add_spenders {
    ($reader:expr, $maker:expr, $links:expr, $end:expr, $spenders:expr) => {
        for output in &$links.outputs {
            let (height, tx) = $maker;
            for (_, by) in $reader.spends(output.addr_id, Height(height), TxIndex(tx))? {
                if by.height.0 < $end {
                    $spenders.push((by.height.0, by.tx_index.0));
                }
            }
        }
    };
}

/// Blocks read ahead of the newest scope.
struct Ahead {
    /// The first one not read.
    next: u32,
    /// The transactions still to read.
    left: u64,
    /// The bytes read ahead take, about.
    bytes: u64,
}

/// How many threads read at once: a quarter of the cores, as the sync has
/// work of its own.
fn readers() -> usize {
    let cores = thread::available_parallelism().map_or(1, std::num::NonZero::get);

    (cores / 4).clamp(1, READERS)
}

/// What `work` finds of `heights`, given to it in parts, each on a thread of
/// its own.
fn in_parallel<T: Send>(
    heights: &[u32],
    work: impl Fn(&[u32]) -> Result<Vec<T>, engine::Error> + Sync,
) -> Result<Vec<T>, engine::Error> {
    let part = heights.len().div_ceil(readers()).max(1);
    if heights.len() <= part {
        return work(heights);
    }

    thread::scope(|scope| {
        let parts: Vec<_> = heights
            .chunks(part)
            .map(|heights| scope.spawn(|| work(heights)))
            .collect();
        let mut found = Vec::with_capacity(heights.len());
        for part in parts {
            let part = part
                .join()
                .unwrap_or_else(|why| std::panic::resume_unwind(why));
            found.extend(part?);
        }

        Ok(found)
    })
}

/// What the blocks at `heights` spend and pay.
fn read_kept(reader: &Reader, heights: &[u32]) -> Result<Vec<(u32, Kept)>, engine::Error> {
    heights
        .iter()
        .map(|&height| {
            let (coins, outs) = block_coins(reader, height)?;
            let kept = Kept {
                coins,
                outs,
                later: None,
            };
            Ok((height, kept))
        })
        .collect()
}

/// For each block at `heights`, the coins it made that blocks after it and
/// below `end` spend.
fn read_later(
    reader: &Reader,
    heights: &[u32],
    end: u32,
) -> Result<Vec<(u32, Vec<Spend>)>, engine::Error> {
    let mut spenders = Vec::new();
    for &height in heights {
        let links = reader.links_block(Height(height))?;
        let links = links.ok_or(LogError::Reorged)?;
        for (tx, links) in (0..).zip(&links) {
            add_spenders!(reader, (height, tx), links, end, spenders);
        }
    }
    spenders.sort_unstable();
    spenders.dedup();
    let asked: HashSet<u32> = heights.iter().copied().collect();
    let coins = spent_by(reader, &spenders, |(height, _)| asked.contains(&height))?;
    let mut later: HashMap<u32, Vec<Spend>> = HashMap::new();
    for spend in coins {
        if spend.spender.0 > spend.maker.0 {
            later.entry(spend.maker.0).or_default().push(spend);
        }
    }

    Ok(heights
        .iter()
        .map(|&height| (height, later.remove(&height).unwrap_or_default()))
        .collect())
}

/// What a walk from a transaction finds.
struct Walk {
    /// The coins on the ways into and out of it, nearest first.
    coins: Vec<Spend>,
    /// The transactions they touch, it first, then nearest first.
    txs: Vec<At>,
    /// For each of those, how many of the coins it spends and how many of its
    /// that are spent the walk leaves out at its limit.
    left_out: HashMap<At, (u32, u32)>,
    /// The transactions next to those of `txs` that the limit leaves out.
    beyond: HashSet<At>,
}

impl Walk {
    /// How many transactions the limit left out, at least.
    fn left_out_txs(&self) -> u32 {
        u32::try_from(self.beyond.len()).unwrap_or(u32::MAX)
    }
}

/// The ways into and out of `at`: back through what was spent to make it, and
/// on through what spends it, in the blocks below `end`. They touch `most`
/// transactions at most.
fn path(reader: &Reader, at: At, most: usize, end: u32) -> Result<Walk, engine::Error> {
    let mut walk = Walk {
        coins: Vec::new(),
        txs: vec![at],
        left_out: HashMap::new(),
        beyond: HashSet::new(),
    };
    let mut touched = HashSet::from([at]);
    let mut seen = HashSet::from([(at, false), (at, true)]);
    let mut queue = VecDeque::from([(at, false), (at, true)]);
    while let Some((here, onward)) = queue.pop_front() {
        let found = if onward {
            let Some(links) = reader.links(Height(here.0), TxIndex(here.1))? else {
                continue;
            };
            let mut spenders = Vec::new();
            add_spenders!(reader, here, links, end, spenders);
            spenders.sort_unstable();
            spenders.dedup();
            spent_by(reader, &spenders, |maker| maker == here)?
        } else if reader.links(Height(here.0), TxIndex(here.1))?.is_some() && here.0 < end {
            spent_by(reader, &[here], |_| true)?
        } else {
            continue;
        };
        for coin in found {
            let other = if onward { coin.spender } else { coin.maker };
            if !touched.contains(&other) {
                if touched.len() >= most {
                    let left_out = walk.left_out.entry(here).or_default();
                    let side = if onward {
                        &mut left_out.1
                    } else {
                        &mut left_out.0
                    };
                    *side = side.saturating_add(1);
                    walk.beyond.insert(other);
                    continue;
                }
                touched.insert(other);
                walk.txs.push(other);
            }
            walk.coins.push(coin);
            if seen.insert((other, onward)) {
                queue.push_back((other, onward));
            }
        }
    }

    Ok(walk)
}

/// The money tree of `at` in the blocks below `end`: its walk, and what each
/// transaction of it spends, pays and keeps unspent. It has none if `at` is
/// not in those blocks.
fn tree(reader: &Reader, at: At, most: usize, end: u32) -> Result<Tree, engine::Error> {
    let mut tree = Tree {
        at,
        nodes: Vec::new(),
        coins: Vec::new(),
        beyond: 0,
        spends: Vec::new(),
        pays: Vec::new(),
    };
    let links_of = |(height, tx): At| reader.links(Height(height), TxIndex(tx));
    if at.0 >= end || links_of(at)?.is_none() {
        return Ok(tree);
    }
    let walk = path(reader, at, most, end)?;
    let spent = reader.sources_each(
        walk.txs
            .iter()
            .map(|&(height, tx)| (Height(height), TxIndex(tx))),
        |sources| {
            let amounts = sources.iter().map(|source| source.amount);
            let spent = amounts.fold(0u64, u64::saturating_add);
            let from = sources.iter().map(|source| {
                let maker = (source.made.height.0, source.made.tx_index.0);
                (maker, source.addr_id.0)
            });
            (spent, from.collect::<Vec<_>>())
        },
    )?;
    let mut outs = Vec::with_capacity(walk.txs.len());
    let mut spenders = Vec::new();
    for &here in &walk.txs {
        let links = links_of(here)?.ok_or(LogError::Reorged)?;
        let amounts = links.outputs.iter().map(|output| output.amount);
        outs.push(amounts.fold(0u64, u64::saturating_add));
        let paid = links.outputs.iter().map(|output| (here, output.addr_id.0));
        tree.pays.extend(paid);
        add_spenders!(reader, here, links, end, spenders);
    }
    // All that spend from the walk, within it or not.
    spenders.sort_unstable();
    spenders.dedup();
    let touched: HashSet<At> = walk.txs.iter().copied().collect();
    let mut gone: HashMap<At, u64> = HashMap::new();
    for coin in spent_by(reader, &spenders, |maker| touched.contains(&maker))? {
        let gone = gone.entry(coin.maker).or_default();
        *gone = gone.saturating_add(coin.amount);
    }
    for ((&here, spent), out) in walk.txs.iter().zip(spent).zip(outs) {
        let (spent, from) = spent.ok_or(LogError::Reorged)?;
        tree.spends
            .extend(from.into_iter().map(|(maker, id)| (maker, here, id)));
        let (more_back, more_on) = walk.left_out.get(&here).copied().unwrap_or_default();
        tree.nodes.push(Node {
            at: here,
            spent,
            out,
            unspent: out.saturating_sub(gone.get(&here).copied().unwrap_or(0)),
            more_back,
            more_on,
        });
    }
    tree.beyond = walk.left_out_txs();
    tree.coins = walk.coins;

    Ok(tree)
}

/// How many transactions the thread of an address has.
fn thread_len(reader: &Reader, addr_id: AddrId) -> Result<u64, engine::Error> {
    let mut count = 0;
    for row in reader.history_iter(addr_id)? {
        row?;
        count += 1;
    }

    Ok(count)
}

/// The addresses of the transaction `at`, which spends and pays nothing if it
/// is not in the blocks below `end`.
fn card(reader: &Reader, at: At, end: u32) -> Result<Card, engine::Error> {
    let mut card = Card {
        at,
        inputs: Vec::new(),
        outputs: Vec::new(),
    };
    let (height, tx) = (Height(at.0), TxIndex(at.1));
    let Some(links) = reader.links(height, tx)?.filter(|_| at.0 < end) else {
        return Ok(card);
    };
    let sources = reader.sources_each([(height, tx)], |sources| sources)?;
    let sources = sources.into_iter().flatten().next();
    let sources = sources.ok_or(LogError::Reorged)?;
    let side = |entry: &LinksEntry, mut ties: Vec<At>| {
        ties.sort_unstable();
        ties.dedup();

        Ok::<_, engine::Error>(Side {
            id: entry.addr_id.0,
            amount: entry.amount,
            txs: thread_len(reader, entry.addr_id)?,
            ties,
        })
    };
    for entry in &links.inputs {
        let ties = sources
            .iter()
            .filter(|source| source.addr_id == entry.addr_id)
            .map(|source| (source.made.height.0, source.made.tx_index.0))
            .collect();
        card.inputs.push(side(entry, ties)?);
    }
    for entry in &links.outputs {
        let ties = reader
            .spends(entry.addr_id, height, tx)?
            .into_iter()
            .map(|(_, by)| (by.height.0, by.tx_index.0))
            .filter(|&(height, _)| height < end)
            .collect();
        card.outputs.push(side(entry, ties)?);
    }

    Ok(card)
}

/// The id of the address that `text`, an address or `id 1234`, stands for.
fn address_of(reader: &Reader, text: &str) -> Result<Option<AddrId>, engine::Error> {
    let text = text.trim();
    let number = text.strip_prefix("id ").unwrap_or(text).trim();
    if let Ok(id) = number.parse() {
        Ok((id < reader.next_addr_id()?.0).then_some(AddrId(id)))
    } else if let Ok(address) = text.parse::<Address<NetworkUnchecked>>() {
        // The index has no network of its own: the script says it all.
        let script = address.assume_checked().script_pubkey();
        reader.addr_id(&sha256::Hash::hash(script.as_bytes()).to_byte_array())
    } else {
        Ok(None)
    }
}

/// The next piece of a search: at most `most` of the transactions of its
/// address after those sent, in the blocks below `end`. `None` if the text
/// stands for no address. `walk` keeps the place for the piece after.
fn piece<'a>(
    reader: &'a Reader,
    walk: &mut Option<Walking<'a>>,
    search: &Searching,
    most: usize,
    end: u32,
) -> Result<Option<Found>, engine::Error> {
    let walking = if let Some(walking) = walk {
        walking
    } else {
        let Some(addr_id) = address_of(reader, &search.text)? else {
            return Ok(None);
        };
        walk.insert(Walking {
            addr_id,
            rows: Box::new(reader.history_iter(addr_id)?),
        })
    };
    let mut txs = Vec::new();
    while txs.len() < most
        && let Some(row) = walking.rows.next()
    {
        let (key, _) = row?;
        if key.height.0 >= end {
            break;
        }
        let at = (key.height.0, key.tx_index.0);
        if search.after.is_none_or(|after| at > after) {
            txs.push(at);
        }
    }

    Ok(Some(Found {
        id: walking.addr_id.0,
        balance: reader.balance(walking.addr_id)?,
        more: txs.len() == most,
        txs,
    }))
}

/// What a piece of a search tells the window: the first one as the search's
/// answer, those after it, and those asked as newer, as more of it.
fn told(search: Searching, found: Option<Found>) -> Update {
    match found {
        Some(found) if search.after.is_some() => Update::More {
            text: search.text,
            balance: found.balance,
            txs: found.txs,
            more: found.more,
        },
        found => Update::Search {
            text: search.text,
            found,
        },
    }
}

/// The addresses of each transaction of `blocks`, from their `links` rows.
fn flows(reader: &Reader, blocks: Range<u32>) -> Result<Vec<Flow>, engine::Error> {
    let side = |entries: &[LinksEntry]| {
        entries
            .iter()
            .map(|entry| (entry.addr_id.0, entry.amount))
            .collect()
    };
    let mut flows = Vec::new();
    for height in blocks {
        let links = reader.links_block(Height(height))?;
        let links = links.ok_or(LogError::Reorged)?;
        flows.extend((0..).zip(&links).map(|(tx, links)| Flow {
            at: (height, tx),
            inputs: side(&links.inputs),
            outputs: side(&links.outputs),
        }));
    }

    Ok(flows)
}

/// The balance of an address after each of its transactions in the blocks
/// below `end`.
fn history(reader: &Reader, addr_id: AddrId, end: u32) -> Result<Vec<(At, u64)>, engine::Error> {
    let mut steps = Vec::new();
    for row in reader.history_iter(addr_id)? {
        let (key, value) = row?;
        if key.height.0 >= end {
            break;
        }
        steps.push(((key.height.0, key.tx_index.0), value.balance));
    }

    Ok(steps)
}

/// The coins the transactions of the block at `height` spend.
fn block_coins(reader: &Reader, height: u32) -> Result<(Vec<Coin>, Vec<u64>), engine::Error> {
    let links = reader.links_block(Height(height))?;
    let links = links.ok_or(LogError::Reorged)?;

    Ok((coins_of(reader, height)?, outs_of(&links)))
}

/// What each transaction of a block pays, `OP_RETURN` excluded.
fn outs_of(links: &[LinksValue]) -> Vec<u64> {
    links
        .iter()
        .map(|tx| {
            let amounts = tx.outputs.iter().map(|output| output.amount);
            amounts.fold(0, u64::saturating_add)
        })
        .collect()
}

/// The coins spent by the transactions of the block at `height`.
fn coins_of(reader: &Reader, height: u32) -> Result<Vec<Coin>, engine::Error> {
    // The block at once: asked for one by one, each transaction would have
    // its chunk read and unpacked again.
    let spent = reader.sources_block(Height(height))?;
    let mut coins = Vec::new();
    for (tx, sources) in (0..).zip(spent.ok_or(LogError::Reorged)?) {
        coins.extend(sources.into_iter().map(|source| Coin {
            tx,
            maker: (source.made.height.0, source.made.tx_index.0),
            amount: source.amount,
        }));
    }

    Ok(coins)
}

/// The blocks at `heights`, which follow `before`, and the last of them: fewer
/// than asked once they hold [`BATCH_TXS`] transactions.
fn read(
    reader: &Reader,
    heights: Range<u32>,
    mut before: Option<Sent>,
) -> Result<(Vec<Block>, Option<Sent>), engine::Error> {
    let mut blocks = Vec::with_capacity(heights.len());
    let mut held = 0;
    for height in heights {
        // Below the tip, so it is there unless the chain was cut meanwhile.
        let record = reader.block(Height(height))?;
        let record = record.ok_or(LogError::Reorged)?;
        let links = reader.links_block(Height(height))?;
        let links = links.ok_or(LogError::Reorged)?;
        // A block has far fewer transactions than that.
        let txs = u32::try_from(links.len()).unwrap_or(u32::MAX);

        let time = before.map_or(record.header_time, |before| {
            before.time.max(record.header_time)
        });
        blocks.push(Block {
            height,
            time,
            clock: record.header_time,
            gap: before.map_or(0, |before| time - before.time),
            txs,
            out: outs_of(&links).into_iter().fold(0, u64::saturating_add),
            coins: coins_of(reader, height)?,
        });
        before = Some(Sent {
            height,
            hash: record.hash,
            time,
        });
        held += txs;
        if held >= BATCH_TXS {
            break;
        }
    }

    Ok((blocks, before))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::map::Map;
    use std::sync::mpsc::Receiver;

    use bitcoin::{Network, PubkeyHash};
    use codec::primitives::AddrId;
    use codec::records::links::{LinksKey, LinksValue};
    use engine::Engine;

    use super::*;

    const RAM: u64 = 1 << 30;

    /// Appends a block of `txs` transactions that move no coin, and saves.
    fn append(engine: &mut Engine, branch: u8, time: u32, txs: usize) {
        paying(engine, branch, time, &vec![&[][..]; txs]);
    }

    /// Appends a block with a transaction for each of `txs`, which pays each
    /// of its amounts to an address of its own, and saves.
    fn paying(engine: &mut Engine, branch: u8, time: u32, txs: &[&[u64]]) {
        spending(engine, branch, time, txs, &[], &[]);
    }

    /// A coin as the engine holds it: where it was made and what it is worth.
    type Held = (engine::UtxoKey, engine::UtxoValue);

    /// The coin of `amount` at output `vout` of transaction `tx` of the block
    /// at `height`.
    fn held(height: u32, tx: u32, vout: u32, amount: u64) -> Held {
        let key = engine::UtxoKey {
            txid: [u8::try_from(height * 16 + tx).unwrap(); 32],
            vout,
        };
        let value = engine::UtxoValue {
            addr_id: AddrId(0),
            amount,
            made: LinksKey {
                height: Height(height),
                tx_index: TxIndex(tx),
            },
        };

        (key, value)
    }

    /// As [`paying`], the block making the coins `created`, and each
    /// transaction spending the coins listed for it in `spent`.
    fn spending(
        engine: &mut Engine,
        branch: u8,
        time: u32,
        txs: &[&[u64]],
        created: &[Held],
        spent: &[&[Held]],
    ) {
        let sources: Vec<Vec<engine::Source>> = (0..txs.len())
            .map(|tx| {
                let coins = spent.get(tx).copied().unwrap_or_default();
                coins.iter().map(|&(_, coin)| coin.into()).collect()
            })
            .collect();
        let spent: Vec<Held> = spent.concat();
        let height = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
        let mut hash = [branch; 32];
        hash[..4].copy_from_slice(&height.to_be_bytes());
        let mut new_addresses = Vec::new();
        let first = engine.next_addr_id().unwrap().0;
        let links: Vec<_> = txs
            .iter()
            .map(|amounts| LinksValue {
                inputs: Vec::new(),
                outputs: amounts
                    .iter()
                    .map(|&amount| {
                        let mut script_hash = hash;
                        script_hash[4] = u8::try_from(new_addresses.len()).unwrap();
                        let addr_id = AddrId(first + u32::try_from(new_addresses.len()).unwrap());
                        new_addresses.push(script_hash);
                        LinksEntry { addr_id, amount }
                    })
                    .collect(),
            })
            .collect();
        engine
            .append(engine::Block {
                hash,
                header_time: time,
                bits: 0,
                links: &links,
                new_addresses: &new_addresses,
                created,
                spent: &spent,
                sources: &sources,
            })
            .unwrap();
        engine.save().unwrap();
    }

    fn block(height: u32, time: u32, gap: u32, txs: u32) -> Block {
        Block {
            height,
            time,
            clock: time,
            gap,
            txs,
            out: 0,
            coins: Vec::new(),
        }
    }

    /// The next update, but for those that only say how many blocks there are.
    fn next(updates: &Receiver<Update>) -> Update {
        loop {
            match updates.recv_timeout(Duration::from_secs(30)).unwrap() {
                Update::Reading { .. } => {}
                update => return update,
            }
        }
    }

    #[test]
    fn it_says_how_many_blocks_there_are_before_it_reads_them() {
        let folder = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(folder.path(), RAM).unwrap();
        append(&mut engine, 0, 1_000, 1);
        engine.save().unwrap();

        let (send, updates) = mpsc::channel();
        let _loader = Loader::spawn(folder.path().to_owned(), RAM, send, || {});

        let update = || updates.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(update(), Update::Reading { total: 1 });
        assert!(matches!(update(), Update::Blocks(_)));

        // A save of a few more blocks is read without a word.
        append(&mut engine, 0, 1_600, 1);
        engine.save().unwrap();
        assert!(matches!(update(), Update::Blocks(_)));
    }

    /// The blocks of the next updates, until there are `count`.
    fn blocks(updates: &Receiver<Update>, count: usize) -> Vec<Block> {
        let mut blocks = Vec::new();
        while blocks.len() < count {
            match next(updates) {
                Update::Blocks(batch) => blocks.extend(batch),
                other => panic!("{other:?} before {count} blocks"),
            }
        }

        blocks
    }

    #[test]
    fn it_reads_every_block_with_a_time_that_never_runs_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        append(&mut engine, 0, 1_000, 1);
        append(&mut engine, 0, 1_600, 3);
        append(&mut engine, 0, 1_500, 2);
        append(&mut engine, 0, 2_000, 1);

        let (send, updates) = mpsc::channel();
        let _loader = Loader::spawn(dir.path().into(), RAM, send, || {});

        assert_eq!(
            blocks(&updates, 4),
            [
                block(0, 1_000, 0, 1),
                block(1, 1_600, 600, 3),
                Block {
                    clock: 1_500,
                    ..block(2, 1_600, 0, 2)
                },
                block(3, 2_000, 400, 1),
            ]
        );
    }

    #[test]
    fn it_adds_up_the_outputs_of_each_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        paying(&mut engine, 0, 1_000, &[&[50]]);
        paying(&mut engine, 0, 1_600, &[&[50], &[7, 3], &[]]);
        paying(&mut engine, 0, 2_200, &[&[u64::MAX], &[1]]);

        let (send, updates) = mpsc::channel();
        let _loader = Loader::spawn(dir.path().into(), RAM, send, || {});

        assert_eq!(
            blocks(&updates, 3),
            [
                Block {
                    out: 50,
                    ..block(0, 1_000, 0, 1)
                },
                Block {
                    out: 60,
                    ..block(1, 1_600, 600, 3)
                },
                Block {
                    out: u64::MAX,
                    ..block(2, 2_200, 600, 2)
                },
            ]
        );
    }

    #[test]
    fn it_reads_the_coins_each_transaction_spends() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        let (first, second) = (held(0, 0, 0, 50), held(0, 0, 1, 30));
        spending(&mut engine, 0, 1_000, &[&[50, 30]], &[first, second], &[]);
        let third = held(1, 1, 0, 80);
        spending(
            &mut engine,
            0,
            1_600,
            &[&[50], &[80]],
            &[third],
            &[&[], &[first, second]],
        );
        spending(&mut engine, 0, 2_200, &[&[], &[80]], &[], &[&[], &[third]]);

        let (send, updates) = mpsc::channel();
        let _loader = Loader::spawn(dir.path().into(), RAM, send, || {});

        let read = blocks(&updates, 3);
        let spent = |tx, maker, amount| Coin { tx, maker, amount };
        assert_eq!(read[0].coins, []);
        assert_eq!(read[1].coins, [spent(1, (0, 0), 50), spent(1, (0, 0), 30)]);
        assert_eq!(read[2].coins, [spent(1, (1, 1), 80)]);
    }

    #[test]
    fn it_waits_for_an_index_and_follows_its_saves_and_a_reorg() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("index");
        let (send, updates) = mpsc::channel();
        let (woke, wakes) = mpsc::channel();
        let _loader = Loader::spawn(folder.clone(), RAM, send, move || {
            let _ = woke.send(());
        });

        let Update::Waiting(why) = next(&updates) else {
            panic!("there is no index yet");
        };
        assert!(why.starts_with("there is no index at "), "{why}");
        wakes.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(!folder.exists(), "reading must not make the folder");

        let mut engine = Engine::open(&folder, RAM).unwrap();
        append(&mut engine, 0, 1_000, 1);
        append(&mut engine, 0, 1_600, 1);
        // It may look between the two saves, or before the first.
        let mut got = Vec::new();
        while got.len() < 2 {
            match next(&updates) {
                Update::Blocks(batch) => got.extend(batch),
                Update::Waiting(_) => {}
                other => panic!("{other:?}, with no reorg and nothing asked"),
            }
        }
        assert_eq!(got, [block(0, 1_000, 0, 1), block(1, 1_600, 600, 1)]);

        append(&mut engine, 0, 2_200, 5);
        assert_eq!(blocks(&updates, 1), [block(2, 2_200, 600, 5)]);

        // The same height on another branch.
        engine.cut_to(Height(1)).unwrap();
        append(&mut engine, 1, 2_300, 4);
        assert_eq!(next(&updates), Update::Reset);
        assert_eq!(
            blocks(&updates, 3),
            [
                block(0, 1_000, 0, 1),
                block(1, 1_600, 600, 1),
                block(2, 2_300, 700, 4),
            ]
        );
    }

    #[test]
    fn a_long_index_comes_in_batches() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        for time in 0..=BATCH {
            let mut hash = [0; 32];
            hash[..4].copy_from_slice(&time.to_be_bytes());
            engine
                .append(engine::Block {
                    hash,
                    header_time: time,
                    bits: 0,
                    links: &[],
                    new_addresses: &[],
                    created: &[],
                    spent: &[],
                    sources: &[],
                })
                .unwrap();
        }
        engine.save().unwrap();

        let (send, updates) = mpsc::channel();
        let _loader = Loader::spawn(dir.path().into(), RAM, send, || {});

        // The first batch ends where a copy of the map is to be saved.
        let Update::Blocks(first) = next(&updates) else {
            panic!("no blocks");
        };
        assert_eq!(first.len(), BATCH as usize);
        let Update::Mark { .. } = next(&updates) else {
            panic!("no mark");
        };
        assert_eq!(
            next(&updates),
            Update::Blocks(vec![block(BATCH, BATCH, 1, 0)])
        );
    }

    #[test]
    fn a_batch_ends_once_it_holds_enough_transactions() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        append(&mut engine, 0, 1_000, BATCH_TXS as usize);
        append(&mut engine, 0, 1_600, 1);

        let (send, updates) = mpsc::channel();
        let _loader = Loader::spawn(dir.path().into(), RAM, send, || {});

        assert_eq!(blocks(&updates, 1).len(), 1);
        assert_eq!(blocks(&updates, 1).len(), 1);
    }

    #[test]
    fn it_sends_the_coins_of_the_newest_scope_asked() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        let first = held(0, 0, 0, 50);
        spending(&mut engine, 0, 1_000, &[&[50]], &[first], &[]);
        spending(&mut engine, 0, 1_600, &[&[], &[50]], &[], &[&[], &[first]]);
        append(&mut engine, 0, 2_200, 1);

        let (send, updates) = mpsc::channel();
        let loader = Loader::spawn(dir.path().into(), RAM, send, || {});
        blocks(&updates, 3);
        loader.ask(1..3);

        let coin = Coin {
            tx: 1,
            maker: (0, 0),
            amount: 50,
        };
        assert_eq!(
            next(&updates),
            Update::Scope {
                blocks: 1..3,
                coins: vec![vec![coin], Vec::new()],
                outs: vec![vec![0, 50], vec![0]],
            }
        );
        let none = Update::Outgoing {
            blocks: 1..3,
            coins: Vec::new(),
        };
        assert_eq!(next(&updates), none);
        // Past what was sent there is nothing to say: the newer ask counts.
        loader.ask(2..9);
        loader.ask(0..1);
        assert_eq!(
            next(&updates),
            Update::Scope {
                blocks: 0..1,
                coins: vec![Vec::new()],
                outs: vec![vec![50]],
            }
        );
    }

    #[test]
    fn it_follows_coins_out_of_a_scope_and_both_ways_from_a_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        // A coin is looked up by the address its maker paid, so each names it.
        let of = |addr, (key, mut coin): Held| {
            coin.addr_id = AddrId(addr);
            (key, coin)
        };
        let (first, second) = (held(0, 0, 0, 50), of(1, held(0, 0, 1, 30)));
        spending(&mut engine, 0, 1_000, &[&[50, 30]], &[first, second], &[]);
        let third = of(3, held(1, 1, 0, 80));
        spending(
            &mut engine,
            0,
            1_600,
            &[&[50], &[80]],
            &[third],
            &[&[], &[first, second]],
        );
        spending(&mut engine, 0, 2_200, &[&[], &[80]], &[], &[&[], &[third]]);

        let (send, updates) = mpsc::channel();
        let loader = Loader::spawn(dir.path().into(), RAM, send, || {});
        blocks(&updates, 3);
        let hop = |maker, spender| Spend {
            maker,
            spender,
            amount: 80,
        };
        let (deep, shallow) = (hop((0, 0), (1, 1)), hop((1, 1), (2, 1)));

        loader.ask(0..1);
        let Update::Scope { .. } = next(&updates) else {
            panic!("no scope");
        };
        assert_eq!(
            next(&updates),
            Update::Outgoing {
                blocks: 0..1,
                coins: vec![deep],
            }
        );

        for (at, coins) in [
            ((1, 1), vec![deep, shallow]),
            ((0, 0), vec![deep, shallow]),
            ((2, 1), vec![shallow, deep]),
            ((1, 0), Vec::new()),
            // There is no such transaction.
            ((9, 9), Vec::new()),
        ] {
            loader.ask_path(at);
            let left_out = 0;
            assert_eq!(
                next(&updates),
                Update::Path {
                    at,
                    coins,
                    left_out,
                }
            );
        }
    }

    #[test]
    fn a_scope_asked_again_has_what_blocks_since_have_spent() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        let (first, second) = (held(0, 0, 0, 50), held(0, 0, 1, 30));
        spending(&mut engine, 0, 1_000, &[&[50, 30]], &[first, second], &[]);
        spending(&mut engine, 0, 1_600, &[&[], &[50]], &[], &[&[], &[first]]);

        let (send, updates) = mpsc::channel();
        let loader = Loader::spawn(dir.path().into(), RAM, send, || {});
        blocks(&updates, 2);
        let hop = |spender, amount| Spend {
            maker: (0, 0),
            spender,
            amount,
        };
        let later = |coins| {
            loader.ask(0..1);
            let Update::Scope { .. } = next(&updates) else {
                panic!("no scope");
            };
            assert_eq!(
                next(&updates),
                Update::Outgoing {
                    blocks: 0..1,
                    coins,
                }
            );
        };
        later(vec![hop((1, 1), 50)]);
        later(vec![hop((1, 1), 50)]);

        spending(&mut engine, 0, 2_200, &[&[], &[30]], &[], &[&[], &[second]]);
        blocks(&updates, 1);
        later(vec![hop((1, 1), 50), hop((2, 1), 30)]);

        // A scope of no blocks is answered, and new blocks still come.
        loader.ask(0..0);
        let Update::Scope { .. } = next(&updates) else {
            panic!("no scope");
        };
        assert_eq!(
            next(&updates),
            Update::Outgoing {
                blocks: 0..0,
                coins: Vec::new(),
            }
        );
        spending(&mut engine, 0, 2_800, &[&[]], &[], &[&[]]);
        blocks(&updates, 1);
    }

    #[test]
    fn a_busy_view_gets_the_biggest_coins_of_each_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        // The last two were made by one transaction.
        let made = [
            held(0, 0, 0, 50),
            held(0, 1, 0, 30),
            held(0, 2, 0, 60),
            held(0, 2, 1, 10),
        ];
        spending(
            &mut engine,
            0,
            1_000,
            &[&[50], &[30], &[60, 10]],
            &made,
            &[],
        );
        spending(&mut engine, 0, 1_600, &[&[], &[]], &[], &[&made]);

        let (send, updates) = mpsc::channel();
        let loader = Loader::spawn(dir.path().into(), RAM, send, || {});
        blocks(&updates, 2);
        loader.ask_busy(1..2, 2);

        let Update::Busy {
            start, coins, all, ..
        } = next(&updates)
        else {
            panic!("no busy blocks");
        };
        let mut amounts: Vec<u64> = coins[0].iter().map(|coin| coin.amount).collect();
        amounts.sort_unstable();
        assert_eq!((start, amounts, all), (1, vec![50, 70], vec![3]));
    }

    #[test]
    fn a_saved_copy_is_loaded_and_only_the_later_blocks_follow() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        for time in [1_000, 1_600, 2_200, 2_800, 3_400] {
            append(&mut engine, 0, time, 2);
        }
        let marks = Marks {
            unsaved: 1,
            step: 2,
        };
        let spawn = || {
            let (send, updates) = mpsc::channel();
            let loader = Loader::marking(dir.path().into(), RAM, send, || {}, marks);

            (loader, updates)
        };

        // All but the newest block is marked, between two batches.
        let (loader, updates) = spawn();
        let mut map = Map::new(RAM);
        map.add(&blocks(&updates, 4));
        let Update::Mark { hash } = next(&updates) else {
            panic!("no mark");
        };
        let bytes = map.save(hash);
        map.add(&blocks(&updates, 1));
        loader.save(bytes);
        loader.ask(0..1);
        // The copy is written by the time a later ask is answered.
        let Update::Scope { .. } = next(&updates) else {
            panic!("no scope");
        };
        drop(loader);

        let (_loader, updates) = spawn();
        let Update::Restored(saved) = next(&updates) else {
            panic!("not restored");
        };
        let mut again = Map::new(RAM);
        again.restore(*saved);
        assert_eq!(again.blocks(), 4);
        again.add(&blocks(&updates, 1));
        assert_eq!(again.save(hash), map.save(hash));

        // Another chain where the copy ends: everything is read.
        let other = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(other.path(), RAM).unwrap();
        for time in [1_000, 1_600, 2_200, 2_800, 3_400] {
            append(&mut engine, 1, time, 1);
        }
        fs::copy(dir.path().join("map"), other.path().join("map")).unwrap();
        let (send, updates) = mpsc::channel();
        let _loader = Loader::marking(other.path().into(), RAM, send, || {}, marks);
        assert_eq!(blocks(&updates, 4).len(), 4);
    }

    #[test]
    fn a_copy_is_saved_again_only_once_it_can_hold_much_more() {
        let marks = Marks {
            unsaved: UNSAVED,
            step: SAVE_STEP,
        };

        // Reading an index: all but the newest blocks, at once.
        assert_eq!(marks.next(30_000, 0), 29_900);
        // Following a sync: the next step, or a tenth more.
        assert_eq!(marks.next(1_000, 0), 1_000);
        assert_eq!(marks.next(1_001, 1_000), 2_000);
        assert_eq!(marks.next(28_001, 28_000), 30_800);
    }

    #[test]
    fn a_followed_sync_is_saved_once_enough_blocks_came_after_the_mark() {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        append(&mut engine, 0, 1_000, 1);
        let marks = Marks {
            unsaved: 1,
            step: 2,
        };
        let (send, updates) = mpsc::channel();
        let loader = Loader::marking(dir.path().into(), RAM, send, || {}, marks);
        let mut map = Map::new(RAM);
        map.add(&blocks(&updates, 1));

        append(&mut engine, 0, 1_600, 1);
        map.add(&blocks(&updates, 1));
        let Update::Mark { hash } = next(&updates) else {
            panic!("no mark");
        };
        loader.save(map.save(hash));
        // Answered after what was asked before it, a save included.
        let answered = || {
            loader.ask(0..1);
            while !matches!(next(&updates), Update::Outgoing { .. }) {}
        };
        // Nothing has come after the mark yet.
        answered();
        assert_eq!(saved::read(dir.path()), None);

        append(&mut engine, 0, 2_200, 1);
        map.add(&blocks(&updates, 1));
        // The mark after it is two blocks further on.
        answered();
        assert_eq!(saved::read(dir.path()).map(|saved| saved.blocks()), Some(2));
    }

    /// An address as typed, and the hash of its script.
    fn address(byte: u8) -> (String, [u8; 32]) {
        let address = Address::p2pkh(PubkeyHash::from_byte_array([byte; 20]), Network::Bitcoin);
        let hash = sha256::Hash::hash(address.script_pubkey().as_bytes());

        (address.to_string(), hash.to_byte_array())
    }

    /// An index of three blocks where addresses 0 and 1 are paid and then
    /// spend together, to 2 with change to 0, and 2 then pays 1.
    fn joined_payments() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        let side = |entries: &[(u32, u64)]| {
            let entry = |&(id, amount)| LinksEntry {
                addr_id: AddrId(id),
                amount,
            };
            entries.iter().map(entry).collect::<Vec<_>>()
        };
        let links = |inputs: &[(u32, u64)], outputs: &[(u32, u64)]| LinksValue {
            inputs: side(inputs),
            outputs: side(outputs),
        };
        let of = |id, (key, mut coin): Held| {
            coin.addr_id = AddrId(id);
            (key, coin)
        };
        let mut append = |links: &[LinksValue], new: &[u8], created: &[Held], spent: &[&[Held]]| {
            let new: Vec<_> = new.iter().map(|&byte| address(byte).1).collect();
            let sources: Vec<Vec<engine::Source>> = spent
                .iter()
                .map(|coins| coins.iter().map(|&(_, coin)| coin.into()).collect())
                .collect();
            let height = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
            engine
                .append(engine::Block {
                    hash: [u8::try_from(height + 1).unwrap(); 32],
                    header_time: 1_000 + height,
                    bits: 0,
                    links,
                    new_addresses: &new,
                    created,
                    spent: &spent.concat(),
                    sources: &sources,
                })
                .unwrap();
            engine.save().unwrap();
        };
        let (first, second) = (of(0, held(0, 0, 0, 50)), of(1, held(0, 0, 1, 30)));
        append(
            &[links(&[], &[(0, 50), (1, 30)])],
            &[0, 1],
            &[first, second],
            &[&[]],
        );
        let third = of(2, held(1, 1, 0, 70));
        append(
            &[
                links(&[], &[(3, 5)]),
                links(&[(0, 50), (1, 30)], &[(2, 70), (0, 10)]),
            ],
            &[3, 2],
            &[third],
            &[&[], &[first, second]],
        );
        append(
            &[links(&[], &[(3, 5)]), links(&[(2, 70)], &[(1, 60)])],
            &[],
            &[],
            &[&[], &[third]],
        );

        dir
    }

    #[test]
    fn the_money_tree_of_a_transaction_has_both_ways_and_what_is_unspent() {
        let dir = joined_payments();
        let (send, updates) = mpsc::channel();
        let loader = Loader::spawn(dir.path().into(), RAM, send, || {});
        blocks(&updates, 3);
        let node = |at, spent, out, unspent, more_on| Node {
            at,
            spent,
            out,
            unspent,
            more_back: 0,
            more_on,
        };
        let coin = |maker, spender, amount| Spend {
            maker,
            spender,
            amount,
        };
        let back = coin((0, 0), (1, 1), 80);

        loader.ask_tree((1, 1));
        assert_eq!(
            next(&updates),
            Update::Tree(Tree {
                at: (1, 1),
                nodes: vec![
                    node((1, 1), 80, 80, 10, 0),
                    node((0, 0), 0, 80, 0, 0),
                    node((2, 1), 70, 60, 60, 0),
                ],
                coins: vec![back, coin((1, 1), (2, 1), 70)],
                beyond: 0,
                spends: vec![
                    ((0, 0), (1, 1), 0),
                    ((0, 0), (1, 1), 1),
                    ((1, 1), (2, 1), 2),
                ],
                pays: vec![
                    ((1, 1), 2),
                    ((1, 1), 0),
                    ((0, 0), 0),
                    ((0, 0), 1),
                    ((2, 1), 1),
                ],
            })
        );

        // With room for one more only, the way on is left out and counted.
        let reader = open(dir.path(), RAM).unwrap();
        let cut = tree(&reader, (1, 1), 2, 3).unwrap();
        assert_eq!(
            cut.nodes,
            [node((1, 1), 80, 80, 10, 1), node((0, 0), 0, 80, 0, 0)]
        );
        assert_eq!(cut.coins, [back]);
        assert_eq!(cut.beyond, 1);
        assert_eq!(path(&reader, (1, 1), 2, 3).unwrap().left_out_txs(), 1);
        assert_eq!(path(&reader, (1, 1), 500, 3).unwrap().left_out_txs(), 0);
        assert_eq!(tree(&reader, (1, 1), 2, 1).unwrap().nodes, []);
    }

    #[test]
    fn a_long_history_is_searched_in_pieces() {
        let dir = joined_payments();
        let reader = open(dir.path(), RAM).unwrap();
        let mut search = Searching {
            text: "id 1".to_owned(),
            after: None,
        };
        let mut walk = None;
        for (txs, more) in [(vec![(0, 0), (1, 1)], true), (vec![(2, 1)], false)] {
            let found = piece(&reader, &mut walk, &search, 2, 3).unwrap().unwrap();
            assert_eq!(found.txs, txs);
            assert_eq!((found.balance, found.more), (60, more));
            search.after = found.txs.last().copied();
        }
        // Begun again after what was sent, as after a failed read.
        search.after = Some((0, 0));
        let found = piece(&reader, &mut None, &search, 2, 3).unwrap().unwrap();
        assert_eq!(found.txs, [(1, 1), (2, 1)]);
    }

    #[test]
    fn only_what_is_newer_is_told_when_asked_and_an_empty_search_stops() {
        let dir = joined_payments();
        let (send, updates) = mpsc::channel();
        let loader = Loader::spawn(dir.path().into(), RAM, send, || {});
        blocks(&updates, 3);

        loader.ask_newer("id 1".to_owned(), (1, 1));
        assert_eq!(
            next(&updates),
            Update::More {
                text: "id 1".to_owned(),
                balance: 60,
                txs: vec![(2, 1)],
                more: false,
            }
        );
        loader.ask_search(String::new());
        loader.ask_card((1, 1));
        assert!(matches!(next(&updates), Update::Card(_)));
    }

    #[test]
    fn it_tells_the_addresses_of_the_blocks_asked_and_balances_over_time() {
        let dir = joined_payments();
        let (send, updates) = mpsc::channel();
        let loader = Loader::spawn(dir.path().into(), RAM, send, || {});
        blocks(&updates, 3);

        loader.ask_flows(1..2);
        let flow = |at, inputs: &[(u32, u64)], outputs: &[(u32, u64)]| Flow {
            at,
            inputs: inputs.to_vec(),
            outputs: outputs.to_vec(),
        };
        assert_eq!(
            next(&updates),
            Update::Flows {
                blocks: 1..2,
                txs: vec![
                    flow((1, 0), &[], &[(3, 5)]),
                    flow((1, 1), &[(0, 50), (1, 30)], &[(2, 70), (0, 10)]),
                ],
            }
        );
        loader.ask_history(vec![1, 0]);
        for (id, steps) in [
            (1, vec![((0, 0), 30), ((1, 1), 0), ((2, 1), 60)]),
            (0, vec![((0, 0), 50), ((1, 1), 10)]),
        ] {
            assert_eq!(next(&updates), Update::History { id, steps });
        }
    }

    #[test]
    fn it_tells_the_addresses_of_a_transaction_and_finds_one_searched() {
        let dir = joined_payments();
        let (typed, _) = address(0);
        let (send, updates) = mpsc::channel();
        let loader = Loader::spawn(dir.path().into(), RAM, send, || {});
        blocks(&updates, 3);

        loader.ask_card((1, 1));
        let side = |id, amount, txs, ties: &[At]| Side {
            id,
            amount,
            txs,
            ties: ties.to_vec(),
        };
        assert_eq!(
            next(&updates),
            Update::Card(Card {
                at: (1, 1),
                inputs: vec![side(0, 50, 2, &[(0, 0)]), side(1, 30, 3, &[(0, 0)])],
                outputs: vec![side(2, 70, 2, &[(2, 1)]), side(0, 10, 2, &[])],
            })
        );

        let found = |id, balance, txs: &[At]| {
            Some(Found {
                id,
                balance,
                txs: txs.to_vec(),
                more: false,
            })
        };
        for (text, found) in [
            (typed.as_str(), found(0, 10, &[(0, 0), (1, 1)])),
            (" id 1 ", found(1, 60, &[(0, 0), (1, 1), (2, 1)])),
            ("2", found(2, 0, &[(1, 1), (2, 1)])),
            ("id 99", None),
            ("not an address", None),
        ] {
            loader.ask_search(text.to_owned());
            let text = text.to_owned();
            assert_eq!(next(&updates), Update::Search { text, found });
        }
    }

    #[test]
    fn dropping_it_ends_the_thread() {
        let (send, updates) = mpsc::channel();
        let loader = Loader::spawn("no such folder".into(), RAM, send, || {});
        next(&updates);

        drop(loader);

        // The thread held the sender, so it has ended.
        assert_eq!(updates.try_recv(), Err(TryRecvError::Disconnected));
    }
}
