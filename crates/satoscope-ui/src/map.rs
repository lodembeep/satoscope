//! What the map holds: the blocks read so far, one dot per transaction, and
//! the coins between the dots. All are only ever added to, in chain order; a
//! reorg empties them. No window and no graphics card here.

use crate::coins::{COIN_BYTES, Coin, Coins};
use crate::fold::{Folds, LINK_BYTES, Level};
use crate::load::Block;

/// One transaction on the map, as the graphics card reads it.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Dot {
    /// The time of its block, in Unix seconds.
    pub time: u32,
    /// Where it stands before that time, in seconds, zero or less: the
    /// transactions of a block sit side by side, in block order, over the time
    /// since the block before.
    pub offset: f32,
    /// How far down the map, from 0 to 1.
    pub height: f32,
}

/// What a dot takes, on this side and again on the graphics card.
pub const DOT_BYTES: u64 = 2 * size_of::<Dot>() as u64;

/// A block and where its dots are.
#[derive(Debug)]
struct Span {
    block: Block,
    first: usize,
}

/// A dot as pointed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    /// The height of its block.
    pub block: u32,
    /// Its place in the block.
    pub tx: u32,
    /// The time of the block.
    pub time: u32,
    /// Its place in [`Map::dots`], which is what [`Coin`] names it by.
    pub dot: u32,
}

/// The dots of the blocks read so far.
#[derive(Debug)]
pub struct Map {
    spans: Vec<Span>,
    dots: Vec<Dot>,
    folds: Folds,
    coins: Coins,
    most: usize,
    /// The bytes all it holds may take.
    room: u64,
    full: bool,
}

/// The same for a transaction at every launch: a hash of where it is.
#[allow(clippy::cast_precision_loss)]
fn spread(height: u32, tx: u32) -> f32 {
    let mut x = (u64::from(height) << 32 | u64::from(tx)).wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;

    // 24 bits: what a float holds exactly, so the result stays under 1.
    (x >> 40) as f32 / (1u32 << 24) as f32
}

impl Map {
    /// An empty map that holds `most` dots at most, and fewer of them as
    /// their coins and links take room: all of it together takes what `most`
    /// dots take.
    #[must_use]
    pub fn new(most: usize) -> Self {
        Self {
            spans: Vec::new(),
            dots: Vec::new(),
            folds: Folds::default(),
            coins: Coins::default(),
            most,
            room: (most as u64).saturating_mul(DOT_BYTES),
            full: false,
        }
    }

    /// Lets its dots, coins and links take `bytes` together: more than the
    /// most dots alone would, as coins and links are not held to their number.
    pub fn set_room(&mut self, bytes: u64) {
        self.room = bytes;
    }

    /// Adds the blocks that follow those added before. Once a block does not
    /// fit, neither it nor any later one is added.
    #[allow(clippy::cast_precision_loss)]
    pub fn add(&mut self, blocks: &[Block]) {
        for block in blocks {
            if self.full || !self.fits(block) {
                self.full = true;
                return;
            }
            self.folds.add(block);
            let first = self.dots.len();
            self.spans.push(Span {
                block: Block {
                    coins: Vec::new(),
                    ..*block
                },
                first,
            });
            self.join(first, &block.coins);
            self.dots.extend((0..block.txs).map(|tx| Dot {
                time: block.time,
                offset: -(block.gap as f32) * (block.txs - 1 - tx) as f32 / block.txs as f32,
                height: spread(block.height, tx),
            }));
        }
    }

    /// Whether a block's dots, coins and links have room, taking each coin
    /// to make a link on every level.
    fn fits(&self, block: &Block) -> bool {
        let dots = self.dots.len().saturating_add(block.txs as usize);
        let each_coin = COIN_BYTES + Level::ALL.len() as u64 * LINK_BYTES;
        let bytes = (dots as u64)
            .saturating_mul(DOT_BYTES)
            .saturating_add(self.coins.all().len() as u64 * COIN_BYTES)
            .saturating_add(self.folds.links() as u64 * LINK_BYTES)
            .saturating_add(block.coins.len() as u64 * each_coin);

        dots <= self.most && bytes <= self.room
    }

    /// Adds the coins of the block whose first dot is at `first`, and whose
    /// span and periods are there.
    fn join(&mut self, first: usize, coins: &[crate::load::Coin]) {
        let mut spent = Vec::new();
        for coins in coins.chunk_by(|a, b| a.tx == b.tx) {
            spent.clear();
            for coin in coins {
                // A maker is in a block added before, or in this one.
                let Some(maker) = self.spans.get(coin.maker.0 as usize) else {
                    continue;
                };
                self.folds.spend(maker.block.time, coin.amount);
                // No map holds more dots than that.
                if let Ok(dot) = u32::try_from(maker.first + coin.maker.1 as usize) {
                    spent.push((dot, coin.amount));
                }
            }
            if let Ok(to) = u32::try_from(first + coins[0].tx as usize) {
                self.coins.add(to, &mut spent);
            }
        }
    }

