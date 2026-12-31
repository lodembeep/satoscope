//! Time on both axes of the transactions mode: the big step of time across,
//! the finer one up. Which two they are follows the zoom. A dot's place comes
//! from the clock of its block's header and its place in the block, and
//! nothing else.
//! `dots.wgsl` and `lines.wgsl` work it out the same way.

use crate::map::Dot;

const HOUR: u32 = 3_600;
const DAY: u32 = 24 * HOUR;

/// How much of a column the transactions of one block take across.
const WIDE: f64 = 0.8;

/// The height of the earliest, or first, in a column, from 0 at the top of the
/// map to 1 at its bottom.
const LOW: f32 = 0.95;

/// The height of the latest, or last.
const HIGH: f32 = 0.05;

/// What across and up stand for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Axes {
    /// A column is a day, up is the time of day.
    Days,
    /// A column is an hour, up is the minute.
    Hours,
    /// A column is a block, at its time, up is the place in it.
    #[default]
    Blocks,
}

/// The height a `part` of the way up a column.
fn rise(part: f32) -> f32 {
    LOW - (LOW - HIGH) * part
}

impl Axes {
    /// The axes of a view of `span` seconds.
    #[must_use]
    pub fn of(span: f64) -> Self {
        if span >= f64::from(2 * DAY) {
            Self::Days
        } else if span >= f64::from(3 * HOUR) {
            Self::Hours
        } else {
            Self::Blocks
        }
    }

    /// The seconds of one column: none when each block stands at its own time.
    #[must_use]
    pub fn column(self) -> u32 {
        match self {
            Self::Days => DAY,
            Self::Hours => HOUR,
            Self::Blocks => 0,
        }
    }

    /// Where a dot stands: across as a time, in Unix seconds, and its height.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn spot(self, dot: Dot) -> (f64, f32) {
        let column = self.column();
        if column == 0 {
            return (f64::from(dot.clock), rise(dot.order.max(0.0)));
        }
        let into = dot.clock % column;
        // The only one of its block stands in the middle of its column.
        let order = if dot.order < 0.0 { 0.5 } else { dot.order };
        let across = f64::from(column) * (0.5 + WIDE * (f64::from(order) - 0.5));

        (
            f64::from(dot.clock - into) + across,
            rise(into as f32 / column as f32),
        )
    }

    /// What across and up are, to be read at the top of the map.
    #[must_use]
    pub fn told(self) -> &'static str {
        match self {
            Self::Days => "across: days, up: time of day",
            Self::Hours => "across: hours, up: minute",
            Self::Blocks => "across: blocks, up: place in the block",
        }
    }

    /// The heights to name at the left of the map, and their names.
    #[must_use]
    pub fn marks(self) -> Vec<(f32, String)> {
        #[allow(clippy::cast_precision_loss)]
        let parts = |count: u32, step: usize, name: fn(u32) -> String| {
            (0..=count)
                .step_by(step)
                .map(|part| (rise(part as f32 / count as f32), name(part)))
                .collect()
        };
        match self {
            Self::Days => parts(24, 4, |hour| format!("{hour:02}:00")),
            Self::Hours => parts(60, 10, |minute| format!(":{minute:02}")),
            Self::Blocks => vec![(LOW, "first".to_string()), (HIGH, "last".to_string())],
        }
    }
}

/// How the dots are laid out: on the way from one pair of axes to another.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Lay {
    pub from: Axes,
    pub to: Axes,
    /// How much of the way is done, from 0 to 1.
    pub done: f32,
}

impl Lay {
    /// Laid out by `axes`, on the way nowhere.
    #[must_use]
    pub fn still(axes: Axes) -> Self {
        Self {
            from: axes,
            to: axes,
            done: 1.0,
        }
    }

    /// Where a dot stands now: see [`Axes::spot`].
    #[must_use]
    pub fn spot(self, dot: Dot) -> (f64, f32) {
        let (from, to) = (self.from.spot(dot), self.to.spot(dot));

        (
            from.0 + (to.0 - from.0) * f64::from(self.done),
            from.1 + (to.1 - from.1) * self.done,
        )
    }

    /// The most a dot stands from its block's time, in seconds.
    #[must_use]
    pub fn reach(self) -> f64 {
        f64::from(self.from.column().max(self.to.column()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 05:00 on 3 January 1970.
    const TIME: u32 = 2 * DAY + 5 * HOUR;

    fn dot(order: f32) -> Dot {
        Dot {
            clock: TIME,
            time: TIME,
            offset: 0.0,
            order,
            big: 1.0,
            mined: 0,
        }
    }

    #[test]
    fn a_wider_view_takes_a_bigger_step_across() {
        assert_eq!(Axes::of(f64::from(7 * DAY)), Axes::Days);
        assert_eq!(Axes::of(f64::from(DAY)), Axes::Hours);
        assert_eq!(Axes::of(f64::from(HOUR)), Axes::Blocks);
    }

    #[test]
    fn in_the_days_view_up_is_the_time_of_day() {
        let (across, height) = Axes::Days.spot(dot(-1.0));
        assert!((across - f64::from(2 * DAY + DAY / 2)).abs() < 1e-6);
        assert!((height - rise(5.0 / 24.0)).abs() < 1e-6);

        // The block's transactions sit side by side in their order.
        let (first, _) = Axes::Days.spot(dot(0.0));
        let (last, _) = Axes::Days.spot(dot(1.0));
        assert!((last - first - WIDE * f64::from(DAY)).abs() < 1e-6);
    }

    #[test]
    fn in_the_blocks_view_up_is_the_place_in_the_block() {
        for (order, at) in [(-1.0, LOW), (0.0, LOW), (1.0, HIGH)] {
            let (across, height) = Axes::Blocks.spot(dot(order));
            assert!((across - f64::from(TIME)).abs() < 1e-6);
            assert!((height - at).abs() < 1e-6);
        }
    }

    #[test]
    fn a_dot_stands_at_its_clock_even_when_that_is_behind() {
        let behind = Dot {
            clock: TIME - 100,
            ..dot(0.0)
        };
        let (across, _) = Axes::Blocks.spot(behind);
        assert!((across - f64::from(TIME - 100)).abs() < 1e-6);
    }

    #[test]
    fn a_sliding_dot_is_between_its_two_places() {
        let lay = Lay {
            from: Axes::Hours,
            to: Axes::Blocks,
            done: 0.5,
        };
        let (from, to) = (Axes::Hours.spot(dot(1.0)), Axes::Blocks.spot(dot(1.0)));
        let (across, height) = lay.spot(dot(1.0));

        assert!((across - f64::midpoint(from.0, to.0)).abs() < 1e-6);
        assert!((height - f32::midpoint(from.1, to.1)).abs() < 1e-6);
        assert!((lay.reach() - f64::from(HOUR)).abs() < 1e-6);
    }
}
