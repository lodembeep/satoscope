//! What the map holds. For the whole chain only what grows slowly: each
//! block's time and size, and the sums of the periods. Dots and coins are
//! held for one scope at a time, the blocks in view and some around them.
//! Where a transaction stands follows from its block, so a dot is worked out
//! when it is needed. No window and no graphics card here.

mod busy;

use std::ops::Range;

use crate::axes::Lay;
use crate::coins::{Coin, Coins};
use crate::dots;
use crate::fold::Folds;
use crate::load::{self, Block, Spend};
use crate::saved::{self, Kept, Saved};

/// One transaction on the map, as the graphics card reads it. Where it stands
/// on screen is worked out from this: see [`crate::axes`].
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct Dot {
    /// Where its block stands on the two time axes, in Unix seconds: the time
    /// of its header, but never sooner than [`APART`] seconds after where the
    /// block before stands. So blocks stand in chain order, and none on
    /// another, also when the clocks of their headers run back or agree.
    pub clock: u32,
    /// When it is told apart from the others of its block, in seconds before
    /// that time, zero or less: they are side by side, in block order, over the
    /// time since the block before. The thread, the timeline and the rows of
    /// the addresses go by this.
    pub offset: f32,
    /// Its place in its block, from 0 for the first to 1 for the last, and
    /// below 0 for the only one.
    pub order: f32,
    /// The time of its block on the map, in Unix seconds: it never runs
    /// backwards.
    pub time: u32,
    /// How many times the smallest dot it is drawn: see [`big`].
    pub big: f32,
    /// 1 for the transaction that mines new coins, 0 for any other.
    pub mined: u32,
}

/// Half the smallest dot, in points.
pub const RADIUS: f32 = 2.0;
/// The most times the smallest dot that any dot is drawn.
pub const MOST_BIG: f32 = 4.0;
/// How far from the middle of a small dot the mouse still points at it, in
/// points. A bigger one is pointed at anywhere on it.
pub(crate) const REACH: f64 = 5.0;

/// How big the dot of a transaction that pays `satoshis` is, in smallest dots:
/// one up to 0.001 BTC, half of one more with each ten times the money, and
/// four from 1,000 BTC.
#[must_use]
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
pub fn big(satoshis: u64) -> f32 {
    let thousandths = satoshis as f64 / 1e5;

    ((1.0 + 0.5 * thousandths.max(1.0).log10()) as f32).min(MOST_BIG)
}

/// The least seconds between where one block stands and the next.
const APART: u32 = 30;

/// The bytes a transaction of a scope takes: its dot, and some three coins
/// each with their places in the lists. Warping holds two scopes, the one
/// shown and the next.
const TX_BYTES: u64 = 400;

/// What is kept of a block.
#[derive(Debug, Clone, Copy)]
struct Span {
    time: u32,
    /// The time of its header as it is.
    clock: u32,
    /// Where it stands: see [`Dot::clock`].
    stand: u32,
    gap: u32,
    txs: u32,
    /// The transactions of the blocks before it.
    before: u64,
}

/// The dots and coins of some blocks.
#[derive(Debug)]
struct Scope {
    /// Their heights.
    blocks: Range<u32>,
    /// One for each of their transactions, in chain order.
    dots: Vec<Dot>,
    coins: Coins,
    /// The first block whose outgoing coins have not arrived.
    outgoing: u32,
    /// True if the rest of them will not come: another scope was asked for.
    cut: bool,
}

/// A dot as pointed at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Found {
    /// The height of its block.
    pub block: u32,
    /// Its place in the block.
    pub tx: u32,
    /// The time of the block.
    pub time: u32,
    /// Where it stands.
    pub dot: Dot,
}

/// The blocks read so far, and the scope in view.
#[derive(Debug)]
pub struct Map {
    /// By height.
    spans: Vec<Span>,
    folds: Folds,
    scope: Option<Scope>,
    /// The blocks asked for that have not arrived.
    asked: Option<Range<u32>>,
    /// True if `asked` is for the scope after the one held.
    ahead: bool,
    /// That scope, until it is whole and takes the place of the one held.
    next: Option<Scope>,
    /// The next scope let go before it came.
    dropped: Option<Range<u32>>,
    /// Counts the changes of the scope.
    scope_id: u64,
    /// The sizes and lines of views too busy for a scope.
    busy: busy::Busy,
    /// The bytes all it holds may take.
    room: u64,
}

/// True if `held` has all of `need`.
fn covers(held: &Range<u32>, need: &Range<u32>) -> bool {
    held.start <= need.start && need.end <= held.end
}

/// The coins spent in the block at `height`: all that one transaction spends
/// of another's is one.
fn spends(height: u32, coins: &[load::Coin]) -> Vec<Spend> {
    let mut spends: Vec<Spend> = coins
        .iter()
        .map(|coin| Spend {
            maker: coin.maker,
            spender: (height, coin.tx),
            amount: coin.amount,
        })
        .collect();
    spends.sort_unstable_by_key(|spend| (spend.spender, spend.maker));
    spends.dedup_by(|next, kept| {
        let same = (next.spender, next.maker) == (kept.spender, kept.maker);
        if same {
            kept.amount = kept.amount.saturating_add(next.amount);
        }
        same
    });

    spends
}

/// Where a block with a header of the time `clock` stands, the one before it
/// standing at `before`.
fn stand(clock: u32, before: Option<u32>) -> u32 {
    before.map_or(clock, |before| clock.max(before.saturating_add(APART)))
}