    /// The coins between the dots, in order of the spender.
    #[must_use]
    pub fn coins(&self) -> &[Coin] {
        self.coins.all()
    }

    /// The coins the dot spends.
    #[must_use]
    pub fn spending(&self, dot: u32) -> &[Coin] {
        self.coins.spending(dot)
    }

    /// The coins the dot made and that are spent, the last spent first.
    pub fn spent_from(&self, dot: u32) -> impl Iterator<Item = &Coin> + '_ {
        self.coins.spent_from(dot)
    }

    /// The coins on the ways into and out of the dot, as places in
    /// [`Map::coins`]: [`Coins::path`].
    #[must_use]
    pub fn path(&self, dot: u32, most: usize) -> Vec<u32> {
        self.coins.path(dot, most)
    }

    /// Forgets every block.
    pub fn clear(&mut self) {
        self.spans.clear();
        self.dots.clear();
        self.folds.clear();
        self.coins.clear();
        self.full = false;
    }

    /// The blocks summed by period.
    #[must_use]
    pub fn folds(&self) -> &Folds {
        &self.folds
    }

    /// Every dot, in chain order.
    #[must_use]
    pub fn dots(&self) -> &[Dot] {
        &self.dots
    }

    /// How many blocks it holds.
    #[must_use]
    pub fn blocks(&self) -> usize {
        self.spans.len()
    }

    /// Whether blocks were left out for lack of memory.
    #[must_use]
    pub fn full(&self) -> bool {
        self.full
    }

    /// The times of the first and last block.
    #[must_use]
    pub fn times(&self) -> Option<(u32, u32)> {
        let first = self.spans.first()?.block.time;
        let last = self.spans.last()?.block.time;

        Some((first, last))
    }

    /// How many transactions are in the blocks before a time.
    #[must_use]
    pub fn count_before(&self, time: f64) -> usize {
        let spans = &self.spans;
        let after = spans.partition_point(|span| f64::from(span.block.time) < time);

        spans.get(after).map_or(self.dots.len(), |span| span.first)
    }

    /// How busy each of `parts` equal parts of the chain is: its
    /// transactions, as a share of those of the busiest part.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn activity(&self, parts: usize) -> Vec<f32> {
        let Some((first, last)) = self.times() else {
            return Vec::new();
        };
        let (first, length) = (f64::from(first), f64::from(last - first).max(1.0));
        let mut before = 0;
        let counts: Vec<usize> = (1..=parts)
            .map(|part| {
                let end = if part == parts {
                    self.dots.len()
                } else {
                    self.count_before(first + length * part as f64 / parts as f64)
                };
                let count = end - before;
                before = end;
                count
            })
            .collect();
        let most = counts.iter().copied().max().unwrap_or(0).max(1);

        counts
            .iter()
            .map(|&count| count as f32 / most as f32)
            .collect()
    }

    /// The blocks that may have a dot between two times.
    fn between(&self, from: f64, to: f64) -> &[Span] {
        let start = self
            .spans
            .partition_point(|span| f64::from(span.block.time) < from);
        let end = self
            .spans
            .partition_point(|span| f64::from(span.block.time - span.block.gap) <= to);

        &self.spans[start..end.max(start)]
    }

    /// The dots that may show between two times.
    #[must_use]
    pub fn visible(&self, from: f64, to: f64) -> std::ops::Range<usize> {
        let spans = self.between(from, to);
        match (spans.first(), spans.last()) {
            (Some(first), Some(last)) => first.first..last.first + last.block.txs as usize,
            _ => 0..0,
        }
    }

    /// The dot nearest to a time and height, among those within `reach`: so
    /// many seconds across and so much of the height down.
    #[must_use]
    pub fn at(&self, time: f64, height: f64, reach: (f64, f64)) -> Option<Found> {
        let mut best: Option<(f64, Found)> = None;
        for span in self.between(time - reach.0, time + reach.0) {
            let dots = &self.dots[span.first..span.first + span.block.txs as usize];
            for (tx, dot) in (0..).zip(dots) {
                let across = (f64::from(dot.time) + f64::from(dot.offset) - time) / reach.0;
                let down = (f64::from(dot.height) - height) / reach.1;
                let far = across * across + down * down;
                if far <= 1.0 && best.is_none_or(|(nearest, _)| far < nearest) {
                    let found = Found {
                        block: span.block.height,
                        tx,
                        time: span.block.time,
                        dot: u32::try_from(span.first + tx as usize).unwrap_or(u32::MAX),
                    };
                    best = Some((far, found));
                }
            }
        }

        best.map(|(_, found)| found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn a_blocks_dots_stand_in_order_since_the_block_before() {
        let mut map = Map::new(100);
        map.add(&[block(0, 1000, 0, 1), block(1, 1600, 600, 3)]);

        let places: Vec<_> = map
            .dots()
            .iter()
            .map(|dot| f64::from(dot.time) + f64::from(dot.offset))
            .collect();
        assert_eq!(places, [1000.0, 1200.0, 1400.0, 1600.0]);
    }

    #[test]
    fn blocks_added_later_move_no_dot() {
        let blocks = [block(0, 1000, 0, 2), block(1, 1600, 600, 3)];
        let mut whole = Map::new(100);
        whole.add(&blocks);
        let mut parts = Map::new(100);
        parts.add(&blocks[..1]);
        let first = parts.dots().to_vec();
        parts.add(&blocks[1..]);

        assert_eq!(parts.dots(), whole.dots());
        assert_eq!(&parts.dots()[..2], first);
    }

    #[test]
    fn coins_join_the_dots_of_their_maker_and_spender() {
        let mut map = Map::new(100);
        let spent = |tx, maker, amount| crate::load::Coin { tx, maker, amount };
        map.add(&[block(0, 1000, 0, 2)]);
        map.add(&[Block {
            coins: vec![
                spent(1, (0, 1), 5),
                spent(2, (1, 1), 3),
                spent(2, (0, 0), 4),
            ],
            ..block(1, 4_000_000, 600, 3)
        }]);

        let coin = |from, to, amount| Coin { from, to, amount };
        assert_eq!(map.coins(), [coin(1, 3, 5), coin(0, 4, 4), coin(3, 4, 3)]);
        assert_eq!(map.spending(4), [coin(0, 4, 4), coin(3, 4, 3)]);
        assert_eq!(map.spent_from(3).count(), 1);
        assert_eq!(map.path(4, 500).len(), 3);
        // The coin within the newer month makes no link.
        assert_eq!(map.folds().most_link(Level::Month), 9);

        map.clear();
        assert_eq!((map.coins().len(), map.folds().links()), (0, 0));
    }

    #[test]
    fn coins_may_have_more_room_than_the_most_dots_take() {
        let mut map = Map::new(2);
        map.set_room(1_000_000);
        map.add(&[block(0, 1000, 0, 2), block(1, 1600, 600, 1)]);

        // The number of dots still holds.
        assert_eq!((map.blocks(), map.full()), (1, true));
    }

    #[test]
    fn coins_take_room_from_dots() {
        let spent = crate::load::Coin {
            tx: 0,
            maker: (0, 0),
            amount: 1,
        };
        let blocks = [
            block(0, 1, 0, 1),
            Block {
                coins: vec![spent],
                ..block(1, 2, 1, 1)
            },
        ];
        // Room for both dots, and then for the coin as well.
        let mut small = Map::new(2);
        small.add(&blocks);
        assert_eq!((small.blocks(), small.full()), (1, true));
        let mut roomy = Map::new(20);
        roomy.add(&blocks);
        assert_eq!((roomy.blocks(), roomy.coins().len()), (2, 1));
    }

    #[test]
    fn a_full_map_keeps_the_first_blocks_only() {
        let mut map = Map::new(3);
        map.add(&[block(0, 1, 0, 2), block(1, 2, 1, 2), block(2, 3, 1, 1)]);
        assert_eq!((map.dots().len(), map.blocks(), map.full()), (2, 1, true));

        map.clear();
        assert_eq!((map.dots().len(), map.blocks(), map.full()), (0, 0, false));
        assert_eq!(map.times(), None);
    }

    #[test]
    fn only_the_blocks_in_view_are_drawn() {
        let mut map = Map::new(100);
        map.add(&[
            block(0, 1000, 0, 1),
            block(1, 2000, 1000, 2),
            block(2, 3000, 1000, 1),
        ]);

        assert_eq!(map.visible(1500.0, 1600.0), 1..3);
        assert_eq!(map.visible(0.0, 5000.0), 0..4);
        assert_eq!(map.visible(4000.0, 5000.0), 0..0);
    }

    #[test]
    fn activity_is_each_parts_share_of_the_busiest() {
        let mut map = Map::new(100);
        map.add(&[
            block(0, 1000, 0, 1),
            block(1, 1100, 100, 1),
            block(2, 1900, 800, 4),
        ]);

        assert_eq!(map.activity(3), [0.5, 0.0, 1.0]);
        assert_eq!(map.activity(1), [1.0]);
        assert_eq!(Map::new(1).activity(3), Vec::<f32>::new());
    }

    #[test]
    fn pointing_finds_the_dot_under_the_mouse() {
        let mut map = Map::new(100);
        map.add(&[block(0, 1000, 0, 1), block(1, 1600, 600, 2)]);
        let dot = map.dots()[1];

        let found = map.at(1301.0, f64::from(dot.height), (5.0, 0.01));

        assert_eq!(
            found,
            Some(Found {
                block: 1,
                tx: 0,
                time: 1600,
                dot: 1,
            })
        );
        assert_eq!(map.at(1450.0, f64::from(dot.height), (5.0, 0.01)), None);
    }
}
