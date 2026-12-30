//! The coins of a scope: what each transaction of the blocks in view spends of
//! another's, and the walk from a transaction both ways. Only ever added to,
//! in the order of the spender.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::map::Dot;

/// A transaction: the height of its block, and its place in it.
pub type At = (u32, u32);

/// What one transaction spends of the coins another made, all of them
/// together.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Coin {
    /// The transaction that made it.
    pub maker: At,
    /// The transaction that spends it.
    pub spender: At,
    /// Where the maker stands.
    pub from: Dot,
    /// Where the spender stands.
    pub to: Dot,
    /// Its value, in satoshis.
    pub amount: u64,
}

/// No coin: the end of a list in [`Lists`].
const NONE: u32 = u32::MAX;

/// For each transaction, its coins, the last added first.
#[derive(Debug, Default)]
struct Lists {
    /// The place of the last coin of each.
    head: HashMap<At, u32>,
    /// For each coin, the place of the one before it of the same transaction.
    next: Vec<u32>,
}

impl Lists {
    /// Puts the coin at `place`, the next one, in the list of `at`.
    fn add(&mut self, at: At, place: u32) {
        let before = self.head.insert(at, place);
        self.next.push(before.unwrap_or(NONE));
    }

    /// The places of the coins of `at`.
    fn of(&self, at: At) -> impl Iterator<Item = usize> + '_ {
        let mut place = self.head.get(&at).copied().unwrap_or(NONE);
        std::iter::from_fn(move || {
            let coin = (place != NONE).then_some(place as usize)?;
            place = self.next[coin];

            Some(coin)
        })
    }
}

/// Coins, by the transactions they join.
#[derive(Debug, Default)]
pub(crate) struct Coins {
    all: Vec<Coin>,
    made: Lists,
    spent: Lists,
}

impl Coins {
    /// Adds a coin. There is one for each maker and spender.
    pub(crate) fn add(&mut self, coin: Coin) {
        // A scope holds far fewer coins than there are numbers here.
        let Ok(place) = u32::try_from(self.all.len()) else {
            return;
        };
        self.made.add(coin.maker, place);
        self.spent.add(coin.spender, place);
        self.all.push(coin);
    }

    /// Every coin, as added.
    pub(crate) fn all(&self) -> &[Coin] {
        &self.all
    }

    /// The coins on the ways into and out of the transaction, nearest first:
    /// back through what was spent to make it, and on through what spends it.
    /// They touch `most` transactions at most.
    pub(crate) fn path(&self, at: At, most: usize) -> Vec<Coin> {
        let mut path = Vec::new();
        if most == 0 {
            return path;
        }
        let mut touched = HashSet::from([at]);
        // Each one still to leave, and in which direction. None is behind and
        // ahead of the start at once, as a coin never goes back.
        let mut seen = HashSet::from([(at, false), (at, true)]);
        let mut queue = VecDeque::from([(at, false), (at, true)]);
        while let Some((here, onward)) = queue.pop_front() {
            let lists = if onward { &self.made } else { &self.spent };
            for coin in lists.of(here) {
                let coin = self.all[coin];
                let end = if onward { coin.spender } else { coin.maker };
                if !touched.contains(&end) {
                    if touched.len() >= most {
                        continue;
                    }
                    touched.insert(end);
                }
                path.push(coin);
                if seen.insert((end, onward)) {
                    queue.push_back((end, onward));
                }
            }
        }

        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dot that tells its transaction: the `n`th of block 0.
    fn dot(n: u32) -> Dot {
        Dot {
            clock: n,
            time: n,
            offset: 0.0,
            order: 0.0,
            big: 1.0,
            mined: 0,
        }
    }

    fn coin(from: u32, to: u32, amount: u64) -> Coin {
        Coin {
            maker: (0, from),
            spender: (0, to),
            from: dot(from),
            to: dot(to),
            amount,
        }
    }

    /// 0 and 1 pay 2, which pays 3 and 4. 4 also spends from 1.
    fn coins() -> Coins {
        let mut coins = Coins::default();
        for (from, to, amount) in [(0, 2, 10), (1, 2, 25), (2, 3, 7), (1, 4, 9), (2, 4, 8)] {
            coins.add(coin(from, to, amount));
        }

        coins
    }

    fn walked(coins: &Coins, from: u32, most: usize) -> Vec<Coin> {
        coins.path((0, from), most)
    }

    #[test]
    fn a_path_goes_back_and_on_but_never_turns() {
        let coins = coins();

        // Not 1 to 4: that turns back from a maker.
        assert_eq!(
            walked(&coins, 3, 500),
            [coin(2, 3, 7), coin(1, 2, 25), coin(0, 2, 10)]
        );
        assert_eq!(
            walked(&coins, 2, 500),
            [coin(1, 2, 25), coin(0, 2, 10), coin(2, 4, 8), coin(2, 3, 7),]
        );
        assert_eq!(walked(&coins, 9, 500), []);
    }

    #[test]
    fn a_path_touches_no_more_transactions_than_asked() {
        let coins = coins();

        assert_eq!(walked(&coins, 3, 2), [coin(2, 3, 7)]);
        assert_eq!(walked(&coins, 3, 3), [coin(2, 3, 7), coin(1, 2, 25)]);
        assert_eq!(walked(&coins, 3, 1), []);
        assert_eq!(walked(&coins, 3, 0), []);
    }
}
