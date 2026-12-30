//! The written addresses. The index holds only the hash of each script, so
//! an address is read in the block that paid it first, fetched from a public
//! peer, as `satoscope query --details` does. A peer may be slow: this has a
//! thread of its own, and neither the loading nor the window waits for it.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use bitcoin::{Address, Network};
use codec::primitives::AddrId;
use engine::Reader;
use ingest::block_source::BlockAccess;
use query::details::BlockCache;

use crate::load::Update;

/// How long after a failure the addresses that are still wanted are tried
/// again.
const RETRY: Duration = Duration::from_secs(10);

/// The thread that fetches the written addresses, as long as this is held.
#[derive(Debug)]
pub struct Texts {
    asks: Sender<Vec<u32>>,
}

impl Texts {
    /// Starts the thread, for the index in `folder`, keeping what it holds
    /// within `ram_bytes`. `source` gives the peers to fetch from, or `None`
    /// while there are none, and is not called before something is asked.
    /// `wake` is called after each [`Update::Text`] is sent.
    ///
    /// # Panics
    ///
    /// Panics if the system cannot start a thread.
    pub fn spawn<S: BlockAccess>(
        folder: PathBuf,
        ram_bytes: u64,
        source: impl FnMut() -> Option<S> + Send + 'static,
        updates: Sender<Update>,
        wake: impl Fn() + Send + 'static,
    ) -> Self {
        Self::retrying(folder, ram_bytes, source, updates, wake, RETRY)
    }

    fn retrying<S: BlockAccess>(
        folder: PathBuf,
        ram_bytes: u64,
        mut source: impl FnMut() -> Option<S> + Send + 'static,
        updates: Sender<Update>,
        wake: impl Fn() + Send + 'static,
        retry: Duration,
    ) -> Self {
        let (asks, asked) = mpsc::channel();
        thread::Builder::new()
            .name("addresses".to_owned())
            .spawn(move || {
                // Half for the reader of the index, half for the blocks.
                let half = ram_bytes / 2;
                let mut fetch = Fetch {
                    folder,
                    ram_bytes: half,
                    reader: None,
                    cache: BlockCache::new(usize::try_from(half).unwrap_or(usize::MAX)),
                    peers: None,
                    told: false,
                };
                run(&asked, retry, |id| {
                    let text = fetch.text(&mut source, id).ok()?;
                    let told = updates.send(Update::Text { id, text });
                    wake();

                    told.ok()
                });
            })
            .expect("a thread for the addresses");

        Self { asks }
    }

    /// Asks for the written form of the addresses `ids`, in place of those
    /// asked before: each comes as an [`Update::Text`] once a peer has given
    /// it, and is asked for again until then.
    pub fn ask(&self, ids: Vec<u32>) {
        // The thread ends only once this is dropped.
        let _ = self.asks.send(ids);
    }
}

