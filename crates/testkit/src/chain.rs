//! Random chains from a seed, with reorgs, and the answers they should give.
//!
//! [`Expected`] is worked out from the blocks alone, with none of the code it
//! checks: not the block preparation of `ingest`, not an index and not the
//! engine.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use bitcoin::absolute::LockTime;
use bitcoin::block::{Header, Version};
use bitcoin::hashes::{Hash, sha256};
use bitcoin::pow::CompactTarget;
use bitcoin::transaction::Version as TxVersion;
use bitcoin::{
    Amount, Block, BlockHash, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxMerkleNode,
    TxOut, Witness,
};
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksEntry, LinksKey, LinksValue};
use codec::records::sources::Source;
use codec::records::utxo::{UtxoKey, UtxoValue};

/// The deepest reorg.
const DEPTH: usize = 100;

/// The most links one transaction has counted under its day. One with more
/// is listed on its own.
const MAX_EDGE_PAIRS: usize = 10_000;

/// How many addresses come back again and again.
const REGULARS: u64 = 40;

/// What happens to a chain.
#[derive(Debug, Clone)]
pub enum Step {
    /// A block on top.
    Block(Block),
    /// The last blocks go, this many. The new branch follows, and it ends
    /// up longer than the one it replaces.
    Reorg(usize),
    /// A reorg that removes this many blocks is asked for. It is too deep:
    /// it must be refused, and change nothing.
    Refused(usize),
}

/// How often each hard case came up, so that a test can tell it did.
#[derive(Debug, Default, Clone, Copy)]
pub struct Seen {
    pub repeated_coinbases: usize,
    pub spends_in_the_same_block: usize,
    pub change_to_an_input_address: usize,
    pub an_address_paid_twice: usize,
    pub op_returns: usize,
    pub zero_values: usize,
    pub mined_again: usize,
    pub reorgs_in_a_row: usize,
    pub refused_reorgs: usize,
}

/// `SplitMix64`: enough for tests, and the same on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    fn index(&mut self, len: usize) -> usize {
        usize::try_from(self.below(len as u64)).unwrap()
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// The unspent coins: the script and value of each.
type Coins = BTreeMap<OutPoint, (ScriptBuf, u64)>;

fn apply(coins: &mut Coins, block: &Block) {
    for (position, tx) in block.txdata.iter().enumerate() {
        if position != 0 {
            for input in &tx.input {
                coins.remove(&input.previous_output).unwrap();
            }
        }
        let txid = tx.compute_txid();
        for (vout, output) in (0..).zip(&tx.output) {
            if !output.script_pubkey.is_op_return() {
                coins.insert(
                    OutPoint::new(txid, vout),
                    (output.script_pubkey.clone(), output.value.to_sat()),
                );
            }
        }
    }
}

struct Generator {
    rng: Rng,
    chain: Vec<Block>,
    coins: Coins,
    /// Numbers the coinbases and the new addresses, never twice.
    fresh: u64,
    /// Transactions of blocks a reorg removed, to mine again.
    removed: Vec<Transaction>,
    steps: Vec<Step>,
    seen: Seen,
}

impl Generator {
    fn script(&mut self) -> ScriptBuf {
        let number = if self.rng.chance(60) {
            self.rng.below(REGULARS)
        } else {
            self.fresh += 1;
            REGULARS + self.fresh
        };

        ScriptBuf::from_bytes([b"a".as_slice(), &number.to_be_bytes()].concat())
    }

    /// Outputs to random addresses. `spent` are the scripts of the inputs.
    fn outputs(&mut self, spent: &[ScriptBuf], budget: u64) -> Vec<TxOut> {
        let mut outputs: Vec<TxOut> = Vec::new();
        for _ in 0..=self.rng.below(3) {
            let script_pubkey = if self.rng.chance(10) {
                self.seen.op_returns += 1;
                ScriptBuf::new_op_return(b"satoscope")
            } else if !spent.is_empty() && self.rng.chance(20) {
                self.seen.change_to_an_input_address += 1;
                spent[self.rng.index(spent.len())].clone()
            } else if !outputs.is_empty() && self.rng.chance(15) {
                let other = self.rng.index(outputs.len());
                let script = outputs[other].script_pubkey.clone();
                self.seen.an_address_paid_twice += usize::from(!script.is_op_return());
                script
            } else {
                self.script()
            };
            let value = if self.rng.chance(8) {
                self.seen.zero_values += 1;
                0
            } else {
                self.rng.below(budget / 4 + 2)
            };
            outputs.push(TxOut {
                value: Amount::from_sat(value),
                script_pubkey,
            });
        }

        outputs
    }

