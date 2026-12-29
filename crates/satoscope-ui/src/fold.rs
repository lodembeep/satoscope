//! Zoomed out, the transactions of a period fold into one ring: which period
//! the zoom asks for, the sums of each period, and what a ring is called. No
//! screen is needed, so all of it is tested.

use crate::axis::{civil, date, days, month_days};
use crate::load::Block;

const HOUR: i64 = 3_600;
const DAY: i64 = 24 * HOUR;

/// The least a period is wide on screen, in points, to be the one shown.
const LEAST_WIDTH: f64 = 24.0;
/// The most time in view that may show single transactions, in seconds.
const DOTS_SPAN: f64 = 6.0 * 3_600.0;
/// The most single transactions in view.
const MOST_DOTS: usize = 5_000;

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// How much time one ring stands for, by the UTC calendar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// A calendar month.
    Month,
    /// A week from Monday.
    Week,
    /// A day.
    Day,
    /// An hour.
    Hour,
}

impl Level {
    /// From the longest period to the shortest.
    pub const ALL: [Self; 4] = [Self::Month, Self::Week, Self::Day, Self::Hour];

    /// Its length in seconds, a month taken as 30.44 days.
    #[must_use]
    pub fn nominal(self) -> f64 {
        match self {
            Self::Month => 30.44 * 86_400.0,
            Self::Week => 7.0 * 86_400.0,
            Self::Day => 86_400.0,
            Self::Hour => 3_600.0,
        }
    }

    /// The period to fold by when `span` seconds are `width` points across and
    /// hold `count` transactions, or `None` to show them one by one.
    #[must_use]
    pub fn of(span: f64, width: f64, count: usize) -> Option<Self> {
        if span <= DOTS_SPAN && count <= MOST_DOTS {
            return None;
        }
        let fits = |level: &Self| level.nominal() / span * width >= LEAST_WIDTH;

        Some(
            Self::ALL
                .into_iter()
                .rev()
                .find(fits)
                .unwrap_or(Self::Month),
        )
    }

    /// The start and end of the period that holds `time`, in Unix seconds.
    #[must_use]
    pub fn period(self, time: i64) -> (i64, i64) {
        let day = time.div_euclid(DAY);
        match self {
            Self::Month => {
                let (year, month, _) = civil(day);
                let first = days(year, month, 1);
                (first * DAY, (first + month_days(year, month)) * DAY)
            }
            Self::Week => {
                // 1 January 1970 was a Thursday.
                let monday = day - (day + 3).rem_euclid(7);
                (monday * DAY, (monday + 7) * DAY)
            }
            Self::Day => (day * DAY, (day + 1) * DAY),
            Self::Hour => {
                let start = time - time.rem_euclid(HOUR);
                (start, start + HOUR)
            }
        }
    }

    /// What the period that starts at `start` is called.
    #[must_use]
    pub fn title(self, start: i64) -> String {
        let (year, month, day) = civil(start.div_euclid(DAY));
        let month = MONTHS[usize::try_from(month - 1).unwrap_or(0)];
        let short = &month[..3];
        match self {
            Self::Month => format!("{month} {year}"),
            Self::Week => format!("Week of {day} {short} {year}"),
            Self::Day => format!("{day} {short} {year}"),
            Self::Hour => date(start).replace(" UTC", ""),
        }
    }

    /// What a click on its ring shows.
    #[must_use]
    pub fn opens(self) -> &'static str {
        match self {
            Self::Month | Self::Week => "days",
            Self::Day => "hours",
            Self::Hour => "transactions",
        }
    }
}

/// The blocks of one period, summed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fold {
    /// When the period starts, in Unix seconds.
    pub start: i64,
    /// When it ends.
    pub end: i64,
    /// Its transactions.
    pub txs: u64,
    /// The amounts of all their outputs, in satoshis.
    pub out: u64,
    /// The height of its first block.
    pub first: u32,
    /// The height of its last block.
    pub last: u32,
}

/// The periods of every level, built block by block as the map loads.
#[derive(Debug, Default)]
pub struct Folds {
    levels: [Vec<Fold>; 4],
    most: [u64; 4],
}

impl Folds {
    /// Adds the block that follows those added before.
    pub fn add(&mut self, block: &Block) {
        let time = i64::from(block.time);
        for level in Level::ALL {
            let folds = &mut self.levels[level as usize];
            if folds.last().is_none_or(|fold| time >= fold.end) {
                let (start, end) = level.period(time);
                folds.push(Fold {
                    start,
                    end,
                    txs: 0,
                    out: 0,
                    first: block.height,
                    last: block.height,
                });
            }
            // There is one now.
            if let Some(fold) = folds.last_mut() {
                fold.txs += u64::from(block.txs);
                fold.out = fold.out.saturating_add(block.out);
                fold.last = block.height;
                let most = &mut self.most[level as usize];
                *most = (*most).max(fold.txs);
            }
        }
    }

    /// Forgets every block.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// The periods of `level` that lie in part between two times.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn between(&self, level: Level, from: f64, to: f64) -> &[Fold] {
        let folds = &self.levels[level as usize];
        let start = folds.partition_point(|fold| (fold.end as f64) <= from);
        let end = folds.partition_point(|fold| (fold.start as f64) < to);

