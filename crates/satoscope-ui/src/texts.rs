//! The written addresses and transaction ids. The index holds only the hash
//! of each script, so an address is read in the block that paid it first,
//! fetched from a public peer, as `satoscope query --details` does, and a
//! transaction id in the block of its transaction. A peer may be slow: this
//! has a thread of its own, and neither the loading nor the window waits for
//! it.

use std::collections::HashSet;
use std::iter;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, PoisonError};
use std::thread;
use std::time::Duration;

use bitcoin::hashes::{Hash, sha256};
use bitcoin::{Address, BlockHash, Network, ScriptBuf};
use codec::primitives::{AddrId, Height, TxIndex};
use engine::Reader;
use ingest::block_source::BlockAccess;
use query::details::BlockCache;

use crate::coins::At;
use crate::load::{SharedReader, Update};

/// How long after a failure the addresses that are still wanted are tried
/// again.
const RETRY: Duration = Duration::from_secs(10);

/// What the window asks of the thread.
enum Asked {
    /// The written addresses of these ids.
    Ids(Vec<u32>),
    /// The id of a transaction.
    Tx(At),
}

/// One thing to fetch.
#[derive(Debug, Clone, Copy)]
enum Want {
    Id(u32),
    Tx(At),
}

/// The thread that fetches the written addresses, as long as this is held.
#[derive(Debug)]
pub struct Texts {
    asks: Sender<Asked>,
}

impl Texts {
    /// Starts the thread. It looks the index up with `reader`, which is the
    /// loader's, and keeps at most `cache_bytes` of fetched blocks. `source`
    /// gives the peers to fetch from, or `None` while there are none, and is
    /// not called before something is asked. `wake` is called after each
    /// [`Update::Text`] is sent.
    ///
    /// # Panics
    ///
    /// Panics if the system cannot start a thread.
    pub fn spawn<S: BlockAccess>(
        reader: SharedReader,
        cache_bytes: u64,
        source: impl FnMut() -> Option<S> + Send + 'static,
        updates: Sender<Update>,
        wake: impl Fn() + Send + 'static,
    ) -> Self {
        Self::retrying(reader, cache_bytes, source, updates, wake, RETRY)
    }