    /// An earlier coinbase whose coins are all unspent, to mine once more,
    /// as happened twice in Bitcoin.
    fn coinbase_to_repeat(&mut self) -> Option<Transaction> {
        let candidates: Vec<&Transaction> = self
            .chain
            .iter()
            .map(|block| &block.txdata[0])
            .filter(|tx| {
                let txid = tx.compute_txid();
                let mut outputs = (0..)
                    .zip(&tx.output)
                    .filter(|(_, output)| !output.script_pubkey.is_op_return())
                    .peekable();
                outputs.peek().is_some()
                    && outputs.all(|(vout, _)| self.coins.contains_key(&OutPoint::new(txid, vout)))
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }

        Some(candidates[self.rng.index(candidates.len())].clone())
    }

    fn coinbase(&mut self) -> Transaction {
        if self.rng.chance(4)
            && let Some(earlier) = self.coinbase_to_repeat()
        {
            self.seen.repeated_coinbases += 1;
            return earlier;
        }

        self.fresh += 1;
        let number = self.fresh;
        let output = self.outputs(&[], 5_000_000_000);

        transaction(
            vec![input(
                OutPoint::null(),
                ScriptBuf::from_bytes(number.to_be_bytes().to_vec()),
            )],
            output,
        )
    }

    fn block(&mut self) {
        let coinbase = self.coinbase();
        let coinbase_txid = coinbase.compute_txid();
        // A block may not spend its own coinbase, repeated or not.
        let mut coins = self.coins.clone();
        let mut created = BTreeSet::new();
        let mut add = |coins: &mut Coins, tx: &Transaction| {
            let txid = tx.compute_txid();
            for (vout, output) in (0..).zip(&tx.output) {
                if !output.script_pubkey.is_op_return() {
                    let outpoint = OutPoint::new(txid, vout);
                    created.insert(outpoint);
                    coins.insert(
                        outpoint,
                        (output.script_pubkey.clone(), output.value.to_sat()),
                    );
                }
            }
        };
        coins.retain(|outpoint, _| outpoint.txid != coinbase_txid);
        let mut txs = vec![coinbase];
        let mut recent: Vec<OutPoint> = Vec::new();

        // Some of what a reorg removed comes back.
        let mut waiting = Vec::new();
        for tx in std::mem::take(&mut self.removed) {
            let ready = tx.input.iter().all(|input| {
                input.previous_output.txid != coinbase_txid
                    && coins.contains_key(&input.previous_output)
            });
            if ready && self.rng.chance(40) {
                for input in &tx.input {
                    coins.remove(&input.previous_output);
                }
                add(&mut coins, &tx);
                txs.push(tx);
                self.seen.mined_again += 1;
            } else {
                waiting.push(tx);
            }
        }
        self.removed = waiting;

        for _ in 0..self.rng.below(6) {
            let mut inputs = Vec::new();
            let mut scripts = Vec::new();
            let mut budget = 0;
            for _ in 0..=self.rng.below(2) {
                if coins.is_empty() {
                    break;
                }
                recent.retain(|outpoint| coins.contains_key(outpoint));
                let outpoint = if !recent.is_empty() && self.rng.chance(30) {
                    recent[self.rng.index(recent.len())]
                } else {
                    *coins.keys().nth(self.rng.index(coins.len())).unwrap()
                };
                let (script, value) = coins.remove(&outpoint).unwrap();
                inputs.push(input(outpoint, ScriptBuf::new()));
                scripts.push(script);
                budget += value;
            }
            if inputs.is_empty() {
                break;
            }
            let outputs = self.outputs(&scripts, budget);
            let tx = transaction(inputs, outputs);
            let txid = tx.compute_txid();
            recent.extend(
                (0..)
                    .zip(&tx.output)
                    .filter(|(_, output)| !output.script_pubkey.is_op_return())
                    .map(|(vout, _)| OutPoint::new(txid, vout)),
            );
            add(&mut coins, &tx);
            txs.push(tx);
        }

        let in_block: BTreeSet<_> = txs.iter().skip(1).map(Transaction::compute_txid).collect();
        self.seen.spends_in_the_same_block += txs
            .iter()
            .skip(1)
            .flat_map(|tx| &tx.input)
            .filter(|input| in_block.contains(&input.previous_output.txid))
            .count();

        let (prev, time) = self
            .chain
            .last()
            .map_or((BlockHash::all_zeros(), 1_231_006_505), |block| {
                (block.block_hash(), block.header.time)
            });
        // About four blocks a day. Some go back in time, and some skip days.
        let time = if self.rng.chance(15) {
            time - 30_000
        } else if self.rng.chance(2) {
            time + 4 * 86_400
        } else {
            time + 1_000 + u32::try_from(self.rng.below(40_000)).unwrap()
        };
        let block = block(prev, time, txs);
        apply(&mut self.coins, &block);
        self.chain.push(block.clone());
        self.steps.push(Step::Block(block));
    }

    fn blocks(&mut self, count: usize) {
        for _ in 0..count {
            self.block();
        }
    }

    /// Removes `depth` blocks and builds a branch that is longer.
    fn reorg(&mut self, depth: usize) {
        let kept = self.chain.len() - depth;
        for block in self.chain.drain(kept..) {
            self.removed.extend(block.txdata.into_iter().skip(1));
        }
        self.coins = Coins::new();
        for block in &self.chain {
            apply(&mut self.coins, block);
        }
        self.steps.push(Step::Reorg(depth));

        let extra = 1 + self.rng.index(4);
        self.blocks(depth + extra);
    }
}

/// A chain that grows past 300 blocks with reorgs of 1 and of 100 blocks,
/// others in between, two in a row, and one of 101 blocks to be refused.
#[must_use]
pub fn generate(seed: u64) -> (Vec<Step>, Seen) {
    let mut generator = Generator {
        rng: Rng(seed),
        chain: Vec::new(),
        coins: Coins::new(),
        fresh: 0,
        removed: Vec::new(),
        steps: Vec::new(),
        seen: Seen::default(),
    };
    let start = 110 + generator.rng.index(30);
    generator.blocks(start);

    let mut depths = vec![
        1,
        DEPTH,
        2 + generator.rng.index(98),
        2 + generator.rng.index(10),
    ];
    while !depths.is_empty() {
        let next = generator.rng.index(depths.len());
        let depth = depths.swap_remove(next);
        generator.reorg(depth);
        // Right after the deepest one, one block more is too many.
        if depth == DEPTH {
            generator.steps.push(Step::Refused(DEPTH + 1));
            generator.seen.refused_reorgs += 1;
        }
        // Sometimes the next one comes at once.
        if depths.len() % 2 == 1 {
            generator.seen.reorgs_in_a_row += 1;
        } else {
            let grow = 1 + generator.rng.index(60);
            generator.blocks(grow);
        }
    }
    let grow = 320_usize.saturating_sub(generator.chain.len());
    generator.blocks(grow);

    (generator.steps, generator.seen)
}

fn input(previous_output: OutPoint, script_sig: ScriptBuf) -> TxIn {
    TxIn {
        previous_output,
        script_sig,
        sequence: Sequence::MAX,
        witness: Witness::new(),
    }
}

fn transaction(input: Vec<TxIn>, output: Vec<TxOut>) -> Transaction {
    Transaction {
        version: TxVersion::TWO,
        lock_time: LockTime::ZERO,
        input,
        output,
    }
}

/// The merkle root is not a real one, but it gives blocks with different
/// transactions different hashes.
fn block(prev_blockhash: BlockHash, time: u32, txdata: Vec<Transaction>) -> Block {
    let txids: Vec<u8> = txdata
        .iter()
        .flat_map(|tx| tx.compute_txid().to_byte_array())
        .collect();

    Block {
        header: Header {
            version: Version::ONE,
            prev_blockhash,
            merkle_root: TxMerkleNode::hash(&txids),
            time,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        },
        txdata,
    }
}

/// A transaction of [`coinjoins`] that a grouping has to get right.
#[derive(Debug, Clone, Copy)]
pub struct Shape {
    pub what: &'static str,
    /// The block it is in, and its place there.
    pub height: usize,
    pub tx_index: usize,
    /// Whether the rule of 5 leaves it out as a likely `CoinJoin`.
    pub skipped: bool,
}

/// Builds the chain of [`coinjoins`].
#[derive(Default)]
struct Shaped {
    blocks: Vec<Block>,
    shapes: Vec<Shape>,
    /// Numbers the addresses, never twice.
    addresses: u64,
}

impl Shaped {
    fn address(&mut self) -> u64 {
        self.addresses += 1;
        self.addresses
    }

