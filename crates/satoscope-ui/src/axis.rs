//! The labels of the time axis, and dates as text. All times are UTC, in
//! seconds since 1970.

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// One label of the axis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tick {
    /// Where it stands.
    pub time: i64,
    /// What it says: a year, a month, a day or an hour.
    pub label: String,
}

/// How far apart labels are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// Less than a day.
    Seconds(i64),
    /// Days of a month: the 1st and every `n`th after it.
    Days(i64),
    /// Months of a year: January and every `n`th after it.
    Months(i64),
    /// Years that `n` divides.
    Years(i64),
}

const STEPS: [Step; 21] = [
    Step::Seconds(MINUTE),
    Step::Seconds(5 * MINUTE),
    Step::Seconds(10 * MINUTE),
    Step::Seconds(15 * MINUTE),
    Step::Seconds(30 * MINUTE),
    Step::Seconds(HOUR),
    Step::Seconds(2 * HOUR),
    Step::Seconds(3 * HOUR),
    Step::Seconds(6 * HOUR),
    Step::Seconds(12 * HOUR),
    Step::Days(1),
    Step::Days(2),
    Step::Days(5),
    Step::Days(10),
    Step::Months(1),
    Step::Months(3),
    Step::Months(6),
    Step::Years(1),
    Step::Years(2),
    Step::Years(5),
    Step::Years(10),
];

impl Step {
    /// The shortest time there is between two labels this far apart.
    fn least(self) -> i64 {
        match self {
            Step::Seconds(seconds) => seconds,
            Step::Days(days) => days * DAY,
            Step::Months(1) => 28 * DAY,
            Step::Months(months) => months * 30 * DAY,
            Step::Years(years) => years * 365 * DAY,
        }
    }

    /// The labels from `from` through `to`.
    fn times(self, from: i64, to: i64) -> Vec<i64> {
        let mut times = Vec::new();
        match self {
            Step::Seconds(step) => {
                let mut time = from.div_euclid(step) * step;
                while time <= to {
                    times.push(time);
                    time += step;
                }
            }
            Step::Days(step) => {
                for day in from.div_euclid(DAY)..=to.div_euclid(DAY) {
                    let (year, month, date) = civil(day);
                    // None so close to the next 1st that the two would meet.
                    let fits = date == 1 || date + step <= month_days(year, month) + 1;
                    if (date - 1) % step == 0 && fits {
                        times.push(day * DAY);
                    }
                }
            }
            Step::Months(step) => {
                let (mut year, mut month, _) = civil(from.div_euclid(DAY));
                month -= (month - 1) % step;
                loop {
                    let time = days(year, month, 1) * DAY;
                    if time > to {
                        break;
                    }
                    times.push(time);
                    month += step;
                    if month > 12 {
                        month -= 12;
                        year += 1;
                    }
                }
            }
            Step::Years(step) => {
                let (year, _, _) = civil(from.div_euclid(DAY));
                let mut year = year.div_euclid(step) * step;
                while days(year, 1, 1) * DAY <= to {
                    times.push(days(year, 1, 1) * DAY);
                    year += step;
                }
            }
        }
        times.retain(|&time| time >= from && time <= to);
        times
    }

    /// What the label at `time` says. One where something larger begins names
    /// that instead: a year among months, a day among hours.
    fn label(self, time: i64) -> String {
        let day = time.div_euclid(DAY);
        let (year, month, date) = civil(day);
        let name = MONTHS[usize::try_from(month - 1).unwrap_or(0)];
        let seconds = time.rem_euclid(DAY);
        match self {
            Step::Seconds(_) if seconds != 0 => {
                format!("{:02}:{:02}", seconds / HOUR, seconds % HOUR / MINUTE)
            }
            Step::Seconds(_) | Step::Days(_) if (month, date) != (1, 1) => format!("{date} {name}"),
            Step::Months(_) if month != 1 => name.to_owned(),
            _ => year.to_string(),
        }
    }
}

/// The labels for a view `width` pixels wide that starts at `left` and shows
/// `span` seconds, no two nearer than `gap` pixels.
#[must_use]
pub fn ticks(left: f64, span: f64, width: f64, gap: f64) -> Vec<Tick> {
    if !(span > 0.0 && width > 0.0 && gap > 0.0) {
        return Vec::new();
    }
    let least = span / width * gap;
    // Times a camera holds are far inside what a float counts exactly.
    #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
    let (step, from, to) = {
        let step = STEPS
            .into_iter()
            .find(|step| step.least() as f64 >= least)
            .unwrap_or(Step::Years(10));
        (step, left.ceil() as i64, (left + span).floor() as i64)
    };
    step.times(from, to)
        .into_iter()
        .map(|time| Tick {
            time,
            label: step.label(time),
        })
        .collect()
}