/// Tries each id asked with `tell`, which is `None` for one to try again
/// after `retry`, until nothing can ask any more.
fn run(asked: &Receiver<Vec<u32>>, retry: Duration, mut tell: impl FnMut(u32) -> Option<()>) {
    let mut wanted: Vec<u32> = Vec::new();
    loop {
        let newer = if wanted.is_empty() {
            asked.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            asked.recv_timeout(retry)
        };
        match newer {
            Ok(ids) => wanted = ids,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let mut next = 0;
        let mut failed = Vec::new();
        while next < wanted.len() {
            match asked.try_recv() {
                Ok(ids) => {
                    wanted = ids;
                    next = 0;
                    failed.clear();
                    continue;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return,
            }
            let id = wanted[next];
            next += 1;
            if tell(id).is_none() {
                failed.push(id);
            }
        }
        wanted = failed;
    }
}

/// An address that cannot be had now.
struct Later;

/// What an address is fetched with.
struct Fetch<S> {
    folder: PathBuf,
    ram_bytes: u64,
    /// Opened on the first ask.
    reader: Option<Reader>,
    cache: BlockCache,
    peers: Option<S>,
    /// Whether it was said that the index does not open.
    told: bool,
}

impl<S: BlockAccess> Fetch<S> {
    /// The written form of the address `id`, `None` for a script that has
    /// none.
    fn text(
        &mut self,
        source: &mut impl FnMut() -> Option<S>,
        id: u32,
    ) -> Result<Option<String>, Later> {
        // A reader that cannot take in the new save is opened again.
        let reader = self.reader.take().and_then(|mut reader| {
            reader.refresh().ok()?;
            Some(reader)
        });
        let reader = match reader {
            Some(reader) => reader,
            // The loader has said what is wrong with the folder. This one
            // has less memory, so it may fail where the loader does not.
            None => Reader::open(&self.folder, self.ram_bytes).map_err(|error| {
                if !std::mem::replace(&mut self.told, true) {
                    eprintln!("the written addresses cannot be read: {error}");
                }
                Later
            })?,
        };
        let reader = self.reader.insert(reader);
        let peers = match &mut self.peers {
            Some(peers) => peers,
            None => self.peers.insert(source().ok_or(Later)?),
        };
        // Checked against the index by its hash, so never a wrong one.
        let script = self.cache.script_of(reader, peers, AddrId(id));
        let script = script.ok().flatten().ok_or(Later)?;

        Ok(Address::from_script(&script, Network::Bitcoin)
            .ok()
            .map(|address| address.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use bitcoin::absolute::LockTime;
    use bitcoin::block::{Header, Version};
    use bitcoin::hashes::{Hash, sha256};
    use bitcoin::{
        Amount, Block, BlockHash, CompactTarget, PubkeyHash, PublicKey, ScriptBuf, Transaction,
        TxIn, TxMerkleNode, TxOut, transaction,
    };
    use codec::records::links::{LinksEntry, LinksValue};
    use engine::Engine;

    use super::*;

    const RAM: u64 = 1 << 30;

    /// A peer that has one block, and fails the first `fails` times.
    struct Peer {
        blocks: HashMap<BlockHash, Block>,
        fails: u32,
    }

    #[derive(Debug, thiserror::Error)]
    #[error("no block")]
    struct NoBlock;

    impl BlockAccess for Peer {
        type Error = NoBlock;

        fn block(&mut self, hash: BlockHash) -> Result<Block, NoBlock> {
            if self.fails > 0 {
                self.fails -= 1;
                return Err(NoBlock);
            }

            self.blocks.get(&hash).cloned().ok_or(NoBlock)
        }
    }

    /// A block that pays each of `scripts`.
    fn paying(scripts: &[ScriptBuf]) -> Block {
        let output = |script: &ScriptBuf| TxOut {
            value: Amount::from_sat(50),
            script_pubkey: script.clone(),
        };

        Block {
            header: Header {
                version: Version::ONE,
                prev_blockhash: BlockHash::all_zeros(),
                merkle_root: TxMerkleNode::all_zeros(),
                time: 1_000,
                bits: CompactTarget::from_consensus(0),
                nonce: 0,
            },
            txdata: vec![Transaction {
                version: transaction::Version::ONE,
                lock_time: LockTime::ZERO,
                input: vec![TxIn::default()],
                output: scripts.iter().map(output).collect(),
            }],
        }
    }

    #[test]
    fn an_address_comes_from_its_block_once_a_peer_gives_it() {
        let key: PublicKey = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798"
            .parse()
            .unwrap();
        let hashed = ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([1; 20]));
        // A bare public key has no written address.
        let scripts = [hashed.clone(), ScriptBuf::new_p2pk(&key)];
        let block = paying(&scripts);
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), RAM).unwrap();
        let outputs = (0..2)
            .map(|id| LinksEntry {
                addr_id: AddrId(id),
                amount: 50,
            })
            .collect();
        let new: Vec<_> = scripts
            .iter()
            .map(|script| sha256::Hash::hash(script.as_bytes()).to_byte_array())
            .collect();
        engine
            .append(engine::Block {
                hash: block.block_hash().to_byte_array(),
                header_time: 1_000,
                bits: 0,
                links: &[LinksValue {
                    inputs: Vec::new(),
                    outputs,
                }],
                new_addresses: &new,
                created: &[],
                spent: &[],
                sources: &[Vec::new()],
            })
            .unwrap();
        engine.save().unwrap();

        let blocks = HashMap::from([(block.block_hash(), block)]);
        let mut peer = Some(Peer { blocks, fails: 1 });
        let (send, updates) = mpsc::channel();
        let retry = Duration::from_millis(20);
        let texts = Texts::retrying(
            dir.path().into(),
            RAM,
            move || peer.take(),
            send,
            || {},
            retry,
        );
        // There is no address 9.
        texts.ask(vec![0, 1, 9]);

        let next = || updates.recv_timeout(Duration::from_secs(30)).unwrap();
        // The first one failed, and comes after the second.
        assert_eq!(next(), Update::Text { id: 1, text: None });
        let written = Address::from_script(&hashed, Network::Bitcoin).unwrap();
        let text = Some(written.to_string());
        assert_eq!(next(), Update::Text { id: 0, text });
    }
}