    fn fresh<const N: usize>(&mut self) -> [u64; N] {
        std::array::from_fn(|_| self.address())
    }

    /// A block a day after the last one. Its coinbase pays `coins`, or a new
    /// address if there are none, and `txs` follow.
    fn mine(&mut self, coins: &[(u64, u64)], txs: Vec<Transaction>) -> &Transaction {
        let height = u32::try_from(self.blocks.len()).unwrap();
        let prev = self
            .blocks
            .last()
            .map_or_else(BlockHash::all_zeros, Block::block_hash);
        let outputs = if coins.is_empty() {
            vec![paid(self.address(), 50)]
        } else {
            coins.iter().map(|&(to, value)| paid(to, value)).collect()
        };
        let number = ScriptBuf::from_bytes(height.to_be_bytes().to_vec());
        let coinbase = transaction(vec![input(OutPoint::null(), number)], outputs);
        let txs = std::iter::once(coinbase).chain(txs).collect();
        self.blocks
            .push(block(prev, 1_231_006_505 + height * 86_400, txs));

        &self.blocks.last().unwrap().txdata[0]
    }

    /// A coin of 100 for each of `to`, which may name an address twice.
    fn fund(&mut self, to: &[u64]) -> Vec<OutPoint> {
        let coins: Vec<_> = to.iter().map(|&to| (to, 100)).collect();
        let txid = self.mine(&coins, Vec::new()).compute_txid();

        (0..u32::try_from(to.len()).unwrap())
            .map(|vout| OutPoint::new(txid, vout))
            .collect()
    }

