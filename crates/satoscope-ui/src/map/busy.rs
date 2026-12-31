//! The sizes and coin lines of views too busy to read as a scope: of each
//! block only the biggest coins, added block by block as they are read, so
//! that nothing is made anew while the view moves on.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::budget::Budget;
use crate::coins::Coin;
use crate::load;

use super::{Map, spends};

/// What is held of one block.
#[derive(Debug)]
struct Block {
    /// Its biggest coins, the biggest first.
    lines: Vec<Coin>,
    /// The size of each of its dots.
    big: Vec<f32>,
    /// The coins it spends, all of them.
    coins: usize,
}

#[derive(Debug, Default)]
pub(super) struct Busy {
    blocks: BTreeMap<u32, Block>,
    /// The lines of all the blocks: only added to while `id` stays.
    lines: Vec<Coin>,
    /// The blocks asked for that have not all come.
    asked: Option<Range<u32>>,
    /// Changes when lines are let go.
    id: u64,
    /// Changes when the sizes held do.
    sized: u64,
    budget: Budget,
}

impl Busy {
    /// The lines a frame may draw in all.
    pub(super) fn lines_drawn(&self) -> usize {
        self.budget.lines()
    }
}

impl Map {
    /// The blocks to ask for so that a view of `need` has its sizes and
    /// lines, as many again ahead, and the most lines of each: given once,
    /// and `None` while what is held or asked has them. What is far from the
    /// view is let go.
    pub fn busy_wants(&mut self, need: Range<u32>) -> Option<(Range<u32>, usize)> {
        if need.is_empty() {
            return None;
        }
        let far = need.end - need.start;
        self.busy_keep(&need);
        let lacking =
            |from: u32| (from..need.end).find(|height| !self.busy.blocks.contains_key(height));
        let first = lacking(need.start)?;
        // What is on its way is let come.
        if self
            .busy
            .asked
            .as_ref()
            .is_some_and(|asked| asked.contains(&first))
        {
            return None;
        }
        let end = usize::try_from(need.end.saturating_add(far))
            .unwrap_or(usize::MAX)
            .min(self.spans.len());
        let asked = first..u32::try_from(end).unwrap_or(first);
        self.busy.asked = Some(asked.clone());

        Some((asked, self.busy.budget.per_block(far)))
    }

    /// Takes the time a frame of a busy view took: slow ones have the blocks
    /// read next show fewer lines, quick ones more.
    pub fn busy_frame(&mut self, took: std::time::Duration) {
        self.busy.budget.frame(took);
    }

    /// The coins whose lines are drawn, and a number that stays while they
    /// are only added to: those of the busy view if there are any, else
    /// those of the scope.
    #[must_use]
    pub fn drawn_coins(&self) -> (u64, &[Coin]) {
        if self.busy.lines.is_empty() {
            (self.scope_id(), self.coins())
        } else {
            // Apart from every number of a scope.
            (self.busy.id | 1 << 63, &self.busy.lines)
        }
    }

    /// Takes in some of the blocks asked for, those from `start` on: the
    /// biggest coins of each, what each of its transactions pays, and how
    /// many coins it spends in all.
    pub fn set_busy(
        &mut self,
        start: u32,
        coins: &[Vec<load::Coin>],
        outs: &[Vec<u64>],
        all: &[usize],
    ) {
        for (height, ((coins, outs), &all)) in (start..).zip(coins.iter().zip(outs).zip(all)) {
            if height as usize >= self.spans.len() || self.busy.blocks.contains_key(&height) {
                continue;
            }
            let mut lines: Vec<Coin> = spends(height, coins)
                .into_iter()
                .filter_map(|spend| self.coin(spend))
                .collect();
            lines.sort_unstable_by_key(|coin| std::cmp::Reverse(coin.amount));
            let big = outs.iter().map(|&out| super::big(out)).collect();
            self.busy.lines.extend_from_slice(&lines);
            self.busy.blocks.insert(
                height,
                Block {
                    lines,
                    big,
                    coins: all,
                },
            );
        }
        let end = start.saturating_add(u32::try_from(coins.len()).unwrap_or(u32::MAX));
        if self
            .busy
            .asked
            .as_ref()
            .is_some_and(|asked| end >= asked.end)
        {
            self.busy.asked = None;
            // Placing every dot anew takes a while with millions of them: once
            // for all that was asked, not for each piece of it.
            self.busy.sized += 1;
        }
    }

