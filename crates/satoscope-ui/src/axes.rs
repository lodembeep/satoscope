//! Time on both axes of the transactions mode: the big step of time across,
//! the finer one up. Which two they are follows the zoom. A dot's place comes
//! from the clock of its block's header and its place in the block, and
//! nothing else.
//! `dots.wgsl` and `lines.wgsl` work it out the same way.

use crate::map::Dot;

const HOUR: u32 = 3_600;
const DAY: u32 = 24 * HOUR;

/// How much of a column the transactions of one block take across.
pub(crate) const WIDE: f64 = 0.8;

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

    /// The heights to name at the left of a view of `top` and `part` of the
    /// height, and their names: the less of a column is in view, the finer.
    #[must_use]
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )]
    pub fn marks(self, (top, part): (f64, f64)) -> Vec<(f32, String)> {
        // What a column is counted in, the steps of it that are named, widest
        // first, and the most names in view.
        let (count, steps, most): (u32, &[u32], f64) = match self {
            // Seconds.
            Self::Days => (
                DAY,
                &[
                    14_400, 7_200, 3_600, 1_800, 900, 600, 300, 120, 60, 30, 15, 10, 5,
                ],
                8.0,
            ),
            Self::Hours => (HOUR, &[600, 300, 120, 60, 30, 15, 10, 5, 2, 1], 8.0),
            // Thousandths of the block: whole, only its ends are named.
            Self::Blocks => (1_000, &[1_000, 250, 100, 50, 20, 10, 5, 2, 1], 4.0),
        };
        let column = f64::from(LOW - HIGH);
        let seen = part / column * f64::from(count);
        let step = steps
            .iter()
            .rev()
            .copied()
            .find(|&step| seen / f64::from(step) <= most)
            .unwrap_or(steps[0]);
        // How much of the column is under a height.
        let under =
            |height: f64| ((f64::from(LOW) - height) / column).clamp(0.0, 1.0) * f64::from(count);
        let first = (under(top + part) / f64::from(step)).ceil() as u32;
        let last = (under(top) / f64::from(step)).floor() as u32;

        (first..=last)
            .map(|mark| {
                let at = mark * step;
                (rise(at as f32 / count as f32), self.name(at, step))
            })
            .collect()
    }

    /// What the mark `at` of a column is called, among marks `step` apart.
    fn name(self, at: u32, step: u32) -> String {
        let seconds = if step.is_multiple_of(60) {
            String::new()
        } else {
            format!(":{:02}", at % 60)
        };
        match self {
            Self::Days => format!("{:02}:{:02}{seconds}", at / HOUR, at / 60 % 60),
            Self::Hours => format!(":{:02}{seconds}", at / 60),
            Self::Blocks if at == 0 => "first".to_string(),
            Self::Blocks if at == 1_000 => "last".to_string(),
            Self::Blocks if step >= 10 => format!("{}%", at / 10),
            Self::Blocks => format!("{}.{}%", at / 10, at % 10),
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

    /// The names of the marks of a view of `part` of the height, its middle at
    /// the height `middle`.
    fn names(axes: Axes, middle: f64, part: f64) -> Vec<String> {
        axes.marks((middle - part / 2.0, part))
            .into_iter()
            .map(|(_, name)| name)
            .collect()
    }

    #[test]
    fn the_whole_height_names_a_few_times_of_a_column() {
        assert_eq!(
            names(Axes::Days, 0.5, 1.04),
            [
                "00:00", "04:00", "08:00", "12:00", "16:00", "20:00", "24:00"
            ]
        );
        assert_eq!(
            names(Axes::Hours, 0.5, 1.04),
            [":00", ":10", ":20", ":30", ":40", ":50", ":60"]
        );
        assert_eq!(names(Axes::Blocks, 0.5, 1.04), ["first", "last"]);
    }

    #[test]
    fn a_closer_height_names_finer_times_of_those_in_view() {
        // A little over two hours around noon.
        assert_eq!(
            names(Axes::Days, 0.5, 0.09),
            ["11:00", "11:30", "12:00", "12:30", "13:00"]
        );
        // The closest the camera goes.
        assert_eq!(
            names(Axes::Days, 0.5, 0.001),
            [
                "11:59:15", "11:59:30", "11:59:45", "12:00:00", "12:00:15", "12:00:30", "12:00:45"
            ]
        );
        assert_eq!(
            names(Axes::Hours, 0.5, 0.001),
            [":29:58", ":29:59", ":30:00", ":30:01", ":30:02"]
        );
        assert_eq!(names(Axes::Blocks, 0.5, 0.45), ["25%", "50%", "75%"]);
        assert_eq!(names(Axes::Blocks, 0.5, 0.004), ["49.8%", "50.0%", "50.2%"]);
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