    /// Spends `coins` to `to` in a block of its own, and returns the coins
    /// this makes.
    fn spend(
        &mut self,
        what: &'static str,
        skipped: bool,
        coins: &[OutPoint],
        to: &[(u64, u64)],
    ) -> Vec<OutPoint> {
        let inputs = coins
            .iter()
            .map(|&coin| input(coin, ScriptBuf::new()))
            .collect();
        let outputs = to.iter().map(|&(to, value)| paid(to, value)).collect();
        let tx = transaction(inputs, outputs);
        let txid = tx.compute_txid();
        self.shapes.push(Shape {
            what,
            height: self.blocks.len(),
            tx_index: 1,
            skipped,
        });
        self.mine(&[], vec![tx]);

        (0..u32::try_from(to.len()).unwrap())
            .map(|vout| OutPoint::new(txid, vout))
            .collect()
    }

    /// Funds `from`, and spends it all to `outputs` new addresses, `value`
    /// each.
    fn pay_out(
        &mut self,
        what: &'static str,
        skipped: bool,
        from: &[u64],
        outputs: usize,
        value: u64,
    ) {
        let coins = self.fund(from);
        let to: Vec<_> = (0..outputs).map(|_| (self.address(), value)).collect();
        self.spend(what, skipped, &coins, &to);
    }
}

fn paid(to: u64, value: u64) -> TxOut {
    TxOut {
        value: Amount::from_sat(value),
        script_pubkey: ScriptBuf::from_bytes([b"c".as_slice(), &to.to_be_bytes()].concat()),
    }
}

/// A chain of its own, without reorgs, with the transactions a grouping of
/// addresses (#27) and its `CoinJoin` rule (#28) are most likely to get
/// wrong. Every shape spends addresses of its own, so that a join that should
/// not be made shows. The last shape is 101 blocks below the tip, so that a
/// grouping may take all of them.
#[must_use]
pub fn coinjoins() -> (Vec<Block>, Vec<Shape>) {
    let mut chain = Shaped::default();

    let five = chain.fresh::<5>();
    chain.pay_out("5 inputs and 5 equal outputs", true, &five, 5, 90);
    let four = chain.fresh::<4>();
    chain.pay_out("4 inputs and 5 equal outputs", false, &four, 5, 70);
    let five = chain.fresh::<5>();
    chain.pay_out("5 inputs and 4 equal outputs", false, &five, 4, 90);
    // Left out by a limit of 3, not by one of 5.
    let three = chain.fresh::<3>();
    chain.pay_out("3 inputs and 3 equal outputs", false, &three, 3, 90);
    let one = chain.fresh::<1>();
    chain.pay_out("a payout from 1 input", false, &one, 12, 8);
    let two = chain.fresh::<2>();
    chain.pay_out("a payout from 2 inputs", false, &two, 10, 19);
    let many = chain.fresh::<40>();
    chain.pay_out("40 inputs consolidated", false, &many, 1, 3_900);

    let four = chain.fresh::<4>();
    let from = [four[0], four[1], four[2], four[3], four[0]];
    chain.pay_out("5 coins of 4 addresses", false, &from, 5, 90);
    let inputs = chain.fresh::<5>();
    let coins = chain.fund(&inputs);
    let paid_to = chain.fresh::<4>();
    let to = [0, 0, 1, 2, 3].map(|one| (paid_to[one], 90));
    chain.spend("5 equal amounts, 2 to one address", false, &coins, &to);
    let five = chain.fresh::<6>().map(|to| (to, 50));
    chain.mine(&five, Vec::new());
    chain.shapes.push(Shape {
        what: "a coinbase with 6 equal outputs",
        height: chain.blocks.len() - 1,
        tx_index: 0,
        skipped: false,
    });

    // Two groups, joined much later.
    let left = chain.fresh::<2>();
    let right = chain.fresh::<2>();
    let one = chain.fund(&[left[0], left[1], left[0]]);
    let other = chain.fund(&[right[0], right[1], right[0]]);
    let to = [(chain.address(), 200)];
    chain.spend("the first of two groups", false, &one[..2], &to);
    let to = [(chain.address(), 200)];
    chain.spend("the second of two groups", false, &other[..2], &to);

    // One group that takes 20 new addresses a day, past the 511 members of
    // a page of the grouping's files.
    let anchor = chain.address();
    let mut kept = chain.fund(&[anchor])[0];
    let mut total = 100;
    for _ in 0..27 {
        let new = chain.fresh::<20>();
        let mut coins = chain.fund(&new);
        coins.push(kept);
        total += 2_000;
        kept = chain.spend("a day of the big group", false, &coins, &[(anchor, total)])[0];
    }

    let to = [(chain.address(), 200)];
    chain.spend("the two groups joined", false, &[one[2], other[2]], &to);

    for _ in 0..101 {
        chain.mine(&[], Vec::new());
    }

    (chain.blocks, chain.shapes)
}

/// What a block should leave behind.
#[derive(Debug, Clone)]
pub struct ExpectedBlock {
    pub hash: [u8; 32],
    pub header_time: u32,
    pub first_addr_id: u32,
    pub links: Vec<LinksValue>,
    /// The day it counts for: its own, or a later one of a block before it.
    pub day: u32,
}

/// The links between addresses, counted by day.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Edges {
    /// (day, from, to) to the number of transactions with `from` among its
    /// inputs and `to` among its outputs.
    pub counts: BTreeMap<(u32, u32, u32), u32>,
    /// (day, height, `tx_index`) of each transaction with more than 10,000
    /// links, which `counts` leaves out.
    pub big: BTreeSet<(u32, u32, u32)>,
}