/// A time as a date and a clock: `22 May 2010, 18:16 UTC`.
#[must_use]
pub fn date(time: i64) -> String {
    let (year, month, date) = civil(time.div_euclid(DAY));
    let name = MONTHS[usize::try_from(month - 1).unwrap_or(0)];
    let seconds = time.rem_euclid(DAY);
    format!(
        "{date} {name} {year}, {:02}:{:02} UTC",
        seconds / HOUR,
        seconds % HOUR / MINUTE
    )
}

/// The year, month and date of a day counted from 1 January 1970, by Howard
/// Hinnant's `civil_from_days`.
pub(crate) fn civil(day: i64) -> (i64, i64, i64) {
    let day = day + 719_468;
    let era = day.div_euclid(146_097);
    let of_era = day - era * 146_097;
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let shifted = (5 * of_year + 2) / 153;
    let date = of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    (year + era * 400 + i64::from(month <= 2), month, date)
}

/// The day of a date, counted from 1 January 1970.
pub(crate) fn days(year: i64, month: i64, date: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + date - 1;
    era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
}

pub(crate) fn month_days(year: i64, month: i64) -> i64 {
    let next = if month == 12 {
        days(year + 1, 1, 1)
    } else {
        days(year, month + 1, 1)
    };
    next - days(year, month, 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENESIS: i64 = 1_231_006_505;

    #[test]
    fn known_dates_are_written() {
        assert_eq!(date(GENESIS), "3 Jan 2009, 18:15 UTC");
        assert_eq!(date(1_274_486_400), "22 May 2010, 00:00 UTC");
        assert_eq!(date(0), "1 Jan 1970, 00:00 UTC");
        assert_eq!(date(days(2012, 2, 29) * DAY), "29 Feb 2012, 00:00 UTC");
    }

    #[test]
    fn every_day_goes_there_and_back() {
        let mut before = civil(-1);
        for day in 0..days(2101, 1, 1) {
            let (year, month, date) = civil(day);
            assert_eq!(days(year, month, date), day);
            let next = date == before.2 + 1 || (date == 1 && month != before.1);
            assert!(next, "{day}: {before:?} then {year}-{month}-{date}");
            before = (year, month, date);
        }
    }

    fn labels(from: i64, span: i64) -> Vec<String> {
        #[allow(clippy::cast_precision_loss)]
        let ticks = ticks(from as f64, span as f64, 1000.0, 100.0);
        ticks.into_iter().map(|tick| tick.label).collect()
    }

    #[test]
    fn labels_go_from_years_to_minutes() {
        let at = |year, month, date| days(year, month, date) * DAY;
        let years = labels(at(2009, 1, 1), at(2014, 1, 1) - at(2009, 1, 1));
        assert_eq!(years, ["2009", "2010", "2011", "2012", "2013", "2014"]);
        let months = labels(at(2009, 11, 1), 120 * DAY);
        assert_eq!(months, ["Nov", "Dec", "2010", "Feb", "Mar"]);
        assert_eq!(
            labels(at(2010, 2, 26), 8 * DAY),
            [
                "26 Feb", "27 Feb", "28 Feb", "1 Mar", "2 Mar", "3 Mar", "4 Mar", "5 Mar", "6 Mar"
            ]
        );
        let hours = labels(at(2009, 12, 31) + 21 * HOUR, 6 * HOUR);
        assert_eq!(
            hours,
            ["21:00", "22:00", "23:00", "2010", "01:00", "02:00", "03:00"]
        );
        let minutes = labels(at(2010, 3, 5), 5 * MINUTE);
        assert_eq!(
            minutes,
            ["5 Mar", "00:01", "00:02", "00:03", "00:04", "00:05"]
        );
    }

    #[test]
    fn labels_never_crowd_at_any_zoom() {
        let (width, gap) = (1000.0, 80.0);
        let mut span = 60.0;
        while span < 1.0e9 {
            for from in [GENESIS, GENESIS + 27 * DAY, days(2012, 2, 27) * DAY] {
                #[allow(clippy::cast_precision_loss)]
                let ticks = ticks(from as f64, span, width, gap);
                for pair in ticks.windows(2) {
                    #[allow(clippy::cast_precision_loss)]
                    let apart = (pair[1].time - pair[0].time) as f64 / span * width;
                    assert!(apart >= gap - 1e-9, "{span}: {pair:?} {apart}");
                }
                // Room for twelve labels, so some are there once it is wide.
                assert!(
                    span < 600.0 || ticks.len() >= 2,
                    "{span} from {from}: {ticks:?}"
                );
            }
            span *= 1.13;
        }
    }

    #[test]
    fn a_view_with_no_size_has_no_labels() {
        assert_eq!(ticks(0.0, 0.0, 100.0, 10.0), []);
        assert_eq!(ticks(0.0, 100.0, 0.0, 10.0), []);
        assert_eq!(ticks(0.0, f64::NAN, 100.0, 10.0), []);
    }
}
