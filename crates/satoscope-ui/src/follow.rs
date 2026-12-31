//! The path of the followed transaction as it is drawn over the map. It is
//! laid out apart from the dots, so that no coin of it ever runs back, and
//! those of it that would sit on each other are one bead: over rings, those of
//! one period. No graphics card here.

use std::collections::{HashMap, HashSet};

use egui::epaint::CubicBezierShape;
use egui::{Align2, Color32, FontId, Painter, Pos2, Stroke, vec2};

use crate::axes::{Axes, Lay, WIDE};
use crate::coins::{At, Coin};
use crate::fold::Level;
use crate::lines;
use crate::map::Dot;

/// A line of the path, and one of a point's own line.
const LINE: Color32 = Color32::from_rgb(235, 247, 255);
/// The alpha of the path, and of what is not on the line of the point looked
/// at.
const BRIGHT: u8 = 235;
const FAINT: u8 = 55;
/// The radius of a lone transaction, and of a bead with its count, in points.
const LONE: f32 = 3.5;
const BEAD: f32 = 9.0;

/// Where something of the path stands: across as a time, in Unix seconds,
/// and its height.
pub(crate) type Spot = (f64, f32);

/// The transactions that `coins` join, each with its dot, in chain order.
pub(crate) fn txs(coins: &[Coin]) -> Vec<(At, Dot)> {
    let mut txs: Vec<(At, Dot)> = coins
        .iter()
        .flat_map(|coin| [(coin.maker, coin.from), (coin.spender, coin.to)])
        .collect();
    txs.sort_unstable_by_key(|&(at, _)| at);
    txs.dedup_by_key(|&mut (at, _)| at);

    txs
}

/// Where each of `txs`, which are in chain order, stands on `axes`. None is
/// left of one before it: across goes by the time of the block, which never
/// runs back, and not by the clock of its header. In a column those of the
/// path stand side by side in chain order, at their own heights.
fn still(txs: &[(At, Dot)], axes: Axes) -> Vec<Spot> {
    let column = axes.column();
    if column == 0 {
        return txs
            .iter()
            .map(|&(_, dot)| (f64::from(dot.time), axes.spot(dot).1))
            .collect();
    }
    let start = |dot: Dot| dot.time - dot.time % column;
    let mut many: HashMap<u32, u32> = HashMap::new();
    for &(_, dot) in txs {
        *many.entry(start(dot)).or_default() += 1;
    }
    let mut before: HashMap<u32, u32> = HashMap::new();

    txs.iter()
        .map(|&(_, dot)| {
            let left = start(dot);
            let rank = before.entry(left).or_default();
            // The only one of its column stands in the middle of it.
            let part = match many[&left] {
                1 => 0.5,
                all => f64::from(*rank) / f64::from(all - 1),
            };
            *rank += 1;
            let across = f64::from(column) * (0.5 + WIDE * (part - 0.5));

            (f64::from(left) + across, axes.spot(dot).1)
        })
        .collect()
}

/// Where each of `txs` stands as the map is laid out by `lay`: on the way from
/// one pair of axes to another with the dots.
pub(crate) fn spots(txs: &[(At, Dot)], lay: Lay) -> Vec<Spot> {
    let (from, to) = (still(txs, lay.from), still(txs, lay.to));

    from.into_iter()
        .zip(to)
        .map(|(from, to)| {
            (
                from.0 + (to.0 - from.0) * f64::from(lay.done),
                from.1 + (to.1 - from.1) * lay.done,
            )
        })
        .collect()
}

/// Transactions of the path drawn as one.
#[derive(Debug, PartialEq)]
pub(crate) struct Bead {
    /// Their places in the list of [`txs`], in chain order.
    pub(crate) txs: Vec<usize>,
    pub(crate) spot: Spot,
}

/// A line of the path, from a bead to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Link {
    pub(crate) from: usize,
    pub(crate) to: usize,
    /// All the coins between the two, in satoshis.
    pub(crate) amount: u64,
}