/// What an index of a chain should answer.
#[derive(Debug, Default)]
pub struct Expected {
    pub blocks: Vec<ExpectedBlock>,
    /// The script hash of each address, at its `addr_id`.
    pub addresses: Vec<[u8; 32]>,
    /// (`addr_id`, height, `tx_index`) to the balance after it.
    pub history: BTreeMap<(u32, u32, u32), u64>,
    /// The last balance of each address that has a history.
    pub balances: BTreeMap<u32, u64>,
    /// (txid, vout) to (`addr_id`, value).
    pub coins: BTreeMap<([u8; 32], u32), (u32, u64)>,
    /// Each spent coin, as (`addr_id`, height and `tx_index` of the maker,
    /// vout), to the (height, `tx_index`) of the spender.
    pub spends: BTreeMap<(u32, u32, u32, u32), (u32, u32)>,
    /// The coins each block makes and spends.
    pub block_coins: Vec<BlockCoins>,
}

/// The coins one block makes and spends.
#[derive(Debug, Default, Clone)]
pub struct BlockCoins {
    pub created: Vec<(UtxoKey, UtxoValue)>,
    pub spent: Vec<(UtxoKey, UtxoValue)>,
    /// The coins each transaction spends, in `vin` order: `spent`, by
    /// transaction. A coinbase spends none.
    pub sources: Vec<Vec<Source>>,
}

