//! What the index does not hold about a transaction: its txid, the coins it
//! spends, and the script and value of each output (#34). They come from the
//! block, which is fetched, and kept for a while in memory only.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bitcoin::hashes::Hash;
use bitcoin::{Block, BlockHash, OutPoint, ScriptBuf, Transaction, TxIn, TxOut, Txid};
use codec::primitives::{AddrId, Height, TxIndex};
use engine::Reader;
use ingest::block_source::BlockAccess;
use lru::LruCache;

use crate::{QueryError, find};

/// The details of a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxDetails {
    /// Its id.
    pub txid: Txid,

    /// The coins it spends, in order. Empty for a coinbase.
    pub inputs: Vec<OutPoint>,

    /// The coins it makes, in order, `OP_RETURN` excluded.
    pub outputs: Vec<Output>,
}

/// An output of a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Its position in the transaction.
    pub vout: u32,

    /// Its scriptPubKey.
    pub script: ScriptBuf,

    /// Its value, in satoshis.
    pub amount: u64,
}

/// The blocks fetched last, for any number of threads at once.
pub struct BlockCache {
    held: Mutex<Held>,
    most_bytes: usize,
    hits: AtomicU64,
    misses: AtomicU64,
}

struct Held {
    /// By hash, so that a reorg never gives a block that left the chain.
    blocks: LruCache<BlockHash, (Arc<Block>, usize)>,
    bytes: usize,
}

impl BlockCache {
    /// Keeps blocks as long as they take at most about `most_bytes` of
    /// memory. A block that is larger by itself is not kept.
    #[must_use]
    pub fn new(most_bytes: usize) -> Self {
        Self {
            held: Mutex::new(Held {
                blocks: LruCache::unbounded(),
                bytes: 0,
            }),
            most_bytes,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    /// The blocks found here, and those that had to be fetched, so far.
    #[must_use]
    pub fn hits_and_misses(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    /// The details of a transaction, or `None` if the index has none there.
    /// Its block is fetched from `source`, which each thread has for itself,
    /// unless it is held.
    ///
    /// # Errors
    ///
    /// Returns an error if the index cannot be read, or
    /// [`QueryError::Fetch`] if the block cannot be fetched.
    pub fn tx_details(
        &self,
        reader: &Reader,
        source: &mut impl BlockAccess,
        height: Height,
        tx_index: TxIndex,
    ) -> Result<Option<TxDetails>, QueryError> {
        let Some(record) = reader.block(height)? else {
            return Ok(None);
        };
        let hash = BlockHash::from_byte_array(record.hash);
        let block = self
            .block(source, hash)
            .map_err(|error| QueryError::Fetch {
                height: height.0,
                error: Box::new(error),
            })?;

        Ok(block.txdata.get(tx_index.0 as usize).map(details))
    }

    /// The scriptPubKey of an address, or `None` if the index has no such
    /// address. The index only holds its hash, so it is read in the block that
    /// paid it first.
    ///
    /// # Errors
    ///
    /// As [`BlockCache::tx_details`].
    pub fn script_of(
        &self,
        reader: &Reader,
        source: &mut impl BlockAccess,
        addr_id: AddrId,
    ) -> Result<Option<ScriptBuf>, QueryError> {
        let Some(first) = reader.history_iter(addr_id)?.next() else {
            return Ok(None);
        };
        let (key, _) = first?;
        let details = self.tx_details(reader, source, key.height, key.tx_index)?;
        for output in details.into_iter().flat_map(|details| details.outputs) {
            if find(reader, &output.script)? == Some(addr_id) {
                return Ok(Some(output.script));
            }
        }

        Err(QueryError::Mismatch {
            height: key.height,
            tx_index: key.tx_index,
        })
    }

    /// Fetches the block with `hash` from `source` and keeps it, if it is
    /// not held: for a caller that must not hold the index while a peer
    /// takes its time.
    ///
    /// # Errors
    ///
    /// Returns the error of the source.
    pub fn fetch<S: BlockAccess>(&self, source: &mut S, hash: BlockHash) -> Result<(), S::Error> {
        self.block(source, hash).map(|_| ())
    }

    /// The lock is let go while a block is fetched, so two threads may fetch
    /// the same one: that is only wasted work.
    fn block<S: BlockAccess>(
        &self,
        source: &mut S,
        hash: BlockHash,
    ) -> Result<Arc<Block>, S::Error> {
        let known = self
            .lock()
            .blocks
            .get(&hash)
            .map(|(block, _)| Arc::clone(block));
        if let Some(block) = known {
            self.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(block);
        }

        self.misses.fetch_add(1, Ordering::Relaxed);
        let block = Arc::new(source.block(hash)?);
        let bytes = memory_of(&block);
        if bytes <= self.most_bytes {
            let mut held = self.lock();
            held.bytes += bytes;
            if let Some((_, before)) = held.blocks.put(hash, (Arc::clone(&block), bytes)) {
                held.bytes -= before;
            }
            while held.bytes > self.most_bytes
                && let Some((_, (_, oldest))) = held.blocks.pop_lru()
            {
                held.bytes -= oldest;
            }
        }

        Ok(block)
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        // Nothing that holds the lock can leave it half changed.
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// About what a decoded block takes in memory, which is more than its size
/// on the wire.
fn memory_of(block: &Block) -> usize {
    let of_tx = |tx: &Transaction| {
        let inputs = tx
            .input
            .iter()
            .map(|input| size_of::<TxIn>() + input.script_sig.len() + input.witness.size());
        let outputs = tx
            .output
            .iter()
            .map(|output| size_of::<TxOut>() + output.script_pubkey.len());

        size_of::<Transaction>() + inputs.sum::<usize>() + outputs.sum::<usize>()
    };

    size_of::<Block>() + block.txdata.iter().map(of_tx).sum::<usize>()
}

fn details(tx: &Transaction) -> TxDetails {
    let inputs = if tx.is_coinbase() {
        Vec::new()
    } else {
        tx.input.iter().map(|input| input.previous_output).collect()
    };
    let outputs = (0..)
        .zip(&tx.output)
        .filter(|(_, output)| !output.script_pubkey.is_op_return())
        .map(|(vout, output)| Output {
            vout,
            script: output.script_pubkey.clone(),
            amount: output.value.to_sat(),
        })
        .collect();

    TxDetails {
        txid: tx.compute_txid(),
        inputs,
        outputs,
    }
}