/// The beads of `spots`, and the bead of each. `cell` tells which cell a spot
/// is in, and where across the cell's bead stands: those of one cell are one
/// bead, at the mean of their heights. As cells stand left to right as their
/// spots do, no bead is left of one before it.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
pub(crate) fn beads(
    spots: &[Spot],
    cell: impl Fn(Spot) -> ((i64, i64), f64),
) -> (Vec<Bead>, Vec<usize>) {
    let mut beads: Vec<Bead> = Vec::new();
    let mut held: HashMap<(i64, i64), usize> = HashMap::new();
    let of = spots
        .iter()
        .enumerate()
        .map(|(index, &spot)| {
            let (key, across) = cell(spot);
            let bead = *held.entry(key).or_insert_with(|| {
                beads.push(Bead {
                    txs: Vec::new(),
                    spot: (across, 0.0),
                });
                beads.len() - 1
            });
            beads[bead].txs.push(index);
            beads[bead].spot.1 += spot.1;
            bead
        })
        .collect();
    for bead in &mut beads {
        bead.spot.1 /= bead.txs.len() as f32;
    }

    (beads, of)
}

/// The cells of a view in which a bead takes `wide` seconds across and `tall`
/// of the height. They are fixed to the map, so a drag changes no bead.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn grid(wide: f64, tall: f64) -> impl Fn(Spot) -> ((i64, i64), f64) {
    move |(time, height)| {
        let across = (time / wide).floor();
        let down = (f64::from(height) / tall).floor();

        ((across as i64, down as i64), (across + 0.5) * wide)
    }
}

/// The lines between beads: `of` is the bead of each of `txs`. A coin that
/// stays within a bead has none.
pub(crate) fn links(txs: &[(At, Dot)], coins: &[Coin], of: &[usize]) -> Vec<Link> {
    let bead = |at: At| {
        let index = txs.binary_search_by_key(&at, |&(at, _)| at).ok()?;
        of.get(index).copied()
    };
    let mut links: HashMap<(usize, usize), u64> = HashMap::new();
    for coin in coins {
        if let (Some(from), Some(to)) = (bead(coin.maker), bead(coin.spender))
            && from != to
        {
            let amount = links.entry((from, to)).or_default();
            *amount = amount.saturating_add(coin.amount);
        }
    }
    let mut links: Vec<Link> = links
        .into_iter()
        .map(|((from, to), amount)| Link { from, to, amount })
        .collect();
    links.sort_unstable_by_key(|link| (link.from, link.to));

    links
}

/// The coins on the ways between two transactions, by the transactions they
/// join. None if neither's coins come to the other.
pub(crate) fn between(coins: &[Coin], one: At, other: At) -> HashSet<(At, At)> {
    let (first, last) = (one.min(other), one.max(other));
    let mut onward: HashMap<At, Vec<At>> = HashMap::new();
    let mut back: HashMap<At, Vec<At>> = HashMap::new();
    for coin in coins {
        onward.entry(coin.maker).or_default().push(coin.spender);
        back.entry(coin.spender).or_default().push(coin.maker);
    }
    let reach = |from: At, next: &HashMap<At, Vec<At>>| {
        let mut reached = HashSet::from([from]);
        let mut left = vec![from];
        while let Some(here) = left.pop() {
            for &there in next.get(&here).into_iter().flatten() {
                if reached.insert(there) {
                    left.push(there);
                }
            }
        }

        reached
    };
    let (after, before) = (reach(first, &onward), reach(last, &back));

    coins
        .iter()
        .filter(|coin| after.contains(&coin.maker) && before.contains(&coin.spender))
        .map(|coin| (coin.maker, coin.spender))
        .collect()
}

/// How the view shows the path.
#[derive(Debug, Clone, Copy)]
pub(crate) enum View {
    /// Single dots, laid out by `lay`: a bead takes `wide` seconds across and
    /// `tall` of the height.
    Dots { lay: Lay, wide: f64, tall: f64 },
    /// Rings of the periods of `level`, on a chain whose blocks go from
    /// `first` to `last`.
    Rings { level: Level, first: f64, last: f64 },
}

/// The path as it stands on screen.
#[derive(Debug)]
pub(crate) struct Shape {
    /// Where each bead is, and its transactions in chain order.
    pub(crate) beads: Vec<(Pos2, Vec<At>)>,
    links: Vec<Link>,
    /// The bead of each transaction.
    of: HashMap<At, usize>,
    rings: bool,
}