/// Each address once, in order of first appearance, with its coins summed.
fn summed(coins: &[(u32, u64)]) -> Vec<LinksEntry> {
    let mut entries: Vec<LinksEntry> = Vec::new();
    for &(addr_id, amount) in coins {
        match entries.iter_mut().find(|entry| entry.addr_id.0 == addr_id) {
            Some(entry) => entry.amount += amount,
            None => entries.push(LinksEntry {
                addr_id: AddrId(addr_id),
                amount,
            }),
        }
    }

    entries
}

fn utxo(
    (txid, vout): ([u8; 32], u32),
    (addr_id, amount): (u32, u64),
    made: LinksKey,
) -> (UtxoKey, UtxoValue) {
    let value = UtxoValue {
        addr_id: AddrId(addr_id),
        amount,
        made,
    };

    (UtxoKey { txid, vout }, value)
}

fn amount_of(side: &[LinksEntry], addr_id: u32) -> u64 {
    side.iter()
        .find(|entry| entry.addr_id.0 == addr_id)
        .map_or(0, |entry| entry.amount)
}

impl Expected {
    /// The answers for `chain`, which starts at the first block.
    ///
    /// # Panics
    ///
    /// Panics if a transaction spends a coin the chain does not have.
    #[must_use]
    pub fn of(chain: &[Block]) -> Self {
        let mut expected = Self::default();
        let mut ids: HashMap<[u8; 32], u32> = HashMap::new();
        // The transaction that made each unspent coin.
        let mut makers: HashMap<([u8; 32], u32), LinksKey> = HashMap::new();
        let mut day = 0;

        for (height, block) in (0..).zip(chain) {
            let first_addr_id = u32::try_from(expected.addresses.len()).unwrap();
            let mut links = Vec::new();
            let mut block_coins = BlockCoins::default();

            for (tx_index, tx) in (0..).zip(&block.txdata) {
                let txid = tx.compute_txid().to_byte_array();
                let here = LinksKey {
                    height: Height(height),
                    tx_index: TxIndex(tx_index),
                };
                let mut spent = Vec::new();
                let mut sources = Vec::new();
                if tx_index != 0 {
                    for input in &tx.input {
                        let outpoint = input.previous_output;
                        let key = (outpoint.txid.to_byte_array(), outpoint.vout);
                        let coin = expected.coins.remove(&key).unwrap();
                        spent.push(coin);
                        let maker = makers.remove(&key).unwrap();
                        let spent_coin = utxo(key, coin, maker);
                        block_coins.spent.push(spent_coin);
                        sources.push(Source::from(spent_coin.1));
                        let coin = (coin.0, maker.height.0, maker.tx_index.0, key.1);
                        expected.spends.insert(coin, (height, tx_index));
                    }
                }
                block_coins.sources.push(sources);

                let mut made = Vec::new();
                let mut lost = Vec::new();
                for (vout, output) in (0..).zip(&tx.output) {
                    let script = output.script_pubkey.as_bytes();
                    // OP_RETURN is opcode 0x6a.
                    if script.first() == Some(&0x6a) {
                        continue;
                    }
                    let hash = sha256::Hash::hash(script).to_byte_array();
                    let next = u32::try_from(expected.addresses.len()).unwrap();
                    let addr_id = *ids.entry(hash).or_insert(next);
                    if addr_id == next {
                        expected.addresses.push(hash);
                    }
                    let coin = (addr_id, output.value.to_sat());
                    made.push(coin);
                    // A repeated coinbase makes the earlier coin of the
                    // same name unspendable: it counts as spent here.
                    if let Some(earlier) = expected.coins.insert((txid, vout), coin) {
                        assert_eq!(tx_index, 0, "only a coinbase repeats");
                        lost.push(earlier);
                    } else {
                        block_coins.created.push(utxo((txid, vout), coin, here));
                        makers.insert((txid, vout), here);
                    }
                }
                if !lost.is_empty() {
                    spent = lost;
                }

                let row = LinksValue {
                    inputs: summed(&spent),
                    outputs: summed(&made),
                };
                let touched: BTreeSet<u32> = spent
                    .iter()
                    .chain(&made)
                    .map(|&(addr_id, _)| addr_id)
                    .collect();
                for addr_id in touched {
                    let balance = expected.balances.entry(addr_id).or_default();
                    *balance = *balance + amount_of(&row.outputs, addr_id)
                        - amount_of(&row.inputs, addr_id);
                    expected
                        .history
                        .insert((addr_id, height, tx_index), *balance);
                }
                links.push(row);
            }

            expected.block_coins.push(block_coins);
            day = day.max(block.header.time / 86_400);
            expected.blocks.push(ExpectedBlock {
                hash: block.block_hash().to_byte_array(),
                header_time: block.header.time,
                first_addr_id,
                links,
                day,
            });
        }

        expected
    }

