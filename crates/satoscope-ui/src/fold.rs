//! Zoomed out, the transactions of a period fold into one ring: which period
//! the zoom asks for, the sums of each period, and what a ring is called. No
//! screen is needed, so all of it is tested.

use std::collections::HashMap;

use crate::axis::{civil, date, days, month_days};
use crate::load::Block;
use crate::saved::{Cursor, Writer};

const HOUR: i64 = 3_600;
const DAY: i64 = 24 * HOUR;

/// The least a period is wide on screen, in points, to be the one shown.
const LEAST_WIDTH: f64 = 24.0;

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
    /// hold `count` transactions, or `None` to show them one by one: as dots,
    /// of which the machine shows `most`.
    #[must_use]
    pub fn of(span: f64, width: f64, count: usize, most: usize) -> Option<Self> {
        let day = Self::Day.nominal() / span * width;
        // A column of the widest view of dots is a day.
        if day >= LEAST_WIDTH && count <= most {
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

/// What the transactions of one period spend of the coins of an earlier one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    /// When the period the coins were made in starts, in Unix seconds.
    pub from: i64,
    /// When the period they were spent in starts.
    pub to: i64,
    /// Their value, in satoshis.
    pub amount: u64,
}

/// What a [`Link`] takes.
pub const LINK_BYTES: u64 = (size_of::<Link>() + size_of::<u32>()) as u64;

/// The links of one level.
#[derive(Debug, Default)]
struct Links {
    /// In order of `to`.
    all: Vec<Link>,
    /// For each period, the places in `all` of the links out of it.
    out: Vec<Vec<u32>>,
    /// The place in `all` of each link into the newest period, by the period
    /// it comes from.
    newest: HashMap<usize, usize>,
    most: u64,
}

impl Links {
    /// The links `all` between the periods `folds`, with where to find them.
    fn of(all: Vec<Link>, most: u64, folds: &[Fold]) -> Option<Self> {
        let mut out: Vec<Vec<u32>> = Vec::new();
        let mut newest = HashMap::new();
        let last = folds.last().map(|fold| fold.start);
        for (at, link) in all.iter().enumerate() {
            let from = folds
                .binary_search_by_key(&link.from, |fold| fold.start)
                .ok()?;
            if out.len() <= from {
                out.resize_with(from + 1, Vec::new);
            }
            out[from].push(u32::try_from(at).ok()?);
            if Some(link.to) == last {
                newest.insert(from, at);
            }
        }

        Some(Self {
            all,
            out,
            newest,
            most,
        })
    }

    /// Drops the `count` oldest links.
    fn drop_oldest(&mut self, count: usize) {
        // Nothing holds so many links.
        let cut = u32::try_from(count).unwrap_or(u32::MAX);
        self.all.drain(..count);
        self.all.shrink_to(self.all.len() * 2);
        for places in &mut self.out {
            places.retain_mut(|place| {
                let kept = *place >= cut;
                *place = place.saturating_sub(cut);
                kept
            });
            places.shrink_to(places.len() * 2);
        }
        self.newest.retain(|_, place| {
            let kept = *place >= count;
            *place = place.saturating_sub(count);
            kept
        });
    }
}

/// The periods of every level, built block by block as the map loads.
#[derive(Debug, Default)]
pub struct Folds {
    levels: [Vec<Fold>; 4],
    most: [u64; 4],
    links: [Links; 4],
    /// Hour or day links into periods before this were dropped.
    dropped: Option<i64>,
}

impl Folds {
    /// Puts them in a saved copy.
    pub(crate) fn write(&self, out: &mut Writer) {
        for level in 0..self.levels.len() {
            out.count(self.levels[level].len());
            for fold in &self.levels[level] {
                out.i64(fold.start);
                out.i64(fold.end);
                out.u64(fold.txs);
                out.u64(fold.out);
                out.u32(fold.first);
                out.u32(fold.last);
            }
            out.u64(self.most[level]);
            let links = &self.links[level];
            out.u64(links.most);
            out.count(links.all.len());
            for link in &links.all {
                out.i64(link.from);
                out.i64(link.to);
                out.u64(link.amount);
            }
        }
        out.count(usize::from(self.dropped.is_some()));
        if let Some(before) = self.dropped {
            out.i64(before);
        }
    }

    /// Takes them from a saved copy: `None` if it does not hold together.
    pub(crate) fn read(cursor: &mut Cursor<'_>) -> Option<Self> {
        let mut folds = Self::default();
        for level in 0..folds.levels.len() {
            folds.levels[level] = cursor.list(|cursor| {
                Some(Fold {
                    start: cursor.i64()?,
                    end: cursor.i64()?,
                    txs: cursor.u64()?,
                    out: cursor.u64()?,
                    first: cursor.u32()?,
                    last: cursor.u32()?,
                })
            })?;
            folds.most[level] = cursor.u64()?;
            let most = cursor.u64()?;
            let all = cursor.list(|cursor| {
                Some(Link {
                    from: cursor.i64()?,
                    to: cursor.i64()?,
                    amount: cursor.u64()?,
                })
            })?;
            folds.links[level] = Links::of(all, most, &folds.levels[level])?;
        }
        folds.dropped = match cursor.u64()? {
            0 => None,
            _ => Some(cursor.i64()?),
        };

        Some(folds)
    }

    /// Adds the block that follows those added before.
    pub fn add(&mut self, block: &Block) {
        let time = i64::from(block.time);
        for level in Level::ALL {
            let folds = &mut self.levels[level as usize];
            if folds.last().is_none_or(|fold| time >= fold.end) {
                self.links[level as usize].newest.clear();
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

    /// Adds a coin that a transaction of the block added last spends, made
    /// by a transaction of a block of `made`.
    pub(crate) fn spend(&mut self, made: u32, amount: u64) {
        for level in 0..self.levels.len() {
            let folds = &self.levels[level];
            let from = folds.partition_point(|fold| fold.end <= i64::from(made));
            let Some(to) = folds.len().checked_sub(1) else {
                return;
            };
            // Within one period there is no line to draw.
            if from >= to {
                continue;
            }
            let (from_start, to_start) = (folds[from].start, folds[to].start);
            let links = &mut self.links[level];
            let at = *links.newest.entry(from).or_insert_with(|| {
                let at = links.all.len();
                if links.out.len() <= from {
                    links.out.resize_with(from + 1, Vec::new);
                }
                // Far more links than that do not fit in memory.
                links.out[from].push(u32::try_from(at).unwrap_or(u32::MAX));
                links.all.push(Link {
                    from: from_start,
                    to: to_start,
                    amount: 0,
                });

                at
            });
            let link = &mut links.all[at];
            link.amount = link.amount.saturating_add(amount);
            links.most = links.most.max(link.amount);
        }
    }

    /// The links out of the period of `level` that starts at `start`, the
    /// nearest first.
    pub fn links_from(&self, level: Level, start: i64) -> impl Iterator<Item = Link> + '_ {
        let folds = &self.levels[level as usize];
        let links = &self.links[level as usize];
        let out = folds
            .binary_search_by_key(&start, |fold| fold.start)
            .ok()
            .and_then(|from| links.out.get(from));

        out.into_iter().flatten().map(|&at| links.all[at as usize])
    }

    /// The links into the period of `level` that starts at `start`.
    pub fn links_to(&self, level: Level, start: i64) -> impl Iterator<Item = Link> + '_ {
        let all = &self.links[level as usize].all;
        let first = all.partition_point(|link| link.to < start);

        all[first..]
            .iter()
            .copied()
            .take_while(move |link| link.to == start)
    }

    /// The value of the biggest link of `level`, on the whole map.
    #[must_use]
    pub fn most_link(&self, level: Level) -> u64 {
        self.links[level as usize].most
    }

    /// How many links there are, on all levels.
    #[must_use]
    pub fn links(&self) -> usize {
        self.links.iter().map(|links| links.all.len()).sum()
    }

    /// Drops the oldest links of hours, and then of days, until the links
    /// take `room` bytes at most. Months and weeks are few and stay.
    pub(crate) fn trim(&mut self, room: u64) {
        for level in [Level::Hour, Level::Day] {
            while self.links() as u64 * LINK_BYTES > room {
                let links = &mut self.links[level as usize];
                if links.all.is_empty() {
                    break;
                }
                // Half at a time, so that it is not done at every block.
                let count = links.all.len().div_ceil(2);
                let last = links.all[count - 1].to;
                links.drop_oldest(count);
                let before = level.period(last).1;
                self.dropped = self.dropped.max(Some(before));
            }
        }
    }

    /// The time before which arcs of hours or days are missing, as they did
    /// not fit, if any are.
    #[must_use]
    pub fn dropped_before(&self) -> Option<i64> {
        self.dropped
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
            clock: u32::try_from(time).unwrap(),
            gap: 0,
            txs,
            out,
            coins: Vec::new(),
        }
    }

    #[test]
    fn the_zoom_picks_the_finest_period_that_is_wide_enough() {
        let level = |days: f64| Level::of(days * 86_400.0, 1280.0, 100_000, 5_000);
        assert_eq!(level(730.0), Some(Level::Month));
        assert_eq!(level(200.0), Some(Level::Week));
        assert_eq!(level(30.0), Some(Level::Day));
        assert_eq!(level(1.0), Some(Level::Hour));
        // Nothing fits in so long a time.
        assert_eq!(level(10_000.0), Some(Level::Month));
    }

    #[test]
    fn single_dots_need_a_short_view_that_the_machine_can_show() {
        // As long as a day is wide enough to be a column.
        let most = 86_400.0 * 1280.0 / LEAST_WIDTH;
        assert_eq!(Level::of(most, 1280.0, 5_000, 5_000), None);
        assert_eq!(Level::of(most, 1280.0, 5_001, 5_000), Some(Level::Day));
        assert_eq!(Level::of(most * 2.0, 1280.0, 1, 5_000), Some(Level::Week));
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
    fn coins_link_the_periods_they_cross() {
        let mut folds = Folds::default();
        let (october, november, december) =
            (at(2010, 10, 1, 0), at(2010, 11, 1, 0), at(2010, 12, 1, 0));
        let time = |time: i64| u32::try_from(time).unwrap();
        folds.add(&block(0, october, 1, 0));
        folds.add(&block(1, november, 1, 0));
        folds.spend(time(october), 5);
        folds.add(&block(2, november + HOUR, 1, 0));
        folds.spend(time(october), 7);
        folds.spend(time(november), 100);
        folds.add(&block(3, december, 1, 0));
        folds.spend(time(october), 1);
        folds.spend(time(november), 2);

        let link = |from, to, amount| Link { from, to, amount };
        let out: Vec<_> = folds.links_from(Level::Month, october).collect();
        assert_eq!(
            out,
            [link(october, november, 12), link(october, december, 1)]
        );
        let into: Vec<_> = folds.links_to(Level::Month, december).collect();
        assert_eq!(
            into,
            [link(october, december, 1), link(november, december, 2)]
        );
        assert_eq!(folds.most_link(Level::Month), 12);
        // By the hour, the two blocks of November are apart.
        assert_eq!(folds.most_link(Level::Hour), 100);
        assert_eq!(folds.links_from(Level::Month, october + 1).count(), 0);
        assert_eq!(folds.links_to(Level::Month, october).count(), 0);

        folds.clear();
        assert_eq!((folds.links(), folds.most_link(Level::Month)), (0, 0));
    }

    #[test]
    fn the_oldest_hour_arcs_are_dropped_when_they_do_not_fit() {
        let mut folds = Folds::default();
        let start = at(2010, 11, 1, 0);
        let time = |hour: u32| u32::try_from(start).unwrap() + hour * 3_600;
        for hour in 0..9 {
            folds.add(&block(hour, i64::from(time(hour)), 1, 0));
            if hour > 0 {
                folds.spend(time(hour - 1), u64::from(hour));
            }
        }
        assert_eq!((folds.links(), folds.dropped_before()), (8, None));

        // Room for four of the eight.
        folds.trim(4 * LINK_BYTES);

        assert_eq!(folds.links(), 4);
        assert_eq!(folds.dropped_before(), Some(i64::from(time(5))));
        let out = |hour| folds.links_from(Level::Hour, i64::from(time(hour))).count();
        assert_eq!((out(3), out(4), out(7)), (0, 1, 1));
        assert_eq!(folds.links_to(Level::Hour, i64::from(time(8))).count(), 1);
        // Later ones still come in.
        folds.spend(time(2), 100);
        assert_eq!(folds.links_to(Level::Hour, i64::from(time(8))).count(), 2);
        assert_eq!(folds.links_from(Level::Hour, i64::from(time(2))).count(), 1);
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