/// The transactions of the path of `coins` through the followed one, `root`,
/// which is on it even with no coin, each with its dot, in chain order.
pub(crate) fn path(root: (At, Dot), coins: &[Coin]) -> Vec<(At, Dot)> {
    let mut txs = txs(coins);
    if let Err(place) = txs.binary_search_by_key(&root.0, |&(at, _)| at) {
        txs.insert(place, root);
    }

    txs
}

/// The path of `coins` through `root`, as [`path`] has it, on screen. `screen`
/// tells where a spot is.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
pub(crate) fn shape(
    root: (At, Dot),
    coins: &[Coin],
    view: View,
    screen: impl Fn(Spot) -> Pos2,
) -> Shape {
    let txs = path(root, coins);
    let (beads, of) = match view {
        View::Dots { lay, wide, tall } => beads(&spots(&txs, lay), grid(wide, tall)),
        View::Rings { level, first, last } => {
            // All on the middle line, one bead for each period, where its
            // ring is.
            let spots: Vec<Spot> = txs
                .iter()
                .map(|&(_, dot)| (f64::from(dot.time), 0.5))
                .collect();
            beads(&spots, |(time, _)| {
                let (start, end) = level.period(time as i64);
                let middle = f64::midpoint(start as f64, end as f64);
                ((start, 0), middle.clamp(first, last))
            })
        }
    };

    Shape {
        links: links(&txs, coins, &of),
        of: txs.iter().map(|&(at, _)| at).zip(of).collect(),
        beads: beads
            .into_iter()
            .map(|bead| {
                let held = bead.txs.iter().map(|&index| txs[index].0).collect();
                (screen(bead.spot), held)
            })
            .collect(),
        rings: matches!(view, View::Rings { .. }),
    }
}

impl Shape {
    /// The radius of a bead. Over rings every bead has its count.
    fn radius(&self, bead: usize) -> f32 {
        if self.rings || self.beads[bead].1.len() > 1 {
            BEAD
        } else {
            LONE
        }
    }

