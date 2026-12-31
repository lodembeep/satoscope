//! The followed path over rings, where no transaction shows by itself: a bead
//! with a count for each period that has one, and arcs to later periods. Among
//! dots the path is the map's own lines. No graphics card here.

use egui::epaint::CubicBezierShape;
use egui::{Align2, Color32, FontId, Painter, Pos2, Stroke, vec2};

use std::collections::BTreeMap;

use crate::coins::{At, Coin};
use crate::fold::Level;
use crate::lines;
use crate::map::Dot;

/// The path, and the ring of the point of it looked at.
const LINE: Color32 = Color32::from_rgb(235, 247, 255);
/// The radius of a bead, in points.
const BEAD: f32 = 9.0;

/// The transactions of the path in one period.
#[derive(Debug, PartialEq)]
struct Bead {
    /// Where the ring of the period stands: across as a time.
    time: f64,
    /// In chain order.
    txs: Vec<At>,
}

/// A line of the path, from a bead to another.
#[derive(Debug, PartialEq, Eq)]
struct Arc {
    from: usize,
    to: usize,
    /// All the coins between the two, in satoshis.
    amount: u64,
}

/// The path of `coins` through the followed transaction `root`, which is on it
/// even with no coin, as beads of the periods of `level` on a chain whose
/// blocks go from `first` to `last`, and the arcs between them. A coin within
/// a period has no arc.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn beads(
    root: (At, Dot),
    coins: &[Coin],
    level: Level,
    (first, last): (f64, f64),
) -> (Vec<Bead>, Vec<Arc>) {
    // In chain order, and so in the order of their periods.
    let mut txs: BTreeMap<At, u32> = coins
        .iter()
        .flat_map(|coin| [(coin.maker, coin.from.time), (coin.spender, coin.to.time)])
        .collect();
    txs.insert(root.0, root.1.time);
    let mut beads: Vec<Bead> = Vec::new();
    let mut of = BTreeMap::new();
    let mut latest = None;
    for (at, time) in txs {
        let (start, end) = level.period(i64::from(time));
        if latest != Some(start) {
            latest = Some(start);
            let middle = f64::midpoint(start as f64, end as f64);
            beads.push(Bead {
                time: middle.clamp(first, last),
                txs: Vec::new(),
            });
        }
        if let Some(bead) = beads.last_mut() {
            bead.txs.push(at);
        }
        of.insert(at, beads.len() - 1);
    }
    let mut sums: BTreeMap<(usize, usize), u64> = BTreeMap::new();
    for coin in coins {
        if let (Some(&from), Some(&to)) = (of.get(&coin.maker), of.get(&coin.spender))
            && from != to
        {
            let amount = sums.entry((from, to)).or_default();
            *amount = amount.saturating_add(coin.amount);
        }
    }
    let arcs = sums
        .into_iter()
        .map(|((from, to), amount)| Arc { from, to, amount })
        .collect();

    (beads, arcs)
}

/// Draws the path through `root` over rings: see [`beads`]. `screen` tells
/// where a time is on the rings' line. The bead of `root` is ringed in
/// `ring`, and that of `seen`, the point looked at, in white.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw(
    painter: &Painter,
    root: (At, Dot),
    seen: At,
    coins: &[Coin],
    level: Level,
    chain: (f64, f64),
    screen: impl Fn(f64) -> Pos2,
    ring: Color32,
) {
    let (beads, arcs) = beads(root, coins, level, chain);
    for arc in arcs {
        let (a, b) = (screen(beads[arc.from].time), screen(beads[arc.to].time));
        let ceiling = ((a.y - painter.clip_rect().min.y) * 0.6).max(0.0);
        let rise = vec2(0.0, (14.0 + 0.34 * (b.x - a.x).abs()).min(ceiling) * 1.25);
        painter.add(CubicBezierShape::from_points_stroke(
            [a, a - rise, b - rise, b],
            false,
            Color32::TRANSPARENT,
            Stroke::new(lines::width(arc.amount), LINE),
        ));
    }
    for bead in &beads {
        let centre = screen(bead.time);
        painter.circle(
            centre,
            BEAD,
            Color32::from_rgb(27, 29, 35),
            Stroke::new(1.5, LINE),
        );
        painter.text(
            centre,
            Align2::CENTER_CENTER,
            bead.txs.len(),
            FontId::proportional(10.0),
            LINE,
        );
        if bead.txs.contains(&root.0) {
            painter.circle_stroke(centre, BEAD + 3.0, Stroke::new(1.5, ring));
        } else if bead.txs.contains(&seen) {
            painter.circle_stroke(centre, BEAD + 3.0, Stroke::new(1.5, LINE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u32 = 86_400;

    fn dot(time: u32) -> Dot {
        Dot {
            clock: time,
            time,
            offset: 0.0,
            order: 0.0,
            big: 1.0,
            mined: 0,
        }
    }

    /// The only transaction of the block at `height`, at `time`.
    fn tx(height: u32, time: u32) -> (At, Dot) {
        ((height, 0), dot(time))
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

    #[test]
    fn over_rings_the_path_is_a_bead_for_each_period() {
        let first = tx(0, DAY + 10);
        let second = tx(1, DAY + 20);
        let third = tx(2, 3 * DAY + 10);
        let coins = [
            coin(first, second, 1),
            coin(second, third, 2),
            coin(first, third, 3),
        ];
        let day = f64::from(DAY);

        let (beads, arcs) = beads(first, &coins, Level::Day, (day, 10.0 * day));

        assert_eq!(
            beads,
            [
                Bead {
                    time: 1.5 * day,
                    txs: vec![(0, 0), (1, 0)]
                },
                Bead {
                    time: 3.5 * day,
                    txs: vec![(2, 0)]
                }
            ]
        );
        assert_eq!(
            arcs,
            [Arc {
                from: 0,
                to: 1,
                amount: 5
            }]
        );
    }

    #[test]
    fn a_transaction_with_no_coin_is_still_on_its_path() {
        let (beads, arcs) = beads(tx(0, DAY), &[], Level::Day, (0.0, f64::from(DAY)));

        assert_eq!(beads.len(), 1);
        assert_eq!(beads[0].txs, [(0, 0)]);
        assert_eq!(arcs, [] as [Arc; 0]);
    }
}
