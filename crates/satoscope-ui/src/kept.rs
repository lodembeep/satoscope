//! What the loader has read of blocks, kept in memory: a scope that moves on
//! reads only the blocks it did not have.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;

use crate::load::{Block, Coin, Spend};

/// What is kept of one block.
#[derive(Debug, Default)]
pub(crate) struct Kept {
    /// The coins its transactions spend.
    pub(crate) coins: Vec<Coin>,
    /// What each of them pays.
    pub(crate) outs: Vec<u64>,
    /// The coins it made that later blocks spend, once they are read.
    pub(crate) later: Option<Vec<Spend>>,
}

impl Kept {
    fn bytes(&self) -> u64 {
        let later = self.later.as_ref().map_or(0, Vec::len);
        let bytes = self.coins.len() * size_of::<Coin>()
            + self.outs.len() * size_of::<u64>()
            + later * size_of::<Spend>()
            + size_of::<(u32, Self)>();

        bytes as u64
    }
}

/// The blocks kept, within so many bytes: the oldest read go first.
#[derive(Debug)]
pub(crate) struct Cache {
    held: HashMap<u32, Kept>,
    /// Their heights, the oldest read first.
    order: VecDeque<u32>,
    bytes: u64,
    room: u64,
}

impl Cache {
    pub(crate) fn new(room: u64) -> Self {
        Self {
            held: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            room,
        }
    }

    pub(crate) fn get(&self, height: u32) -> Option<&Kept> {
        self.held.get(&height)
    }

    /// The bytes it may take.
    pub(crate) fn room(&self) -> u64 {
        self.room
    }

    /// Keeps the coins of a block. Those of `needed` are not let go for it,
    /// also when they alone are more than there is room for.
    pub(crate) fn put(&mut self, height: u32, kept: Kept, needed: &Range<u32>) {
        self.bytes += kept.bytes();
        match self.held.insert(height, kept) {
            Some(before) => self.bytes -= before.bytes(),
            None => self.order.push_back(height),
        }
        let mut passed = 0;
        while self.bytes > self.room && passed < self.order.len() {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if needed.contains(&oldest) || oldest == height {
                self.order.push_back(oldest);
                passed += 1;
            } else if let Some(gone) = self.held.remove(&oldest) {
                self.bytes -= gone.bytes();
            }
        }
    }

    /// Adds what later blocks spend of a block it keeps.
    pub(crate) fn set_later(&mut self, height: u32, later: Vec<Spend>) {
        if let Some(kept) = self.held.get_mut(&height) {
            self.bytes -= kept.bytes();
            kept.later = Some(later);
            self.bytes += kept.bytes();
        }
    }

    /// Takes in blocks that came after those read: what they spend of a kept
    /// block is added to it.
    pub(crate) fn add(&mut self, blocks: &[Block]) {
        // The first read of a chain finds nothing kept.
        if self.held.is_empty() {
            return;
        }
        for block in blocks {
            let mut new: HashMap<u32, Vec<Spend>> = HashMap::new();
            for coin in &block.coins {
                if coin.maker.0 >= block.height {
                    continue;
                }
                new.entry(coin.maker.0).or_default().push(Spend {
                    maker: coin.maker,
                    spender: (block.height, coin.tx),
                    amount: coin.amount,
                });
            }
            for (height, mut spends) in new {
                let Some(later) = self
                    .held
                    .get_mut(&height)
                    .and_then(|kept| kept.later.as_mut())
                else {
                    continue;
                };
                // What one transaction spends of another's is one.
                spends.sort_unstable_by_key(|spend| (spend.spender, spend.maker));
                spends.dedup_by(|next, first| {
                    let same = (next.spender, next.maker) == (first.spender, first.maker);
                    if same {
                        first.amount = first.amount.saturating_add(next.amount);
                    }
                    same
                });
                self.bytes += (spends.len() * size_of::<Spend>()) as u64;
                later.append(&mut spends);
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.held.clear();
        self.order.clear();
        self.bytes = 0;
    }

    /// The heights of `blocks` it lacks, or lacks the later spends of if
    /// `later`.
    pub(crate) fn lacks(&self, blocks: Range<u32>, later: bool) -> Vec<u32> {
        let lacking: HashSet<u32> = blocks
            .clone()
            .filter(|height| {
                self.get(*height)
                    .is_none_or(|kept| later && kept.later.is_none())
            })
            .collect();

        blocks.filter(|height| lacking.contains(height)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(txs: usize) -> Kept {
        Kept {
            outs: vec![0; txs],
            ..Kept::default()
        }
    }

    #[test]
    fn the_oldest_goes_first_but_nothing_needed() {
        let each = kept(100).bytes();
        let mut cache = Cache::new(each * 3);
        for height in 0..3 {
            cache.put(height, kept(100), &(0..0));
        }
        cache.put(3, kept(100), &(0..1));
        assert!(cache.get(0).is_some() && cache.get(1).is_none());
        assert_eq!(cache.lacks(0..5, false), [1, 4]);

        // More than there is room for is kept while it is needed.
        for height in 0..6 {
            cache.put(height, kept(100), &(0..6));
        }
        assert_eq!(cache.lacks(0..6, false), [] as [u32; 0]);
    }

    #[test]
    fn a_new_block_adds_what_it_spends_to_those_kept() {
        let mut cache = Cache::new(1 << 20);
        cache.put(0, kept(1), &(0..0));
        cache.put(1, kept(1), &(0..0));
        cache.set_later(0, Vec::new());
        let coin = |maker, amount| Coin {
            tx: 0,
            maker,
            amount,
        };
        cache.add(&[Block {
            height: 2,
            time: 0,
            clock: 0,
            gap: 0,
            txs: 1,
            out: 0,
            coins: vec![coin((0, 0), 5), coin((0, 0), 7), coin((1, 0), 1)],
        }]);

        let spend = Spend {
            maker: (0, 0),
            spender: (2, 0),
            amount: 12,
        };
        assert_eq!(cache.get(0).unwrap().later, Some(vec![spend]));
        // Not read yet: it is read with the new block there.
        assert_eq!(cache.get(1).unwrap().later, None);
    }
}