    /// Lets the blocks far from a view of `need` go, once some are twice as
    /// far as what stays: the lines are then gathered anew once in a while
    /// and not at every block a view moves on by.
    fn busy_keep(&mut self, need: &Range<u32>) {
        let far = need.end - need.start;
        let near = |times: u32| {
            need.start.saturating_sub(times * far)..need.end.saturating_add((times + 1) * far)
        };
        let most = near(2);
        if self.busy.blocks.keys().any(|height| !most.contains(height)) {
            let near = near(1);
            self.busy.blocks.retain(|height, _| near.contains(height));
            self.busy.lines = self
                .busy
                .blocks
                .values()
                .flat_map(|block| block.lines.iter().copied())
                .collect();
            self.busy.id += 1;
            self.busy.sized += 1;
        }
    }

    /// Lets all of them go.
    pub fn busy_clear(&mut self) {
        let id = self.busy.id + u64::from(!self.busy.lines.is_empty());
        let sized = self.busy.sized + u64::from(!self.busy.blocks.is_empty());
        self.busy = Busy {
            id,
            sized,
            budget: self.busy.budget,
            ..Busy::default()
        };
    }

    /// Whether some block of `need` has yet to come.
    #[must_use]
    pub fn busy_lacks(&self, need: Range<u32>) -> bool {
        self.busy.blocks.range(need.clone()).count() < need.len()
    }

    /// The lines held, and a number that stays while they are only added to.
    #[must_use]
    pub fn busy_lines(&self) -> (u64, &[Coin]) {
        (self.busy.id, &self.busy.lines)
    }

    /// How many coin lines the blocks of `need` held show, and how many
    /// coins they spend.
    #[must_use]
    pub fn busy_shown(&self, need: Range<u32>) -> (usize, usize) {
        self.busy
            .blocks
            .range(need)
            .fold((0, 0), |(shown, all), (_, block)| {
                (shown + block.lines.len(), all + block.coins)
            })
    }

    /// Changes when sizes held do: dots placed before are to be placed anew.
    #[must_use]
    pub fn sized(&self) -> u64 {
        self.busy.sized
    }

    /// The sizes of the dots of a block, where they are held.
    pub(super) fn busy_big(&self, height: u32) -> Option<&[f32]> {
        self.busy.blocks.get(&height).map(|block| &block.big[..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(height: u32, txs: u32) -> load::Block {
        load::Block {
            height,
            time: 600 * (height + 1),
            clock: 600 * (height + 1),
            gap: 600,
            txs,
            out: 0,
            coins: Vec::new(),
        }
    }

    fn give(map: &mut Map, blocks: Range<u32>) {
        let coin = |tx, amount| load::Coin {
            tx,
            maker: (0, 0),
            amount,
        };
        let coins: Vec<_> = blocks
            .clone()
            .map(|_| vec![coin(0, 5), coin(1, 100_000_000_000)])
            .collect();
        let outs = vec![vec![100_000_000_000, 0]; blocks.len()];
        map.set_busy(blocks.start, &coins, &outs, &vec![9; blocks.len()]);
    }

    #[test]
    fn a_busy_view_gets_its_lines_block_by_block_and_lets_the_old_go() {
        let blocks: Vec<_> = (0..100).map(|height| block(height, 2)).collect();
        let mut map = Map::new(1 << 30);
        map.add(&blocks);

        let asked = map.busy_wants(10..20).unwrap();
        assert_eq!(asked, (10..30, 3_000));
        assert_eq!(map.busy_wants(10..20), None);
        let sized = map.sized();
        give(&mut map, 10..15);
        // The dots are not placed anew for a part of what was asked.
        assert_eq!(map.sized(), sized);
        let (id, lines) = map.busy_lines();
        assert_eq!(lines.len(), 10);
        // The biggest of a block first.
        assert!(lines[0].amount > lines[1].amount);
        assert_eq!(map.busy_shown(10..20), (10, 45));
        // The rest is on its way.
        assert_eq!(map.busy_wants(12..22), None);
        give(&mut map, 15..30);
        assert_ne!(map.sized(), sized);
        assert_eq!(map.busy_wants(12..22), None);
        assert_eq!(map.busy_lines().0, id);

        let mut dots = Vec::new();
        map.places(10..11, &mut dots);
        assert!(dots[0].big > dots[1].big);

        // A little behind, nothing is let go yet.
        let _ = map.busy_wants(22..32);
        assert_eq!(map.busy_lines().0, id);

        // Far on, the first blocks are let go.
        let sized = map.sized();
        assert!(map.busy_wants(60..70).is_some());
        assert_ne!(map.busy_lines().0, id);
        assert_ne!(map.sized(), sized);
        assert_eq!(map.busy_lines().1.len(), 0);
    }
}