    fn retrying<S: BlockAccess>(
        reader: SharedReader,
        cache_bytes: u64,
        mut source: impl FnMut() -> Option<S> + Send + 'static,
        updates: Sender<Update>,
        wake: impl Fn() + Send + 'static,
        retry: Duration,
    ) -> Self {
        let (asks, asked) = mpsc::channel();
        thread::Builder::new()
            .name("addresses".to_owned())
            .spawn(move || {
                let mut trouble = None;
                let mut fetch = Fetch {
                    reader,
                    cache: BlockCache::new(usize::try_from(cache_bytes).unwrap_or(usize::MAX)),
                    peers: None,
                };
                run(&asked, retry, |want| {
                    let found = match want {
                        Want::Id(id) => fetch
                            .text(&mut source, id)
                            .map(|text| (vec![Update::Text { id, text }], HashSet::<u32>::new())),
                        Want::Tx(at) => fetch.tx(&mut source, at).map(|(txid, outputs)| {
                            let ids = outputs.iter().map(|&(id, _)| id).collect();
                            let texts = outputs.into_iter();
                            let texts = texts.map(|(id, text)| Update::Text { id, text });

                            (
                                iter::once(Update::Txid { at, txid }).chain(texts).collect(),
                                ids,
                            )
                        }),
                    };
                    // Why something is missing is told when it changes.
                    let now = found.as_ref().err().map(|&Later(why)| why);
                    let mut told = Ok(());
                    if now != trouble {
                        trouble = now;
                        told = updates.send(Update::TextTrouble(now));
                    }
                    let Ok((found, ids)) = found else {
                        wake();
                        return None;
                    };
                    for update in found {
                        told = told.and(updates.send(update));
                    }
                    wake();

                    told.ok().map(|()| ids)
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
        let _ = self.asks.send(Asked::Ids(ids));
    }

    /// Asks for the id of the transaction `at`, in place of the one asked
    /// before: it comes as an [`Update::Txid`], before any address.
    pub fn ask_txid(&self, at: At) {
        let _ = self.asks.send(Asked::Tx(at));
    }
}

/// Puts what was asked in place of what was asked before of its kind.
fn take(wanted: &mut Vec<Want>, asked: Asked) {
    match asked {
        Asked::Ids(ids) => {
            wanted.retain(|want| matches!(want, Want::Tx(_)));
            wanted.extend(ids.into_iter().map(Want::Id));
        }
        Asked::Tx(at) => {
            wanted.retain(|want| matches!(want, Want::Id(_)));
            wanted.insert(0, Want::Tx(at));
        }
    }
}

/// Tries each thing asked with `tell`, which is `None` for one to try again
/// after `retry`, until nothing can ask any more. It gives the ids whose
/// addresses it told on the way, which need not be fetched any more.
fn run(
    asked: &Receiver<Asked>,
    retry: Duration,
    mut tell: impl FnMut(Want) -> Option<HashSet<u32>>,
) {
    let mut wanted: Vec<Want> = Vec::new();
    loop {
        let newer = if wanted.is_empty() {
            asked.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            asked.recv_timeout(retry)
        };
        match newer {
            Ok(newer) => take(&mut wanted, newer),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let mut next = 0;
        let mut failed = Vec::new();
        while next < wanted.len() {
            match asked.try_recv() {
                Ok(newer) => {
                    // What was told goes, the rest is still to be tried.
                    failed.extend(wanted.drain(next..));
                    wanted = std::mem::take(&mut failed);
                    take(&mut wanted, newer);
                    next = 0;
                    continue;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => return,
            }
            let want = wanted[next];
            next += 1;
            match tell(want) {
                Some(ids) if !ids.is_empty() => {
                    let missing = |want: &Want| !matches!(want, Want::Id(id) if ids.contains(id));
                    failed.retain(missing);
                    let rest = wanted.split_off(next);
                    wanted.extend(rest.into_iter().filter(missing));
                }
                Some(_) => {}
                None => failed.push(want),
            }
        }
        wanted = failed;
    }
}

/// Why something cannot be had now, in a few words.
struct Later(&'static str);

const NO_INDEX: Later = Later("the index cannot be read");
const NO_PEER: Later = Later("no peer yet");

/// What an address is fetched with.
struct Fetch<S> {
    reader: SharedReader,
    cache: BlockCache,
    peers: Option<S>,
}

impl<S: BlockAccess> Fetch<S> {
    /// The reader the loader answers with, `Later` while it has none, and
    /// the loader says why.
    fn reader(&self) -> Result<Arc<Reader>, Later> {
        let reader = self.reader.lock().unwrap_or_else(PoisonError::into_inner);

        reader.clone().ok_or(NO_INDEX)
    }

    /// Has the block at `height` held. The reader is let go before the peer
    /// is asked, so that a slow peer never keeps a save from being taken in.
    fn fetch(
        &mut self,
        source: &mut impl FnMut() -> Option<S>,
        height: Height,
    ) -> Result<(), Later> {
        let record = self
            .reader()?
            .block(height)
            .ok()
            .flatten()
            .ok_or(NO_INDEX)?;
        if self.peers.is_none() {
            self.peers = source();
        }
        let peers = self.peers.as_mut().ok_or(NO_PEER)?;
        let hash = BlockHash::from_byte_array(record.hash);

        self.cache.fetch(peers, hash).map_err(|_| NO_PEER)
    }

    /// The written form of the address `id`, `None` for a script that has
    /// none.
    fn text(
        &mut self,
        source: &mut impl FnMut() -> Option<S>,
        id: u32,
    ) -> Result<Option<String>, Later> {
        // It is read in the block that paid it first.
        let first = {
            let reader = self.reader()?;
            let mut history = reader.history_iter(AddrId(id)).map_err(|_| NO_INDEX)?;
            history.next().ok_or(NO_INDEX)?.map_err(|_| NO_INDEX)?.0
        };
        self.fetch(source, first.height)?;
        let reader = self.reader()?;
        let peers = self.peers.as_mut().ok_or(NO_PEER)?;
        // Checked against the index by its hash, so never a wrong one.
        let script = self.cache.script_of(&reader, peers, AddrId(id));
        let script = script.ok().flatten().ok_or(NO_PEER)?;

        Ok(written(&script))
    }

    /// The id of the transaction `at`, and the written forms of the addresses
    /// it pays: its block has them all.
    #[allow(clippy::type_complexity)]
    fn tx(
        &mut self,
        source: &mut impl FnMut() -> Option<S>,
        at: At,
    ) -> Result<(String, Vec<(u32, Option<String>)>), Later> {
        self.fetch(source, Height(at.0))?;
        let reader = self.reader()?;
        let peers = self.peers.as_mut().ok_or(NO_PEER)?;
        let details = self
            .cache
            .tx_details(&reader, peers, Height(at.0), TxIndex(at.1));
        let details = details.ok().flatten().ok_or(NO_PEER)?;
        let mut outputs = Vec::new();
        for output in &details.outputs {
            // Looked up by its hash, so it is the index's own address.
            let hash = sha256::Hash::hash(output.script.as_bytes()).to_byte_array();
            if let Some(id) = reader.addr_id(&hash).map_err(|_| NO_INDEX)? {
                outputs.push((id.0, written(&output.script)));
            }
        }

        Ok((details.txid.to_string(), outputs))
    }
}

/// The written form of `script`, if it has one.
fn written(script: &ScriptBuf) -> Option<String> {
    Address::from_script(script, Network::Bitcoin)
        .ok()
        .map(|address| address.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use bitcoin::absolute::LockTime;
    use bitcoin::block::{Header, Version};
    use bitcoin::{
        Amount, Block, CompactTarget, PubkeyHash, PublicKey, Transaction, TxIn, TxMerkleNode,
        TxOut, transaction,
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
        // As the loader has it, once it has opened the index.
        let reader = SharedReader::default();
        let texts = Texts::retrying(
            Arc::clone(&reader),
            RAM,
            move || peer.take(),
            send,
            || {},
            retry,
        );
        // There is no address 9.
        texts.ask(vec![0, 1, 9]);
        let next = || updates.recv_timeout(Duration::from_secs(30)).unwrap();
        let trouble = |why| Update::TextTrouble(why);
        // While there is no reader, only why is told.
        assert_eq!(next(), trouble(Some("the index cannot be read")));
        *reader.lock().unwrap() = Some(Arc::new(Reader::open(dir.path(), RAM).unwrap()));

        let text = Address::from_script(&hashed, Network::Bitcoin).unwrap();
        let text = Some(text.to_string());
        // The peer fails once. Every change of why is told before what came.
        let mut told = Vec::new();
        while told.len() < 2 {
            match next() {
                Update::TextTrouble(_) => {}
                update => told.push(update),
            }
        }
        assert!(told.contains(&Update::Text { id: 1, text: None }));
        assert!(told.contains(&Update::Text {
            id: 0,
            text: text.clone()
        }));

        // A transaction brings the addresses it pays with its id.
        texts.ask_txid((0, 0));
        let txid = paying(&scripts).txdata[0].compute_txid().to_string();
        let told: Vec<_> = std::iter::from_fn(|| updates.recv_timeout(retry * 10).ok())
            .filter(|update| !matches!(update, Update::TextTrouble(_)))
            .collect();
        assert_eq!(
            told,
            vec![
                Update::Txid { at: (0, 0), txid },
                Update::Text { id: 0, text },
                Update::Text { id: 1, text: None },
            ]
        );
    }
}
