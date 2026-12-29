//! The unspent coins: the `coins` crate holds those of the blocks that no
//! reorg can reach, and the changes of the newer blocks lie over it in
//! memory.

use std::collections::{HashMap, HashSet, VecDeque};

use codec::primitives::{AddrId, Height};
use codec::records::utxo::{UtxoKey, UtxoValue};
use coins::{BalancesOnDisk, CoinStore, CoinsOnDisk};

use crate::Error;
use crate::ram::ROW_BYTES;

/// Its number among the parts of the logs' list.
pub(crate) const COINS: u8 = 3;

pub(crate) type Coins = CoinStore<CoinsOnDisk, BalancesOnDisk>;
pub(crate) type Save = coins::Save<CoinsOnDisk, BalancesOnDisk>;

/// What [`Unspent::settle`] moved into the store.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Settled {
    /// History rows and new addresses of the blocks.
    pub(crate) rows: u64,
    /// Coins they created and spent.
    pub(crate) coins: u64,
}

/// A block that the coins below have not taken.
struct NewBlock {
    created: Vec<(UtxoKey, UtxoValue)>,
    spent: Vec<(UtxoKey, UtxoValue)>,
    /// History rows and new addresses of the block.
    rows: u64,
}

/// Notes in `over` what the block at `height` did to the coins it names.
fn mark(
    over: &mut HashMap<UtxoKey, (Option<UtxoValue>, u32)>,
    created: &[(UtxoKey, UtxoValue)],
    spent: &[(UtxoKey, UtxoValue)],
    height: u32,
) {
    for &(key, coin) in created {
        over.insert(key, (Some(coin), height));
    }
    for &(key, _) in spent {
        over.insert(key, (None, height));
    }
}

pub(crate) struct Unspent {
    pub(crate) store: Coins,
    /// The newer blocks, oldest first.
    newest: VecDeque<NewBlock>,
    /// The height of the first of them: the store has all before it.
    next: u32,
    /// What the newer blocks did to each coin they name, and the last of
    /// them to do it.
    over: HashMap<UtxoKey, (Option<UtxoValue>, u32)>,
}

impl Unspent {
    /// Over `store`, which holds the blocks below `next`.
    pub(crate) fn new(store: Coins, next: u32) -> Self {
        Self {
            store,
            newest: VecDeque::new(),
            next,
            over: HashMap::new(),
        }
    }

    /// The first block the store does not hold.
    pub(crate) fn next(&self) -> u32 {
        self.next
    }

    /// An unspent coin, or `None` if it is unknown or spent.
    pub(crate) fn get(&self, key: &UtxoKey) -> Result<Option<UtxoValue>, Error> {
        Ok(self.find(key)?.0)
    }

    /// An unspent coin, or `None` if it is unknown or spent, and whether
    /// memory had it, the newest blocks or the changes not yet saved.
    pub(crate) fn find(&self, key: &UtxoKey) -> Result<(Option<UtxoValue>, bool), Error> {
        match self.over.get(key) {
            Some(&(coin, _)) => Ok((coin, true)),
            None => Ok(self.store.find(key)?),
        }
    }

    /// About the memory the newer blocks take: the coins each created and
    /// spent, and the map over them.
    pub(crate) fn ram_bytes(&self) -> u64 {
        let listed: usize = self
            .newest
            .iter()
            .map(|block| block.created.len() + block.spent.len())
            .sum();
        let listed = listed * size_of::<(UtxoKey, UtxoValue)>();

        listed as u64 + self.over.len() as u64 * ROW_BYTES
    }

    /// Refuses a block whose coins do not fit: the store takes them only
    /// much later, when the logs already hold the block. `addresses` is
    /// the number of addresses with the block's.
    pub(crate) fn check(
        &self,
        created: &[(UtxoKey, UtxoValue)],
        spent: &[(UtxoKey, UtxoValue)],
        addresses: u32,
        height: u32,
    ) -> Result<(), Error> {
        let mut made = HashMap::with_capacity(created.len());
        for &(key, coin) in created {
            if coin.addr_id.0 >= addresses {
                return Err(Error::UnknownAddress {
                    height,
                    addr_id: coin.addr_id.0,
                });
            }
            // Only a repeated coinbase may create an unspent coin again.
            let held = self.get(&key)?;
            if made.insert(key, coin).is_some() || held.is_some_and(|held| !held.replaced_by(&coin))
            {
                return Err(coins::Error::CoinExists(key).into());
            }
        }

        let mut gone = HashSet::with_capacity(spent.len());
        for &(key, coin) in spent {
            let held = match made.get(&key) {
                Some(&held) => Some(held),
                None => self.get(&key)?,
            };
            let held = held
                .filter(|_| gone.insert(key))
                .ok_or(coins::Error::MissingCoin(key))?;
            if held != coin {
                return Err(coins::Error::CoinMismatch(key).into());
            }
        }

        Ok(())
    }

    /// Takes the coins of the next block, which [`Unspent::check`] passed.
    pub(crate) fn add(
        &mut self,
        created: Vec<(UtxoKey, UtxoValue)>,
        spent: Vec<(UtxoKey, UtxoValue)>,
        rows: u64,
    ) {
        let height = self.next + u32::try_from(self.newest.len()).expect("heights fit");
        mark(&mut self.over, &created, &spent, height);
        self.newest.push_back(NewBlock {
            created,
            spent,
            rows,
        });
    }

    /// Drops the blocks from `height` on, which the store must not hold.
    pub(crate) fn cut(&mut self, height: u32) {
        let keep = height.saturating_sub(self.next) as usize;
        self.newest.truncate(keep);
        // What the blocks left did, without those above them.
        self.over.clear();
        for (number, block) in (self.next..).zip(&self.newest) {
            mark(&mut self.over, &block.created, &block.spent, number);
        }
    }

    /// Moves the blocks below `end` into the store.
    pub(crate) fn settle(&mut self, end: u32) -> Result<Settled, Error> {
        let mut settled = Settled::default();
        while self.next < end {
            let Some(block) = self.newest.pop_front() else {
                break;
            };
            self.store
                .apply(Height(self.next), &block.created, &block.spent)?;
            for (key, _) in block.created.iter().chain(&block.spent) {
                if self.over.get(key).is_some_and(|&(_, by)| by == self.next) {
                    self.over.remove(key);
                }
            }
            settled.rows += block.rows;
            settled.coins += (block.created.len() + block.spent.len()) as u64;
            self.next += 1;
        }

        Ok(settled)
    }

    /// The balance of an address as the store has it.
    pub(crate) fn balance(&self, addr_id: AddrId) -> Result<u64, Error> {
        Ok(self.store.balance(addr_id)?)
    }
}
