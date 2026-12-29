//! Reads the blocks of the index on a thread of its own, through the same
//! read-only [`Reader`] as `satoscope query`, so that the window never waits
//! for the disk, and follows a sync that writes meanwhile.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use engine::{Height, Reader, TxIndex};
use logs::LogError;

/// How often it looks for new saves.
const REFRESH: Duration = Duration::from_secs(2);

/// The most blocks of one [`Update::Blocks`], so that a long index shows up
/// piece by piece.
const BATCH: u32 = 1_000;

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

/// What the map needs of one block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// Its height.
    pub height: u32,
    /// The time of its header, or of the block before if that is later: time
    /// never runs backwards on the map.
    pub time: u32,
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
    /// The chain changed below what was sent (a reorg): forget all of it, as
    /// it comes again.
    Reset,
    /// There is nothing to read, and why. The loader keeps looking.
    Waiting(String),
}

/// The thread that reads the index. Dropping it stops the thread.
#[derive(Debug)]
pub struct Loader {
    /// Dropped to stop: the thread waits on the other end.
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Loader {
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
        let (stop, stopped) = mpsc::channel();
        let mut follow = Follow {
            folder,
            ram_bytes,
            updates,
            wake,
            stopped,
            reader: None,
            sent: None,
            waiting: None,
        };
        let thread = thread::Builder::new()
            .name("loader".to_owned())
            .spawn(move || follow.run())
            .expect("a thread for the loader");

        Self {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.stop = None;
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
struct Follow<W> {
    folder: PathBuf,
    ram_bytes: u64,
    updates: Sender<Update>,
    wake: W,
    stopped: Receiver<()>,
    reader: Option<Reader>,
    sent: Option<Sent>,
    /// Why nothing can be read, as last sent.
    waiting: Option<String>,
}

impl<W: Fn()> Follow<W> {
    fn run(&mut self) {
        while self.look().is_ok() {
            if self.stopped.recv_timeout(REFRESH) != Err(RecvTimeoutError::Timeout) {
                break;
            }
        }
    }

    /// Takes in what was saved since the last look, and sends what is new.
    fn look(&mut self) -> Result<(), Stopped> {
        // A reader that cannot take in the new save is opened again.
        let reader = self.reader.take().and_then(|mut reader| {
            reader.refresh().ok()?;
            Some(reader)
        });
        let reader = match reader.map_or_else(|| open(&self.folder, self.ram_bytes), Ok) {
            Ok(reader) => reader,
            Err(error) => return self.wait(error),
        };

        match self.follow(&reader) {
            Ok(()) => self.reader = Some(reader),
            Err(Failed::Stopped) => return Err(Stopped),
            // The chain changed while it was read: the next look sees how.
            Err(Failed::Read(engine::Error::Logs(LogError::Reorged))) => {
                self.reader = Some(reader);
            }
            Err(Failed::Read(error)) => return self.wait(error.to_string()),
        }

        Ok(())
    }

    /// Sends the blocks of `reader` that were not sent, after a
    /// [`Update::Reset`] if the last one sent is not in it any more.
    fn follow(&mut self, reader: &Reader) -> Result<(), Failed> {
        let blocks = reader.tip()?.map_or(0, |tip| tip.0 + 1);
        if let Some(sent) = self.sent {
            let now = reader.block(Height(sent.height))?;
            if now.is_none_or(|now| now.hash != sent.hash) {
                self.send(Update::Reset)?;
                self.sent = None;
            }
        }
        if blocks == 0 {
            self.wait("the index has no blocks yet".to_owned())?;
            return Ok(());
        }

        let mut next = self.sent.map_or(0, |sent| sent.height + 1);
        while next < blocks {
            if self.stopped.try_recv() == Err(TryRecvError::Disconnected) {
                return Err(Failed::Stopped);
            }
            let (batch, last) = read(reader, next..blocks.min(next + BATCH), self.sent)?;
            self.send(Update::Blocks(batch))?;
            self.sent = last;
            self.waiting = None;
            next = blocks.min(next + BATCH);
        }
        if self.waiting.take().is_some() {
            self.send(Update::Blocks(Vec::new()))?;
        }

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

/// The blocks at `heights`, which follow `before`, and the last of them.
fn read(
    reader: &Reader,
    heights: std::ops::Range<u32>,
    mut before: Option<Sent>,
) -> Result<(Vec<Block>, Option<Sent>), engine::Error> {
    let mut blocks = Vec::with_capacity(heights.len());
    for height in heights {
        // Below the tip, so it is there unless the chain was cut meanwhile.
        let record = reader.block(Height(height))?;
        let record = record.ok_or(LogError::Reorged)?;
        let links = reader.links_block(Height(height))?;
        let links = links.ok_or(LogError::Reorged)?;
        // A block has far fewer transactions than that.
        let txs = u32::try_from(links.len()).unwrap_or(u32::MAX);
        let spent = reader.sources_each(
            (0..txs).map(|tx| (Height(height), TxIndex(tx))),
            |sources| sources,
        )?;
        let mut coins = Vec::new();
        for (tx, sources) in (0..).zip(spent) {
            let sources = sources.ok_or(LogError::Reorged)?;
            coins.extend(sources.into_iter().map(|source| Coin {
                tx,
                maker: (source.made.height.0, source.made.tx_index.0),
                amount: source.amount,
            }));
        }

        let time = before.map_or(record.header_time, |before| {
            before.time.max(record.header_time)
        });
        blocks.push(Block {
            height,
            time,
            gap: before.map_or(0, |before| time - before.time),
            txs,
            out: links
                .iter()
                .flat_map(|tx| &tx.outputs)
                .fold(0, |sum, output| sum.saturating_add(output.amount)),
            coins,
        });
        before = Some(Sent {
            height,
            hash: record.hash,
            time,
        });
    }

    Ok((blocks, before))
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::Receiver;

    use codec::primitives::AddrId;
    use codec::records::links::{LinksEntry, LinksKey, LinksValue};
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
            gap,
            txs,
            out: 0,
            coins: Vec::new(),
        }
    }

    fn next(updates: &Receiver<Update>) -> Update {
        updates.recv_timeout(Duration::from_secs(30)).unwrap()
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
                block(2, 1_600, 0, 2),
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
                Update::Reset => panic!("no reorg yet"),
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

        let Update::Blocks(first) = next(&updates) else {
            panic!("no blocks");
        };
        assert_eq!(first.len(), BATCH as usize);
        assert_eq!(
            next(&updates),
            Update::Blocks(vec![block(BATCH, BATCH, 1, 0)])
        );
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