        &folds[start..end.max(start)]
    }

    /// The most transactions one period of `level` holds, on the whole map.
    #[must_use]
    pub fn most(&self, level: Level) -> u64 {
        self.most[level as usize]
    }
}

/// A count with a comma between thousands: `63,423`.
#[must_use]
pub fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() * 4 / 3);
    for (place, digit) in digits.chars().enumerate() {
        if place > 0 && (digits.len() - place).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }

    grouped
}

/// A count in a few letters, as written over a ring: `357`, `2.6k`, `26k`.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn short(count: u64) -> String {
    match count {
        0..=999 => count.to_string(),
        // Past this, one decimal would round to "10.0k".
        1_000..=9_949 => format!("{:.1}k", count as f64 / 1e3),
        9_950..=999_499 => format!("{:.0}k", count as f64 / 1e3),
        _ => format!("{:.1}M", count as f64 / 1e6),
    }
}

/// An amount of satoshis in BTC, with two decimals under 100 BTC.
#[must_use]
pub fn btc(satoshis: u64) -> String {
    const ONE: u64 = 100_000_000;
    if satoshis < 100 * ONE {
        let cents = (satoshis + ONE / 200) / (ONE / 100);
        format!("{}.{:02} BTC", cents / 100, cents % 100)
    } else {
        format!("{} BTC", grouped((satoshis + ONE / 2) / ONE))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(year: i64, month: i64, day: i64, hour: i64) -> i64 {
        days(year, month, day) * DAY + hour * HOUR
    }

    fn block(height: u32, time: i64, txs: u32, out: u64) -> Block {
        Block {
            height,
            time: u32::try_from(time).unwrap(),
            gap: 0,
            txs,
            out,
        }
    }

    #[test]
    fn the_zoom_picks_the_finest_period_that_is_wide_enough() {
        let level = |days: f64| Level::of(days * 86_400.0, 1280.0, 100_000);
        assert_eq!(level(730.0), Some(Level::Month));
        assert_eq!(level(200.0), Some(Level::Week));
        assert_eq!(level(30.0), Some(Level::Day));
        assert_eq!(level(1.0), Some(Level::Hour));
        // Nothing fits in so long a time.
        assert_eq!(level(10_000.0), Some(Level::Month));
    }

    #[test]
    fn single_dots_need_a_short_and_quiet_view() {
        assert_eq!(Level::of(DOTS_SPAN, 1280.0, MOST_DOTS), None);
        assert_eq!(
            Level::of(DOTS_SPAN, 1280.0, MOST_DOTS + 1),
            Some(Level::Hour)
        );
        assert_eq!(Level::of(DOTS_SPAN + 1.0, 1280.0, 1), Some(Level::Hour));
    }

    #[test]
    fn periods_follow_the_utc_calendar() {
        // A Sunday.
        let time = at(2010, 11, 21, 14) + 59;
        assert_eq!(
            Level::Month.period(time),
            (at(2010, 11, 1, 0), at(2010, 12, 1, 0))
        );
        assert_eq!(
            Level::Week.period(time),
            (at(2010, 11, 15, 0), at(2010, 11, 22, 0))
        );
        assert_eq!(
            Level::Day.period(time),
            (at(2010, 11, 21, 0), at(2010, 11, 22, 0))
        );
        assert_eq!(
            Level::Hour.period(time),
            (at(2010, 11, 21, 14), at(2010, 11, 21, 15))
        );
    }

    #[test]
    fn periods_are_named() {
        let title = |level: Level| level.title(level.period(at(2010, 11, 21, 14)).0);
        assert_eq!(title(Level::Month), "November 2010");
        assert_eq!(title(Level::Week), "Week of 15 Nov 2010");
        assert_eq!(title(Level::Day), "21 Nov 2010");
        assert_eq!(title(Level::Hour), "21 Nov 2010, 14:00");
    }

    #[test]
    fn blocks_are_summed_by_period() {
        let mut folds = Folds::default();
        folds.add(&block(0, at(2010, 10, 31, 23), 1, 50));
        folds.add(&block(1, at(2010, 11, 1, 0), 3, 70));
        folds.add(&block(2, at(2010, 11, 1, 5), 4, 30));

        let months = folds.between(Level::Month, 0.0, f64::MAX);
        assert_eq!(months.len(), 2);
        let november = months[1];
        assert_eq!((november.txs, november.out), (7, 100));
        assert_eq!((november.first, november.last), (1, 2));
        assert_eq!(folds.most(Level::Month), 7);
        assert_eq!(folds.most(Level::Hour), 4);
        #[allow(clippy::cast_precision_loss)]
        let from = at(2010, 11, 1, 1) as f64;
        assert_eq!(folds.between(Level::Hour, from, f64::MAX).len(), 1);

        folds.clear();
        assert_eq!(folds.between(Level::Month, 0.0, f64::MAX), []);
        assert_eq!(folds.most(Level::Month), 0);
    }

    #[test]
    fn counts_and_amounts_are_written_short() {
        assert_eq!(grouped(63_423), "63,423");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(grouped(100), "100");
        assert_eq!(short(357), "357");
        assert_eq!(short(2_600), "2.6k");
        assert_eq!(short(9_970), "10k");
        assert_eq!(short(63_423), "63k");
        assert_eq!(btc(5_000_000_000), "50.00 BTC");
        assert_eq!(btc(123_456_700_000_000), "1,234,567 BTC");
    }
}