    /// The bead at `mouse`, the nearest if two are.
    pub(crate) fn at(&self, mouse: Pos2) -> Option<usize> {
        (0..self.beads.len())
            .map(|bead| (bead, self.beads[bead].0.distance(mouse)))
            .filter(|&(bead, far)| far <= self.radius(bead) + 3.0)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(bead, _)| bead)
    }

    /// Draws the path. With `seen` other than the followed `root`, the line
    /// between the two stays bright and the rest fades.
    pub(crate) fn draw(
        &self,
        painter: &Painter,
        coins: &[Coin],
        root: At,
        seen: At,
        ring: Color32,
    ) {
        // The pairs of beads and the beads on the line of the one looked at.
        let lit = (seen != root).then(|| {
            let ways = between(coins, root, seen);
            let pair =
                |(maker, spender): &(At, At)| Some((*self.of.get(maker)?, *self.of.get(spender)?));
            let pairs: HashSet<(usize, usize)> = ways.iter().filter_map(pair).collect();
            let mut beads: HashSet<usize> = pairs.iter().flat_map(|&(a, b)| [a, b]).collect();
            beads.extend([root, seen].iter().filter_map(|at| self.of.get(at)));

            (pairs, beads)
        });
        let alpha = |on: bool| {
            let alpha = if on { BRIGHT } else { FAINT };
            Color32::from_rgba_unmultiplied(LINE.r(), LINE.g(), LINE.b(), alpha)
        };
        // The bright ones last, over the faint ones.
        let on = |link: &Link| {
            lit.as_ref()
                .is_none_or(|(pairs, _)| pairs.contains(&(link.from, link.to)))
        };
        for bright in [false, true] {
            for link in self.links.iter().filter(|link| on(link) == bright) {
                let (a, b) = (self.beads[link.from].0, self.beads[link.to].0);
                let stroke = Stroke::new(lines::width(link.amount), alpha(bright));
                self.line(painter, a, b, stroke);
            }
        }
        for (bead, (centre, held)) in self.beads.iter().enumerate() {
            let radius = self.radius(bead);
            let colour = alpha(lit.as_ref().is_none_or(|(_, beads)| beads.contains(&bead)));
            if radius > LONE {
                let stroke = Stroke::new(1.5, colour);
                painter.circle(*centre, radius, Color32::from_rgb(27, 29, 35), stroke);
                painter.text(
                    *centre,
                    Align2::CENTER_CENTER,
                    held.len(),
                    FontId::proportional(10.0),
                    colour,
                );
            } else {
                painter.circle_filled(*centre, radius, colour);
            }
            if held.contains(&root) {
                painter.circle_stroke(*centre, radius + 3.0, Stroke::new(1.5, ring));
            } else if held.contains(&seen) {
                painter.circle_stroke(*centre, radius + 3.0, Stroke::new(1.5, LINE));
            }
        }
    }

    /// A line of the path: an arc over rings, and among dots a curve that
    /// leaves and arrives level, as the coin lines of the map do.
    fn line(&self, painter: &Painter, a: Pos2, b: Pos2, stroke: Stroke) {
        let across = b.x - a.x;
        let bends = if self.rings {
            let ceiling = ((a.y - painter.clip_rect().min.y) * 0.6).max(0.0);
            let rise = vec2(0.0, (14.0 + 0.34 * across.abs()).min(ceiling) * 1.25);
            [a - rise, b - rise]
        } else if across.abs() < 0.5 {
            painter.line_segment([a, b], stroke);
            return;
        } else {
            [a + vec2(across / 2.0, 0.0), b - vec2(across / 2.0, 0.0)]
        };
        painter.add(CubicBezierShape::from_points_stroke(
            [a, bends[0], bends[1], b],
            false,
            Color32::TRANSPARENT,
            stroke,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u32 = 86_400;

    fn dot(time: u32, clock: u32, order: f32) -> Dot {
        Dot {
            clock,
            time,
            offset: 0.0,
            order,
            big: 1.0,
            mined: 0,
        }
    }

    fn coin(maker: (At, Dot), spender: (At, Dot), amount: u64) -> Coin {
        Coin {
            maker: maker.0,
            spender: spender.0,
            from: maker.1,
            to: spender.1,
            amount,
        }
    }

    /// Transaction `tx` of the block at `height`, a minute after the one
    /// before, its header's clock as told.
    fn tx(height: u32, tx: u32, clock: u32, order: f32) -> (At, Dot) {
        ((height, tx), dot(DAY + height * 60, clock, order))
    }

    #[test]
    fn no_coin_runs_back_on_any_axes() {
        // The spender is early in its block, and its header's clock is behind.
        let first = tx(0, 9, DAY + 100, 0.9);
        let second = tx(1, 1, DAY + 50, 0.1);
        let third = tx(2, 0, DAY + 40, 0.0);
        let coins = [coin(first, second, 1), coin(second, third, 1)];
        let txs = txs(&coins);
        for axes in [Axes::Days, Axes::Hours, Axes::Blocks] {
            let spots = spots(&txs, Lay::still(axes));
            assert!(
                spots[0].0 < spots[1].0 && spots[1].0 < spots[2].0,
                "{axes:?}"
            );
            // Each at the height of its dot.
            for (spot, &(_, dot)) in spots.iter().zip(&txs) {
                assert!((spot.1 - axes.spot(dot).1).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn the_only_one_of_a_column_stands_in_its_middle() {
        let first = tx(0, 0, DAY + 100, 0.0);
        let second = ((1, 0), dot(3 * DAY, 3 * DAY, 0.0));
        let txs = txs(&[coin(first, second, 1)]);
        let spots = spots(&txs, Lay::still(Axes::Days));

        assert!((spots[0].0 - f64::from(DAY + DAY / 2)).abs() < 1e-6);
        assert!((spots[1].0 - f64::from(3 * DAY + DAY / 2)).abs() < 1e-6);
    }

    #[test]
    fn those_of_one_cell_are_one_bead_with_no_lines_inside() {
        let spots = [(10.0, 0.11), (11.0, 0.13), (14.0, 0.5), (31.0, 0.12)];
        let (beads, of) = beads(&spots, grid(10.0, 0.1));

        assert_eq!(of, [0, 0, 1, 2]);
        assert_eq!(beads[0].txs, [0, 1]);
        assert!((beads[0].spot.0 - 15.0).abs() < 1e-9);
        assert!((beads[0].spot.1 - 0.12).abs() < 1e-6);
        // Above and below one another across, never back.
        assert!((beads[1].spot.0 - 15.0).abs() < 1e-9);
        assert!(beads[2].spot.0 > beads[1].spot.0);

        let at: Vec<(At, Dot)> = (0..4).map(|height| tx(height, 0, DAY, 0.0)).collect();
        let coins = [
            coin(at[0], at[1], 1),
            coin(at[0], at[3], 2),
            coin(at[1], at[3], 3),
        ];
        // The third has no coin here.
        let txs = txs(&coins);
        let lines = links(&txs, &coins, &[0, 0, 2]);
        assert_eq!(
            lines,
            [Link {
                from: 0,
                to: 2,
                amount: 5
            }]
        );
    }

    #[test]
    fn over_rings_the_path_is_a_bead_for_each_period() {
        let at: Vec<(At, Dot)> = [1, 2, 40, 41]
            .into_iter()
            .enumerate()
            .map(|(height, day)| {
                let time = day * DAY;
                ((u32::try_from(height).unwrap(), 0), dot(time, time, 0.0))
            })
            .collect();
        let coins = [
            coin(at[0], at[1], 1),
            coin(at[1], at[2], 2),
            coin(at[2], at[3], 3),
        ];
        let view = View::Rings {
            level: Level::Month,
            first: 0.0,
            last: f64::from(100 * DAY),
        };
        #[allow(clippy::cast_possible_truncation)]
        let shape = shape(at[0], &coins, view, |(time, height)| {
            Pos2::new((time / f64::from(DAY)) as f32, height)
        });

        let held: Vec<usize> = shape.beads.iter().map(|bead| bead.1.len()).collect();
        assert_eq!(held, [2, 2]);
        assert!(shape.beads[0].0.x < shape.beads[1].0.x);
        // The one coin from a period to a later one.
        assert_eq!(
            shape.links,
            [Link {
                from: 0,
                to: 1,
                amount: 2
            }]
        );
        assert_eq!(shape.at(shape.beads[1].0), Some(1));
        assert_eq!(shape.at(shape.beads[1].0 + vec2(0.0, 40.0)), None);
    }

    #[test]
    fn a_transaction_with_no_coin_is_still_on_its_path() {
        let view = View::Dots {
            lay: Lay::still(Axes::Blocks),
            wide: 1.0,
            tall: 0.01,
        };
        let shape = shape(tx(0, 0, DAY, 0.0), &[], view, |_| Pos2::ZERO);

        assert_eq!(shape.beads.len(), 1);
        assert_eq!(shape.beads[0].1, [(0, 0)]);
    }

    #[test]
    fn a_line_is_only_the_ways_between_two() {
        let at: Vec<(At, Dot)> = (0..6).map(|height| tx(height, 0, DAY, 0.0)).collect();
        let link = |from: usize, to: usize| coin(at[from], at[to], 1);
        // Two ways from 1 to 4, a branch off them, and what led to 1.
        let coins = [
            link(0, 1),
            link(1, 2),
            link(1, 3),
            link(2, 4),
            link(3, 4),
            link(3, 5),
        ];
        let ways = |one: usize, other: usize| {
            let mut ways: Vec<(u32, u32)> = between(&coins, at[one].0, at[other].0)
                .into_iter()
                .map(|(maker, spender)| (maker.0, spender.0))
                .collect();
            ways.sort_unstable();
            ways
        };

        assert_eq!(ways(1, 4), [(1, 2), (1, 3), (2, 4), (3, 4)]);
        // Back from the followed one the same way.
        assert_eq!(ways(4, 1), ways(1, 4));
        assert_eq!(ways(0, 1), [(0, 1)]);
        assert_eq!(ways(2, 5), []);
    }
}