    /// The last block that a save must have counted into the day rollups:
    /// the last of a day whose next day starts more than 100 blocks below
    /// the tip.
    ///
    /// # Panics
    ///
    /// Panics if the chain has more blocks than a height can number.
    #[must_use]
    pub fn closed(&self) -> Option<u32> {
        let tip = self.blocks.len().checked_sub(1)?;

        (1..=tip.checked_sub(DEPTH)?)
            .rev()
            .find(|&next| self.blocks[next].day > self.blocks[next - 1].day)
            .map(|next| u32::try_from(next - 1).unwrap())
    }

    /// The day rollups up to the block `last`: (day, `addr_id`) to the
    /// number of transactions with the address as input and as output.
    #[must_use]
    pub fn rollups(&self, last: u32) -> BTreeMap<(u32, u32), (u32, u32)> {
        let mut counts: BTreeMap<(u32, u32), (u32, u32)> = BTreeMap::new();
        for block in self.blocks.iter().take(last as usize + 1) {
            for (tx_index, row) in block.links.iter().enumerate() {
                // A coinbase has no input of its own.
                if tx_index != 0 {
                    for entry in &row.inputs {
                        counts.entry((block.day, entry.addr_id.0)).or_default().0 += 1;
                    }
                }
                for entry in &row.outputs {
                    counts.entry((block.day, entry.addr_id.0)).or_default().1 += 1;
                }
            }
        }

        counts
    }

    /// The links between addresses up to the block `last`. Each input
    /// address of a transaction links to each output address but itself. A
    /// coinbase makes none.
    #[must_use]
    pub fn edges(&self, last: u32) -> Edges {
        let mut edges = Edges::default();
        for (height, block) in (0..).zip(self.blocks.iter().take(last as usize + 1)) {
            for (tx_index, row) in (0..).zip(&block.links).skip(1) {
                let pairs: Vec<(u32, u32)> = row
                    .inputs
                    .iter()
                    .flat_map(|from| {
                        row.outputs
                            .iter()
                            .filter(|to| to.addr_id != from.addr_id)
                            .map(|to| (from.addr_id.0, to.addr_id.0))
                    })
                    .collect();
                if pairs.len() > MAX_EDGE_PAIRS {
                    edges.big.insert((block.day, height, tx_index));
                    continue;
                }
                for (from, to) in pairs {
                    *edges.counts.entry((block.day, from, to)).or_default() += 1;
                }
            }
        }

        edges
    }