/// Where transaction `tx` of the block at `height` stands.
#[allow(clippy::cast_precision_loss)]
fn place(span: Span, tx: u32) -> Dot {
    Dot {
        clock: span.stand,
        time: span.time,
        // What it moves is only known in a scope.
        big: 1.0,
        // The first of its block.
        mined: u32::from(tx == 0),
        offset: -(span.gap as f32) * (span.txs - 1 - tx) as f32 / span.txs as f32,
        order: if span.txs < 2 {
            -1.0
        } else {
            tx as f32 / (span.txs - 1) as f32
        },
    }
}

impl Map {
    /// An empty map that may take `room` bytes. Every block is taken in,
    /// whatever the room: it is the oldest arcs of hours and days that are
    /// left out when it is short.
    #[must_use]
    pub fn new(room: u64) -> Self {
        Self {
            spans: Vec::new(),
            folds: Folds::default(),
            scope: None,
            asked: None,
            ahead: false,
            next: None,
            dropped: None,
            scope_id: 0,
            busy: busy::Busy::default(),
            room,
        }
    }

    /// Adds the blocks that follow those added before.
    pub fn add(&mut self, blocks: &[Block]) {
        for block in blocks {
            self.folds.add(block);
            let before = self.spans.last().map(|span| span.stand);
            self.spans.push(Span {
                time: block.time,
                clock: block.clock,
                stand: stand(block.clock, before),
                gap: block.gap,
                txs: block.txs,
                before: self.txs(),
            });
            for coin in &block.coins {
                // A maker is in a block added before, or in this one.
                if let Some(maker) = self.spans.get(coin.maker.0 as usize) {
                    self.folds.spend(maker.time, coin.amount);
                }
            }
            self.extend_scope(block);
            self.trim();
        }
    }

    /// Lets the oldest arcs go if they no longer fit.
    fn trim(&mut self) {
        let taken = (self.spans.len() * size_of::<Span>()) as u64 + 2 * TX_BYTES * self.scope_txs();
        self.folds.trim(self.room.saturating_sub(taken));
    }

    /// The bytes of a saved copy of all it holds of the chain, the hash of the
    /// last block being `hash`: see [`crate::saved`].
    #[must_use]
    pub fn save(&self, hash: [u8; 32]) -> Vec<u8> {
        let blocks = self.spans.iter().map(|span| Kept {
            time: span.time,
            clock: span.clock,
            gap: span.gap,
            txs: span.txs,
        });

        saved::encode(hash, self.room, blocks, &self.folds)
    }

    /// Holds what a saved copy holds, in place of everything.
    pub fn restore(&mut self, saved: Saved) {
        self.clear();
        let mut before = 0;
        let mut stood = None;
        self.spans
            .extend(saved.blocks.into_iter().map(|block: Kept| {
                let at = stand(block.clock, stood);
                stood = Some(at);
                let span = Span {
                    time: block.time,
                    clock: block.clock,
                    stand: at,
                    gap: block.gap,
                    txs: block.txs,
                    before,
                };
                before += u64::from(block.txs);
                span
            }));
        self.folds = saved.folds;
        self.trim();
    }

    /// Takes into the scope the coins it made that a new block spends. Only
    /// for the makers whose outgoing coins have arrived: those to come count
    /// this block already.
    fn extend_scope(&mut self, block: &Block) {
        let Some(scope) = &self.scope else {
            return;
        };
        let covered = scope.blocks.start..scope.outgoing;
        let coins: Vec<Coin> = spends(block.height, &block.coins)
            .into_iter()
            .filter(|spend| covered.contains(&spend.maker.0))
            .filter_map(|spend| self.coin(spend))
            .collect();
        if let Some(scope) = &mut self.scope {
            for coin in coins {
                scope.coins.add(coin);
            }
        }
    }

    /// Forgets every block.
    pub fn clear(&mut self) {
        self.spans.clear();
        self.folds.clear();
        self.drop_scope();
        self.busy_clear();
    }

    /// The blocks summed by period.
    #[must_use]
    pub fn folds(&self) -> &Folds {
        &self.folds
    }

    /// The time before which arcs of hours or days are missing, as they did
    /// not fit, if any are.
    #[must_use]
    pub fn left_out(&self) -> Option<i64> {
        self.folds.dropped_before()
    }

    /// How many blocks it holds.
    #[must_use]
    pub fn blocks(&self) -> usize {
        self.spans.len()
    }

    /// How many transactions they have.
    #[must_use]
    pub fn txs(&self) -> u64 {
        self.spans
            .last()
            .map_or(0, |span| span.before + u64::from(span.txs))
    }

    /// The times of the first and last block.
    #[must_use]
    pub fn times(&self) -> Option<(u32, u32)> {
        Some((self.spans.first()?.time, self.spans.last()?.time))
    }

    /// The time of the header of a block as it is, or 0 if the map does not
    /// have it.
    #[must_use]
    pub fn header_time(&self, block: u32) -> u32 {
        self.spans.get(block as usize).map_or(0, |span| span.clock)
    }

