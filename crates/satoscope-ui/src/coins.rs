//! The coins between the dots: what each transaction spends of another's, and
//! the walk from a dot both ways. Only ever added to, in the order of the
//! spender.

use std::collections::HashSet;

/// What one transaction spends of the coins another made, all of them
/// together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Coin {
    /// The dot of the transaction that made it.
    pub from: u32,
    /// The dot of the transaction that spends it.
    pub to: u32,
    /// Its value, in satoshis.
    pub amount: u64,
}

/// No coin: the end of a list in [`Coins`].
const NONE: u32 = u32::MAX;

/// What a coin takes here and on the graphics card.
pub const COIN_BYTES: u64 = 2 * (size_of::<Coin>() + size_of::<u32>()) as u64;

/// The coins of a map.
#[derive(Debug, Default)]
pub struct Coins {
    /// In order of `to`, then of `from`.
    all: Vec<Coin>,
    /// For each dot that made a coin, the last of them in `all`.
    head: Vec<u32>,
    /// For each coin, the one before it that the same dot made.
    next: Vec<u32>,
}

impl Coins {
    /// Adds what the dot `to` spends: each coin's maker and value. `to` is
    /// after every dot added before, and no maker is after it.
    pub(crate) fn add(&mut self, to: u32, spent: &mut [(u32, u64)]) {
        spent.sort_unstable_by_key(|&(from, _)| from);
        for coins in spent.chunk_by(|a, b| a.0 == b.0) {
            let from = coins[0].0;
            let amount = coins
                .iter()
                .fold(0u64, |sum, &(_, amount)| sum.saturating_add(amount));
            // Every coin costs more memory than there are numbers here.
            let Ok(at) = u32::try_from(self.all.len()) else {
                return;
            };
            let maker = from as usize;
            if self.head.len() <= maker {
                self.head.resize(maker + 1, NONE);
            }
            self.next.push(self.head[maker]);
            self.head[maker] = at;
            self.all.push(Coin { from, to, amount });
        }
    }

    /// Forgets every coin.
    pub(crate) fn clear(&mut self) {
        self.all.clear();
        self.head.clear();
        self.next.clear();
    }

    /// Every coin, in order of `to`.
    #[must_use]
    pub fn all(&self) -> &[Coin] {
        &self.all
    }

    /// The coins the dot spends.
    #[must_use]
    pub fn spending(&self, dot: u32) -> &[Coin] {
        let start = self.all.partition_point(|coin| coin.to < dot);
        let count = self.all[start..].partition_point(|coin| coin.to == dot);

        &self.all[start..start + count]
    }

    /// Where the coins the dot made and that are spent are in [`Coins::all`],
    /// the last spent first.
    fn made(&self, dot: u32) -> impl Iterator<Item = usize> + '_ {
        let mut at = self.head.get(dot as usize).copied().unwrap_or(NONE);
        std::iter::from_fn(move || {
            let coin = (at != NONE).then_some(at as usize)?;
            at = self.next[coin];

            Some(coin)
        })
    }

    /// The coins the dot made and that are spent, the last spent first.
    pub fn spent_from(&self, dot: u32) -> impl Iterator<Item = &Coin> + '_ {
        self.made(dot).map(|coin| &self.all[coin])
    }

    /// The coins on the ways into and out of the dot, as places in
    /// [`Coins::all`], nearest first: back through what was spent to make it,
    /// and on through what spends it. They touch `most` dots at most.
    #[must_use]
    pub fn path(&self, dot: u32, most: usize) -> Vec<u32> {
        let mut path = Vec::new();
        if most == 0 {
            return path;
        }
        let mut dots = HashSet::from([dot]);
        // Each dot still to leave, and in which direction. No dot is behind
        // and ahead of the start at once, as a coin never goes back.
        let mut seen = HashSet::from([(dot, false), (dot, true)]);
        let mut queue = std::collections::VecDeque::from([(dot, false), (dot, true)]);
        while let Some((here, onward)) = queue.pop_front() {
            let mut take = |coin: usize| {
                let end = if onward {
                    self.all[coin].to
                } else {
                    self.all[coin].from
                };
                if !dots.contains(&end) {
                    if dots.len() >= most {
                        return;
                    }
                    dots.insert(end);
                }
                // A place in `all` fits, as `add` saw to it.
                path.push(u32::try_from(coin).unwrap_or(NONE));
                if seen.insert((end, onward)) {
                    queue.push_back((end, onward));
                }
            };
            if onward {
                self.made(here).for_each(&mut take);
            } else {
                let start = self.all.partition_point(|coin| coin.to < here);
                (start..start + self.spending(here).len()).for_each(&mut take);
            }
        }

        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn coin(from: u32, to: u32, amount: u64) -> Coin {
        Coin { from, to, amount }
    }

    /// 0 and 1 pay 2, which pays 3 and 4. 4 also spends from 1.
    fn coins() -> Coins {
        let mut coins = Coins::default();
        coins.add(2, &mut [(1, 20), (0, 10), (1, 5)]);
        coins.add(3, &mut [(2, 7)]);
        coins.add(4, &mut [(2, 8), (1, 9)]);

        coins
    }

    fn walked(coins: &Coins, dot: u32, most: usize) -> Vec<Coin> {
        coins
            .path(dot, most)
            .into_iter()
            .map(|at| coins.all()[at as usize])
            .collect()
    }

    #[test]
    fn coins_of_one_maker_are_one() {
        assert_eq!(
            coins().all(),
            [
                coin(0, 2, 10),
                coin(1, 2, 25),
                coin(2, 3, 7),
                coin(1, 4, 9),
                coin(2, 4, 8),
            ]
        );
    }

    #[test]
    fn a_dot_knows_what_it_spends_and_what_spent_its_coins() {
        let coins = coins();

        assert_eq!(coins.spending(4), [coin(1, 4, 9), coin(2, 4, 8)]);
        assert_eq!(coins.spending(0), []);
        assert_eq!(coins.spending(9), []);
        let made: Vec<_> = coins.spent_from(1).copied().collect();
        assert_eq!(made, [coin(1, 4, 9), coin(1, 2, 25)]);
        assert_eq!(coins.spent_from(4).count(), 0);
        assert_eq!(coins.spent_from(9).count(), 0);
    }

    #[test]
    fn a_path_goes_back_and_on_but_never_turns() {
        let coins = coins();

        // Not 1 to 4: that turns back from a maker.
        assert_eq!(
            walked(&coins, 3, 500),
            [coin(2, 3, 7), coin(0, 2, 10), coin(1, 2, 25)]
        );
        assert_eq!(
            walked(&coins, 2, 500),
            [coin(0, 2, 10), coin(1, 2, 25), coin(2, 4, 8), coin(2, 3, 7),]
        );
        assert_eq!(walked(&coins, 9, 500), []);
    }

    #[test]
    fn a_path_touches_no_more_dots_than_asked() {
        let coins = coins();

        assert_eq!(walked(&coins, 3, 2), [coin(2, 3, 7)]);
        assert_eq!(walked(&coins, 3, 3), [coin(2, 3, 7), coin(0, 2, 10)]);
        assert_eq!(walked(&coins, 3, 1), []);
        assert_eq!(walked(&coins, 3, 0), []);
    }
}