    /// The addresses a coinbase paid, up to the block `last`.
    #[must_use]
    pub fn miners(&self, last: u32) -> BTreeSet<u32> {
        self.blocks
            .iter()
            .take(last as usize + 1)
            .flat_map(|block| &block.links[0].outputs)
            .map(|entry| entry.addr_id.0)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shapes_are_what_they_say() {
        let (chain, shapes) = coinjoins();
        let expected = Expected::of(&chain);
        // Each address's group, the plain way.
        let mut group: Vec<usize> = (0..expected.addresses.len()).collect();
        for block in &expected.blocks {
            for (tx_index, row) in block.links.iter().enumerate().skip(1) {
                let height = usize::try_from(block.header_time - 1_231_006_505).unwrap() / 86_400;
                let shape = shapes
                    .iter()
                    .find(|shape| (shape.height, shape.tx_index) == (height, tx_index))
                    .unwrap();
                let equal = row.outputs.iter().any(|one| {
                    let same = |other: &&LinksEntry| other.amount == one.amount;
                    row.outputs.iter().filter(same).count() >= 5
                });
                assert_eq!(
                    row.inputs.len() >= 5 && equal,
                    shape.skipped,
                    "{}",
                    shape.what
                );
                if shape.skipped {
                    continue;
                }
                for other in &row.inputs {
                    let from = group[other.addr_id.0 as usize];
                    let to = group[row.inputs[0].addr_id.0 as usize];
                    for one in &mut group {
                        if *one == from {
                            *one = to;
                        }
                    }
                }
            }
        }

        let size = |of: usize| group.iter().filter(|&&one| one == of).count();
        let skipped = &expected.blocks[shapes[0].height].links[1].inputs;
        assert_eq!(skipped.len(), 5);
        for entry in skipped {
            assert_eq!(size(group[entry.addr_id.0 as usize]), 1);
        }
        assert!(group.iter().any(|&one| size(one) == 541), "no big group");
        let joined = &expected.blocks[shapes.last().unwrap().height].links[1].inputs;
        assert_eq!(size(group[joined[0].addr_id.0 as usize]), 4);
        let last = shapes.iter().map(|shape| shape.height).max().unwrap();
        assert_eq!(last + 102, chain.len());
    }

    fn pay(to: u64) -> TxOut {
        TxOut {
            value: Amount::from_sat(1),
            script_pubkey: ScriptBuf::from_bytes([b"a".as_slice(), &to.to_be_bytes()].concat()),
        }
    }

    /// One coinbase paying address 0 twice, and the block that spends both
    /// coins to `outputs`.
    fn spending(outputs: Vec<TxOut>) -> Expected {
        let coinbase = |number: u8, output| {
            transaction(
                vec![input(OutPoint::null(), ScriptBuf::from_bytes(vec![number]))],
                output,
            )
        };
        let first = block(
            BlockHash::all_zeros(),
            86_400,
            vec![coinbase(1, vec![pay(0), pay(0)])],
        );
        let paid = first.txdata[0].compute_txid();
        let spend = transaction(
            (0..2)
                .map(|vout| input(OutPoint::new(paid, vout), ScriptBuf::new()))
                .collect(),
            outputs,
        );
        let second = block(
            first.block_hash(),
            86_401,
            vec![coinbase(2, vec![pay(0)]), spend],
        );

        Expected::of(&[first, second])
    }

    #[test]
    fn a_link_is_counted_once_a_transaction_and_never_to_itself() {
        let expected = spending(vec![pay(0), pay(1), pay(1), pay(2)]);

        let edges = expected.edges(1);

        assert_eq!(
            edges.counts,
            BTreeMap::from([((1, 0, 1), 1), ((1, 0, 2), 1)])
        );
        assert!(edges.big.is_empty());
        assert_eq!(expected.edges(0), Edges::default());
    }

    #[test]
    fn a_transaction_with_more_than_the_limit_of_links_is_listed_instead() {
        let most = MAX_EDGE_PAIRS as u64;

        // Address 0 to itself is no link, so this is the limit exactly.
        let edges = spending((0..=most).map(pay).collect()).edges(1);
        assert_eq!(edges.counts.len(), MAX_EDGE_PAIRS);
        assert!(edges.big.is_empty());

        let edges = spending((0..=most + 1).map(pay).collect()).edges(1);
        assert!(edges.counts.is_empty());
        assert_eq!(edges.big, BTreeSet::from([(1, 1, 1)]));
    }
}