    /// How many transactions are in the blocks before a time.
    #[must_use]
    pub fn count_before(&self, time: f64) -> u64 {
        let after = self
            .spans
            .partition_point(|span| f64::from(span.time) < time);

        self.spans.get(after).map_or(self.txs(), |span| span.before)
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
        let counts: Vec<u64> = (1..=parts)
            .map(|part| {
                let end = if part == parts {
                    self.txs()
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

    /// Where a transaction stands, if the map has it.
    #[must_use]
    pub fn dot(&self, block: u32, tx: u32) -> Option<Dot> {
        let span = *self.spans.get(block as usize)?;

        (tx < span.txs).then(|| place(span, tx))
    }

    /// The heights of the blocks that may have a dot between two times.
    #[must_use]
    pub fn blocks_in(&self, from: f64, to: f64) -> Range<u32> {
        // A block stands at its time or after it.
        let start = self
            .spans
            .partition_point(|span| f64::from(span.stand) < from);
        let end = self
            .spans
            .partition_point(|span| f64::from(span.time - span.gap) <= to);
        // There are fewer blocks than that.
        let height = |at: usize| u32::try_from(at).unwrap_or(u32::MAX);

        height(start)..height(end.max(start))
    }

    /// The blocks to ask the loader for, so that the dots between two times
    /// show: given once, and `None` while what is held or asked has them.
    pub fn wants(&mut self, from: f64, to: f64) -> Option<Range<u32>> {
        let need = self.blocks_in(from, to);
        if need.is_empty() {
            return None;
        }
        let has = |held: &Range<u32>| covers(held, &need);
        // A next scope that the view has left must not take the place of one
        // that has the view.
        if self.pending_ahead().is_some_and(|pending| !has(pending)) {
            self.drop_ahead();
        }
        // One cut short does not count, so that it is asked for again.
        let held = self.scope.as_ref().filter(|scope| !scope.cut);
        if held.is_some_and(|scope| has(&scope.blocks))
            || self.asked.as_ref().is_some_and(has)
            || self.pending_ahead().is_some_and(has)
        {
            return None;
        }
        self.drop_ahead();
        let wanted = self.around(need);
        self.asked = Some(wanted.clone());
        self.dropped = None;

        Some(wanted)
    }

    /// As [`Map::wants`] for a view that only moves on in time: the blocks
    /// after those held are asked for before the view gets to them, starting
    /// with those in view. Their scope is built beside the one held and takes
    /// its place once it is whole. Call it on every frame, and move the view
    /// on only where [`Map::ready`].
    pub fn warp_ahead(&mut self, from: f64, to: f64) -> Option<Range<u32>> {
        let need = self.blocks_in(from, to);
        if need.is_empty() {
            return None;
        }
        let has = |held: &Range<u32>| covers(held, &need);
        let coming = self.pending_ahead().or(self.asked.as_ref());
        // What is on its way is let come while the view still starts in it:
        // asked again for each new block, a fast warp would never get one.
        if coming.is_some_and(|coming| coming.contains(&need.start)) {
            return None;
        }
        let held = self
            .scope
            .as_ref()
            .filter(|scope| !scope.cut && has(&scope.blocks))
            .map(|scope| (scope.blocks.end, scope.outgoing));
        if let Some((end, outgoing)) = held {
            // Asking now would cut off the coins still to come. And with a
            // whole view of blocks ahead there is time.
            let lead = need.end - need.start;
            if outgoing < end || need.end.saturating_add(lead) <= end {
                return None;
            }
        }
        let wanted = self.onward(need);
        if held.is_some_and(|(end, _)| wanted.end <= end) {
            return None;
        }
        self.next = None;
        self.ahead = true;
        self.asked = Some(wanted.clone());
        self.dropped = None;

        Some(wanted)
    }

    /// True if all the dots and coins between two times are held.
    #[must_use]
    pub fn ready(&self, from: f64, to: f64) -> bool {
        let need = self.blocks_in(from, to);

        need.is_empty()
            || self.scope.as_ref().is_some_and(|scope| {
                covers(&scope.blocks, &need) && scope.outgoing == scope.blocks.end
            })
    }

    /// The blocks of the next scope, asked for or being built.
    fn pending_ahead(&self) -> Option<&Range<u32>> {
        match &self.next {
            Some(next) => Some(&next.blocks),
            None => self.asked.as_ref().filter(|_| self.ahead),
        }
    }

    /// Lets the next scope go.
    fn drop_ahead(&mut self) {
        // The loader answers the newest ask alone: what a held scope still
        // lacked when another was asked for will not come.
        let left = self.ahead || self.next.is_some();
        if let Some(scope) = &mut self.scope {
            scope.cut |= left && scope.outgoing < scope.blocks.end;
        }
        self.next = None;
        if self.ahead {
            self.ahead = false;
            self.dropped = self.asked.take();
        }
    }

    /// The most transactions of a scope, unless the blocks in view alone hold
    /// more: as many as a quarter of the room holds two of, and as have no
    /// more coins than a frame draws lines of, at two each.
    #[must_use]
    pub fn scope_txs(&self) -> u64 {
        let held = self.room / 4 / (2 * TX_BYTES);
        let drawn = self.busy.lines_drawn() as u64 / 2;

        held.min(drawn).max(1)
    }

    /// The most dots a view shows one by one: what the card is sure to hold,
    /// and a quarter of the room.
    #[must_use]
    pub fn most_dots(&self) -> usize {
        let held = self.room / 4 / size_of::<Dot>() as u64;

        usize::try_from(held).map_or(dots::MOST, |held| held.min(dots::MOST))
    }

    /// `blocks` and those after them, as far as a scope has room.
    fn onward(&self, blocks: Range<u32>) -> Range<u32> {
        let txs = |height: u32| u64::from(self.spans[height as usize].txs);
        let mut held: u64 = blocks.clone().map(txs).sum();
        let most = self.scope_txs();
        let mut wide = blocks;
        while (wide.end as usize) < self.spans.len() && held + txs(wide.end) <= most {
            held += txs(wide.end);
            wide.end += 1;
        }

        wide
    }

    /// `blocks` and as many again on each side, as far as a scope has room.
    fn around(&self, blocks: Range<u32>) -> Range<u32> {
        let txs = |height: u32| u64::from(self.spans[height as usize].txs);
        let mut held: u64 = blocks.clone().map(txs).sum();
        let mut wide = blocks.clone();
        let most = self.scope_txs();
        for _ in 0..blocks.len() {
            if wide.start > 0 && held + txs(wide.start - 1) <= most {
                wide.start -= 1;
                held += txs(wide.start);
            }
            if (wide.end as usize) < self.spans.len() && held + txs(wide.end) <= most {
                held += txs(wide.end);
                wide.end += 1;
            }
        }

        wide
    }

    /// Takes in the coins spent in `blocks`, one list for each, and holds
    /// their dots in place of the scope before.
    pub fn set_scope(&mut self, blocks: Range<u32>, coins: &[Vec<load::Coin>], outs: &[Vec<u64>]) {
        if self.dropped.as_ref() == Some(&blocks) {
            self.dropped = None;
            return;
        }
        let ahead = self.ahead && self.asked.as_ref() == Some(&blocks);
        if self.asked.as_ref() == Some(&blocks) {
            self.asked = None;
            self.ahead = false;
        }
        // Asked before a reorg emptied the map.
        let each = [coins.len(), outs.len()];
        if blocks.end as usize > self.spans.len() || each != [blocks.len(); 2] {
            return;
        }
        let mut dots = Vec::new();
        let mut held = Coins::default();
        for ((height, coins), outs) in blocks.clone().zip(coins).zip(outs) {
            let span = self.spans[height as usize];
            dots.extend((0..span.txs).map(|tx| Dot {
                big: big(outs.get(tx as usize).copied().unwrap_or(0)),
                ..place(span, tx)
            }));
            for spend in spends(height, coins) {
                if let Some(coin) = self.coin(spend) {
                    held.add(coin);
                }
            }
        }
        let scope = Scope {
            outgoing: blocks.start,
            cut: false,
            blocks,
            dots,
            coins: held,
        };
        if ahead {
            self.next = Some(scope);
        } else {
            self.scope = Some(scope);
            self.scope_id += 1;
        }
    }

    /// A coin with its ends placed, if the map has both.
    fn coin(&self, spend: Spend) -> Option<Coin> {
        Some(Coin {
            maker: spend.maker,
            spender: spend.spender,
            from: self.dot(spend.maker.0, spend.maker.1)?,
            to: self.dot(spend.spender.0, spend.spender.1)?,
            amount: spend.amount,
        })
    }

    /// The coins of `spends` with their ends placed, as for an
    /// [`Update::Path`](crate::load::Update::Path).
    #[must_use]
    pub fn placed(&self, spends: &[Spend]) -> Vec<Coin> {
        spends
            .iter()
            .filter_map(|&spend| self.coin(spend))
            .collect()
    }

    /// Takes in the coins that `blocks` of the scope made and that are spent
    /// after it. They arrive in order.
    pub fn add_outgoing(&mut self, blocks: Range<u32>, spends: &[Spend]) {
        let coins = self.placed(spends);
        // Once the next scope has come, what follows is of it.
        let building = self.next.is_some();
        let Some(scope) = self.next.as_mut().or(self.scope.as_mut()) else {
            return;
        };
        if blocks.start != scope.outgoing || blocks.end > scope.blocks.end {
            return;
        }
        scope.outgoing = blocks.end;
        for coin in coins {
            scope.coins.add(coin);
        }
        if building && scope.outgoing == scope.blocks.end {
            self.scope = self.next.take();
            self.scope_id += 1;
        }
    }

    /// Lets the dots and coins go, as none show.
    pub fn drop_scope(&mut self) {
        self.asked = None;
        self.ahead = false;
        self.next = None;
        if self.scope.take().is_some() {
            self.scope_id += 1;
        }
    }

    /// True while dots asked for between two times have not come.
    #[must_use]
    pub fn lacks(&self, from: f64, to: f64) -> bool {
        let need = self.blocks_in(from, to);
        let has = self
            .scope
            .as_ref()
            .is_some_and(|scope| scope.blocks.start <= need.start && need.end <= scope.blocks.end);

        !need.is_empty() && self.asked.is_some() && !has
    }

    /// Changes whenever [`Map::dots`] is replaced.
    #[must_use]
    pub fn scope_id(&self) -> u64 {
        self.scope_id
    }

    /// Puts after `dots` those of every transaction of `blocks`, from what is
    /// in RAM alone: nothing is read for them, so they have their places and
    /// not their sizes.
    pub fn places(&self, blocks: Range<u32>, dots: &mut Vec<Dot>) {
        for height in blocks {
            let Some(&span) = self.spans.get(height as usize) else {
                return;
            };
            let start = dots.len();
            dots.extend((0..span.txs).map(|tx| place(span, tx)));
            // Those of a busy view have their sizes, once read.
            if let Some(big) = self.busy_big(height) {
                for (dot, &big) in dots[start..].iter_mut().zip(big) {
                    dot.big = big;
                }
            }
        }
    }

    /// How many transactions come before a block: all of them past the last.
    #[must_use]
    pub fn txs_before(&self, block: u32) -> u64 {
        self.spans
            .get(block as usize)
            .map_or_else(|| self.txs(), |span| span.before)
    }

    /// The heights of the blocks whose dots [`Map::dots`] holds.
    #[must_use]
    pub fn held(&self) -> Range<u32> {
        self.scope
            .as_ref()
            .map_or(0..0, |scope| scope.blocks.clone())
    }

    /// The dots of the scope, in chain order.
    #[must_use]
    pub fn dots(&self) -> &[Dot] {
        self.scope.as_ref().map_or(&[], |scope| &scope.dots)
    }

    /// The coins that the scope spends or made, one for each maker and
    /// spender. The other end of one may be far from it.
    #[must_use]
    pub fn coins(&self) -> &[Coin] {
        self.scope.as_ref().map_or(&[], |scope| scope.coins.all())
    }

    /// The coins on the ways into and out of a transaction of the scope,
    /// nearest first, through `most` transactions at most: [`Coins::path`].
    /// `None` if the scope does not have it.
    #[must_use]
    pub fn path(&self, block: u32, tx: u32, most: usize) -> Option<Vec<Coin>> {
        let scope = self.scope.as_ref()?;

        scope
            .blocks
            .contains(&block)
            .then(|| scope.coins.path((block, tx), most))
    }

    /// The blocks of the scope that may have a dot between two times, and
    /// where their dots start in [`Map::dots`].
    fn shown(&self, from: f64, to: f64) -> Option<(Range<u32>, usize)> {
        let scope = self.scope.as_ref()?;
        let near = self.blocks_in(from, to);
        let start = near.start.max(scope.blocks.start);
        let end = near.end.min(scope.blocks.end);
        let first = self.spans.get(scope.blocks.start as usize)?.before;
        let skipped = self.spans.get(start as usize)?.before - first;

        (start < end).then_some((start..end, usize::try_from(skipped).ok()?))
    }

    /// The dots of [`Map::dots`] that may show between two times.
    #[must_use]
    pub fn visible(&self, from: f64, to: f64) -> Range<usize> {
        let Some((blocks, start)) = self.shown(from, to) else {
            return 0..0;
        };
        let count: usize = blocks
            .map(|height| self.spans[height as usize].txs as usize)
            .sum();

        start..start + count
    }

    /// The dot nearest to a time and height as `lay` places them, among those
    /// within `reach`: so many seconds across and so much of the height down.
    /// `sized`: dots are as big as their amounts, and a big one is reached
    /// anywhere on it.
    #[must_use]
    pub fn at(
        &self,
        time: f64,
        height: f64,
        reach: (f64, f64),
        lay: Lay,
        sized: bool,
    ) -> Option<Found> {
        // How many times the reach the biggest dot takes.
        let widest = f64::from(MOST_BIG * RADIUS) / REACH;
        let spare = reach.0 * widest + lay.reach();
        // Read or not, every dot can be pointed at: its place is known.
        let held = self.held();
        let first = self.txs_before(held.start);
        let mut placed = Vec::new();
        let mut best: Option<(f64, Found)> = None;
        for block in self.blocks_in(time - spare, time + spare) {
            let span = self.spans[block as usize];
            // A block's dots go one way across: with both ends off to one
            // side, so are all.
            let side = |tx: u32| {
                let across = (lay.spot(place(span, tx)).0 - time) / reach.0;
                (across.abs() > widest).then(|| across.signum())
            };
            let ends = (side(0), side(span.txs.saturating_sub(1)));
            if ends.0.is_some() && ends.0 == ends.1 {
                continue;
            }
            let dots = if held.contains(&block) {
                let start = usize::try_from(span.before - first).ok()?;
                self.dots().get(start..start + span.txs as usize)?
            } else {
                placed.clear();
                self.places(block..block + 1, &mut placed);
                &placed[..]
            };
            for (tx, &dot) in (0..).zip(dots) {
                let spot = lay.spot(dot);
                let across = (spot.0 - time) / reach.0;
                let down = (f64::from(spot.1) - height) / reach.1;
                let far = across * across + down * down;
                let big = if sized { dot.big } else { 1.0 };
                let own = (f64::from(big * RADIUS) / REACH).max(1.0);
                if far <= own * own && best.is_none_or(|(nearest, _)| far < nearest) {
                    let found = Found {
                        block,
                        tx,
                        time: span.time,
                        dot,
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
    use crate::axes::Axes;
    use crate::coins::At;

    const ROOM: u64 = 1 << 30;

    fn block(height: u32, time: u32, gap: u32, txs: u32) -> Block {
        Block {
            height,
            time,
            clock: time,
            gap,
            txs,
            out: 0,
            coins: Vec::new(),
        }
    }

    fn spent(tx: u32, maker: At, amount: u64) -> load::Coin {
        load::Coin { tx, maker, amount }
    }

    /// The map of `blocks`, holding the scope of `held`.
    fn scoped(blocks: &[Block], held: Range<u32>) -> Map {
        let mut map = Map::new(ROOM);
        map.add(blocks);
        let coins: Vec<_> = blocks[held.start as usize..held.end as usize]
            .iter()
            .map(|block| block.coins.clone())
            .collect();
        let outs: Vec<_> = blocks[held.start as usize..held.end as usize]
            .iter()
            .map(|block| vec![0; block.txs as usize])
            .collect();
        map.set_scope(held, &coins, &outs);

        map
    }

    /// Gives the map the scope of `blocks`, with no coins, and its outgoing
    /// ones up to `outgoing`.
    fn give(map: &mut Map, blocks: Range<u32>, outgoing: u32) {
        let coins = vec![Vec::new(); blocks.len()];
        let outs = vec![Vec::new(); blocks.len()];
        map.set_scope(blocks.clone(), &coins, &outs);
        map.add_outgoing(blocks.start..outgoing, &[]);
    }

    #[test]
    fn warping_loads_ahead_and_swaps_only_a_whole_scope() {
        // 40 blocks of 1,000 transactions, ten minutes apart: a scope holds 15.
        let blocks: Vec<_> = (0..40)
            .map(|height| block(height, 600 * (height + 1), 600, 1_000))
            .collect();
        let mut map = Map::new(ROOM);
        map.add(&blocks);
        let view = |map: &Map, at: f64| map.blocks_in(at, at + 1_800.0);

        // Nothing is held: the view waits until the first scope is whole.
        let first = map.warp_ahead(600.0, 2_400.0).unwrap();
        assert_eq!(first, 0..15);
        assert_eq!(map.warp_ahead(600.0, 2_400.0), None);
        give(&mut map, first.clone(), 7);
        assert!(!map.ready(600.0, 2_400.0));
        map.add_outgoing(7..15, &[]);
        assert!(map.ready(600.0, 2_400.0));
        assert_eq!(map.warp_ahead(600.0, 2_400.0), None);

        // Less than a view of blocks is left ahead: the next are asked for.
        let at = 6_600.0;
        let next = map.warp_ahead(at, at + 1_800.0).unwrap();
        assert_eq!(next.start, view(&map, at).start);
        assert!(next.end > first.end);
        let id = map.scope_id;
        give(&mut map, next.clone(), next.start + 1);
        assert_eq!(map.warp_ahead(at, at + 1_800.0), None);
        assert_eq!(map.scope.as_ref().unwrap().blocks, first);
        assert_eq!(map.scope_id, id);
        // Past what is held, the view waits.
        assert!(map.ready(at, at + 1_800.0));
        assert!(!map.ready(9_000.0, 10_800.0));

        map.add_outgoing(next.start + 1..next.end, &[]);
        assert_eq!(map.scope.as_ref().unwrap().blocks, next);
        assert_ne!(map.scope_id, id);
        assert!(map.ready(9_000.0, 10_800.0));
    }

    #[test]
    fn a_fast_warp_lets_the_scope_on_its_way_come() {
        let blocks: Vec<_> = (0..40)
            .map(|height| block(height, 600 * (height + 1), 600, 1_000))
            .collect();
        let mut map = Map::new(ROOM);
        map.add(&blocks);

        let first = map.warp_ahead(600.0, 2_400.0).unwrap();
        // The view runs on, past what was asked, before any of it has come.
        assert_eq!(map.warp_ahead(8_400.0, 10_200.0), None);
        give(&mut map, first.clone(), first.end);
        assert_eq!(map.scope.as_ref().unwrap().blocks, first);
        assert!(map.warp_ahead(8_400.0, 10_200.0).is_some());
    }

    #[test]
    fn a_view_that_jumps_away_lets_the_next_scope_go() {
        let blocks: Vec<_> = (0..40)
            .map(|height| block(height, 600 * (height + 1), 600, 1_000))
            .collect();
        let mut map = Map::new(ROOM);
        map.add(&blocks);
        give(&mut map, 0..15, 15);
        let next = map.warp_ahead(6_600.0, 8_400.0).unwrap();

        // Back where the held scope has the view: what comes late is not used.
        assert_eq!(map.wants(600.0, 2_400.0), None);
        give(&mut map, next.clone(), next.end);
        assert_eq!(map.scope.as_ref().unwrap().blocks, 0..15);
        assert_eq!(map.wants(600.0, 2_400.0), None);
    }

    #[test]
    fn a_scope_cut_short_by_the_next_is_asked_for_again() {
        let blocks: Vec<_> = (0..40)
            .map(|height| block(height, 600 * (height + 1), 600, 1_000))
            .collect();
        let mut map = Map::new(ROOM);
        map.add(&blocks);
        // The coins of blocks 7 to 14 are still to come.
        give(&mut map, 0..15, 7);
        assert!(map.warp_ahead(12_000.0, 13_800.0).is_some());

        // Back before it came: the rest of the held scope is lost.
        let again = map.wants(600.0, 2_400.0).unwrap();
        assert_eq!(map.wants(600.0, 2_400.0), None);
        give(&mut map, again.clone(), again.end);
        assert!(map.ready(600.0, 2_400.0));
    }

    fn places(dots: &[Dot]) -> Vec<f64> {
        dots.iter()
            .map(|dot| f64::from(dot.time) + f64::from(dot.offset))
            .collect()
    }

    #[test]
    fn a_blocks_dots_stand_in_order_since_the_block_before() {
        let map = scoped(&[block(0, 1000, 0, 1), block(1, 1600, 600, 3)], 0..2);

        assert_eq!(places(map.dots()), [1000.0, 1200.0, 1400.0, 1600.0]);
        assert_eq!(map.dot(1, 0), map.dots().get(1).copied());
        assert_eq!(map.dot(1, 3), None);
        assert_eq!(map.dot(2, 0), None);
    }

    #[test]
    fn the_whole_chain_is_counted_with_no_scope() {
        let mut map = Map::new(ROOM);
        map.add(&[block(0, 1000, 0, 1)]);
        map.add(&[block(1, 1100, 100, 1), block(2, 1900, 800, 4)]);

        assert_eq!((map.blocks(), map.txs()), (3, 6));
        assert_eq!(map.times(), Some((1000, 1900)));
        assert_eq!(map.count_before(1100.0), 1);
        assert_eq!(map.count_before(5000.0), 6);
        assert_eq!(map.activity(3), [0.5, 0.0, 1.0]);
        assert_eq!(map.activity(1), [1.0]);
        assert_eq!(Map::new(ROOM).activity(3), Vec::<f32>::new());
        assert_eq!(map.dots(), []);
        assert_eq!(map.visible(0.0, 5000.0), 0..0);

        map.clear();
        assert_eq!((map.blocks(), map.txs(), map.times()), (0, 0, None));
    }

    #[test]
    fn a_scope_is_asked_once_and_replaced_as_the_view_moves() {
        let blocks: Vec<_> = (0..10)
            .map(|height| block(height, 1000 * (height + 1), 1000, 2))
            .collect();
        let mut map = Map::new(ROOM);
        map.add(&blocks);

        // Blocks 4 and 5 may show: two more on each side.
        assert_eq!(map.wants(4500.0, 5500.0), Some(2..8));
        assert_eq!(map.wants(4500.0, 5500.0), None);
        map.set_scope(2..8, &vec![Vec::new(); 6], &vec![Vec::new(); 6]);
        assert_eq!(map.scope_id(), 1);
        assert_eq!(map.dots().len(), 12);
        assert_eq!(map.wants(3500.0, 7500.0), None);
        assert_eq!(map.visible(4500.0, 5500.0), 4..8);
        assert_eq!(map.visible(0.0, 50_000.0), 0..12);
        assert_eq!(map.visible(0.0, 500.0), 0..0);

        // Past its end: more is asked, and the newest ask counts.
        assert_eq!(map.wants(8500.0, 9500.0), Some(6..10));
        map.drop_scope();
        assert_eq!((map.dots().len(), map.scope_id()), (0, 2));
        assert_eq!(map.wants(0.0, 500.0), Some(0..2));
        // An answer from before a reorg, to a shorter map.
        map.set_scope(8..12, &vec![Vec::new(); 4], &vec![Vec::new(); 4]);
        assert_eq!(map.dots(), []);
    }

    #[test]
    fn a_scope_holds_its_blocks_even_when_they_are_too_many_for_its_room() {
        let mut map = Map::new(ROOM);
        let busy = u32::try_from(map.scope_txs()).unwrap();
        map.add(&[
            block(0, 1000, 0, 1),
            block(1, 2000, 1000, busy),
            block(2, 3000, 1000, 1),
        ]);

        assert_eq!(map.wants(1500.0, 1600.0), Some(1..2));
    }

    #[test]
    fn coins_join_a_dot_of_the_scope_to_its_maker_anywhere() {
        let month = 4_000_000;
        let blocks = [
            block(0, 1000, 0, 2),
            Block {
                coins: vec![
                    spent(1, (0, 1), 5),
                    spent(2, (1, 1), 3),
                    spent(2, (0, 0), 4),
                ],
                ..block(1, month, 600, 3)
            },
        ];
        let map = scoped(&blocks, 1..2);

        let coin = |maker: At, spender: At, amount| Coin {
            maker,
            spender,
            from: map.dot(maker.0, maker.1).unwrap(),
            to: map.dot(spender.0, spender.1).unwrap(),
            amount,
        };
        assert_eq!(
            map.coins(),
            [
                coin((0, 1), (1, 1), 5),
                coin((0, 0), (1, 2), 4),
                coin((1, 1), (1, 2), 3),
            ]
        );
        assert_eq!(map.path(1, 2, 500).map(|path| path.len()), Some(3));
        // The maker's block is not in the scope.
        assert_eq!(map.path(0, 0, 500), None);
        // The coin within the newer month makes no arc.
        assert_eq!(map.folds().most_link(crate::fold::Level::Month), 9);
    }

    #[test]
    fn the_coins_that_leave_the_scope_follow_it_in_order() {
        let blocks: Vec<_> = (0..4)
            .map(|height| block(height, 1000 * (height + 1), 1000, 1))
            .collect();
        let mut map = scoped(&blocks, 0..2);
        let spend = |maker, spender| Spend {
            maker: (maker, 0),
            spender: (spender, 0),
            amount: 1,
        };

        // Out of order: the first blocks are still to come.
        map.add_outgoing(1..2, &[spend(1, 3)]);
        assert_eq!(map.coins(), []);
        // A spender the map does not have is left out.
        map.add_outgoing(0..1, &[spend(0, 2), spend(0, 9)]);
        map.add_outgoing(1..2, &[spend(1, 3)]);
        assert_eq!(map.coins(), map.placed(&[spend(0, 2), spend(1, 3)]));
        assert_eq!(map.path(0, 0, 500).map(|path| path.len()), Some(1));

        // A block synced later spends from both: two coins of one maker are one.
        map.add(&[Block {
            coins: vec![
                load::Coin {
                    tx: 0,
                    maker: (1, 0),
                    amount: 2,
                },
                load::Coin {
                    tx: 0,
                    maker: (1, 0),
                    amount: 3,
                },
            ],
            ..block(4, 5000, 1000, 1)
        }]);
        assert_eq!(
            map.coins().last().map(|coin| (coin.spender, coin.amount)),
            Some(((4, 0), 5))
        );
    }

    #[test]
    fn with_no_room_the_oldest_arcs_go_and_no_block_is_left_out() {
        let blocks: Vec<_> = (0..5)
            .map(|height| Block {
                coins: (height > 0)
                    .then(|| spent(0, (height - 1, 0), 1))
                    .into_iter()
                    .collect(),
                ..block(height, 3600 * height, 3600, 1)
            })
            .collect();
        let mut map = Map::new(0);
        map.add(&blocks);

        assert_eq!((map.blocks(), map.folds().links()), (5, 0));
        assert_eq!(map.left_out(), Some(5 * 3600));
        let mut roomy = Map::new(ROOM);
        roomy.add(&blocks);
        assert_eq!((roomy.folds().links(), roomy.left_out()), (4, None));
    }

    #[test]
    fn a_saved_map_takes_the_later_blocks_as_if_it_had_read_them_all() {
        let day = 86_400;
        let blocks: Vec<_> = (0..8)
            .map(|height| Block {
                coins: if height > 1 {
                    vec![
                        spent(0, (height - 1, 0), 1),
                        spent(0, (height - 2, 0), u64::from(height)),
                    ]
                } else {
                    Vec::new()
                },
                // Two blocks to a day, so that one is saved half done.
                ..block(height, day / 2 * (height + 1), day / 2, 2)
            })
            .collect();
        let mut whole = Map::new(ROOM);
        whole.add(&blocks);
        let dir = tempfile::tempdir().unwrap();
        let mut first = Map::new(ROOM);
        first.add(&blocks[..5]);
        saved::write(dir.path(), &first.save([1; 32])).unwrap();

        let mut again = Map::new(ROOM);
        again.add(&blocks[..1]);
        again.restore(saved::read(dir.path()).unwrap());
        assert_eq!((again.blocks(), again.txs()), (5, 10));
        again.add(&blocks[5..]);

        // Every number of both, as a copy of each would hold them.
        assert_eq!(again.save([1; 32]), whole.save([1; 32]));
        assert_eq!(again.dot(7, 1), whole.dot(7, 1));
        for level in crate::fold::Level::ALL {
            let (start, _) = level.period(i64::from(day));
            let links: Vec<_> = again.folds().links_from(level, start).collect();
            assert_eq!(
                links,
                whole.folds().links_from(level, start).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn pointing_finds_the_dot_under_the_mouse_read_or_not() {
        let map = scoped(&[block(0, 1000, 0, 1), block(1, 1600, 600, 2)], 0..2);
        let dot = map.dots()[1];

        // Each block stands at its time, its first transaction lowest.
        let lay = Lay::default();
        let height = f64::from(lay.spot(dot).1);
        let found = map.at(1600.0, height, (5.0, 0.01), lay, true);

        assert_eq!(
            found,
            Some(Found {
                block: 1,
                tx: 0,
                time: 1600,
                dot,
            })
        );
        assert_eq!(map.at(1450.0, height, (5.0, 0.01), lay, true), None);

        // With nothing read, and so no scope, it is found all the same.
        let mut unread = Map::new(ROOM);
        unread.add(&[block(0, 1000, 0, 1), block(1, 1600, 600, 2)]);
        assert!(unread.dots().is_empty());
        let found = unread.at(1600.0, height, (5.0, 0.01), lay, true);
        assert_eq!(found.map(|found| (found.block, found.tx)), Some((1, 0)));
    }

    #[test]
    fn blocks_stand_in_chain_order_whatever_their_clocks() {
        // The second block's header is 500 s behind the first's, and the third
        // block's agrees with it.
        let clock = |clock, block: Block| Block { clock, ..block };
        let blocks = [
            block(0, 1_000, 0, 2),
            clock(500, block(1, 1_000, 0, 2)),
            clock(500, block(2, 1_000, 0, 2)),
            block(3, 4_000, 3_000, 2),
        ];
        let map = scoped(&blocks, 0..4);
        let stands: Vec<u32> = map.dots().iter().map(|dot| dot.clock).step_by(2).collect();
        assert_eq!(stands, [1_000, 1_030, 1_060, 4_000]);
        assert_eq!(map.header_time(1), 500);

        for axes in [Axes::Days, Axes::Hours, Axes::Blocks] {
            let lay = Lay::still(axes);
            for (pair, height) in map.dots().chunks(2).zip(0..) {
                // Never left of the column or the place of the block before,
                // and in the same column never lower.
                if let Some(before) = map.dots().get((height as usize * 2).wrapping_sub(2)) {
                    let column = axes.column().max(1);
                    let (was, is) = (before.clock / column, pair[0].clock / column);
                    assert!(is >= was, "{axes:?}");
                    let rows = (lay.spot(*before).1, lay.spot(pair[0]).1);
                    assert!(column == 1 || is > was || rows.1 <= rows.0, "{axes:?}");
                }
                // Each is pointed at where it stands.
                for (tx, &dot) in (0..).zip(pair) {
                    let (time, up) = lay.spot(dot);
                    let found = map.at(time, f64::from(up), (5.0, 0.000_1), lay, true);
                    let found = found.map(|found| (found.block, found.tx));
                    assert_eq!(found, Some((height, tx)), "{axes:?}");
                }
            }
        }
        // A view that ends before the first one's time still takes them in.
        assert_eq!(map.blocks_in(1_020.0, 1_070.0), 1..4);

        // A saved copy stands them the same.
        let mut copy = Map::new(ROOM);
        copy.restore(saved::decode(&map.save([0; 32])).unwrap());
        assert_eq!(copy.dot(2, 0).map(|dot| dot.clock), Some(1_060));
    }

    #[test]
    fn a_big_dot_is_pointed_at_anywhere_on_it() {
        let mut map = scoped(&[block(0, 1_000, 0, 1)], 0..1);
        map.set_scope(0..1, &[Vec::new()], &[vec![100_000_000_000]]);
        let lay = Lay::still(Axes::Blocks);
        let (time, height) = lay.spot(map.dots()[0]);
        // A second is a point across, and the whole height 100 points.
        let at = |points: f64, sized| {
            let reach = (REACH, REACH / 100.0);
            map.at(time + points, height.into(), reach, lay, sized)
        };

        // Its radius is 8 points, past the reach of a small one.
        assert!(at(7.0, true).is_some());
        assert!(at(9.0, true).is_none());
        // With all dots one size, it is reached as a small one.
        assert!(at(7.0, false).is_none());
    }

    #[test]
    fn a_dot_is_bigger_the_more_its_transaction_moves() {
        // Nothing, 0.001, 0.01, 1, 100 and 1,000 BTC, and more than all.
        for (satoshis, size) in [
            (0, 1.0),
            (100_000, 1.0),
            (1_000_000, 1.5),
            (100_000_000, 2.5),
            (10_000_000_000, 3.5),
            (100_000_000_000, 4.0),
            (u64::MAX, MOST_BIG),
        ] {
            assert!((big(satoshis) - size).abs() < 1e-6, "{satoshis}");
        }

        let mut map = scoped(&[block(0, 1_000, 0, 2)], 0..1);
        map.set_scope(0..1, &[Vec::new()], &[vec![5_000_000_000, 0]]);
        let looks: Vec<(u32, bool)> = map
            .dots()
            .iter()
            .map(|dot| (dot.mined, dot.big > 1.0))
            .collect();
        assert_eq!(looks, [(1, true), (0, false)]);
    }
}
