//! Day rollup records: per address and day, the number of transactions it
//! was an input of and an output of.
//!
//! A block's day is the UTC day of its header time, never earlier than the
//! day of the block before it, since block times can go back a little.

use std::collections::BTreeMap;

use crate::error::CodecError;
use crate::primitives::{AddrId, Height};
use crate::records::clusters::ClusterId;
use crate::records::links::{LinksKey, LinksValue};
use crate::traits::{Decode, Encode};

/// What rollups can be counted for: an address or a cluster. Each has its
/// own table, and the two types cannot be mixed up.
pub trait RollupId: Copy + Ord {
    /// The id as stored, 4 bytes big endian.
    fn raw(self) -> u32;
}

impl RollupId for AddrId {
    fn raw(self) -> u32 {
        self.0
    }
}

impl RollupId for ClusterId {
    fn raw(self) -> u32 {
        self.0
    }
}

/// Counts one transaction into `counts`: once for each id among its
/// inputs, and once for each among its outputs, however many of its
/// addresses `id_of` maps to that id. A coinbase has no input of its own:
/// the input of one that repeats an earlier coinbase is the coin it made
/// unspendable, not a spend. `ids` is scratch space, kept by the caller
/// so that it is not allocated for each transaction.
///
/// # Errors
///
/// Returns the id whose count does not fit in a u32.
pub fn count_tx<Id: RollupId>(
    counts: &mut BTreeMap<Id, DayRollupValue>,
    ids: &mut Vec<Id>,
    key: &LinksKey,
    value: &LinksValue,
    mut id_of: impl FnMut(AddrId) -> Id,
) -> Result<(), Id> {
    let inputs: &[_] = if key.tx_index.0 == 0 {
        &[]
    } else {
        &value.inputs
    };
    for (side, entries) in [(true, inputs), (false, &value.outputs[..])] {
        ids.clear();
        ids.extend(entries.iter().map(|entry| id_of(entry.addr_id)));
        ids.sort_unstable();
        ids.dedup();
        for &id in ids.iter() {
            let value = counts.entry(id).or_default();
            let count = if side {
                &mut value.as_input
            } else {
                &mut value.as_output
            };
            *count = count.checked_add(1).ok_or(id)?;
        }
    }

    Ok(())
}

const SECONDS_PER_DAY: u32 = 86_400;

/// A UTC day, counted from 1970-01-01.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Day(pub u32);

impl Day {
    /// The day of a block with `header_time`, given the day of the block
    /// before it, if any.
    #[must_use]
    pub fn of_block(previous: Option<Day>, header_time: u32) -> Day {
        let own = Day(header_time / SECONDS_PER_DAY);

        previous.map_or(own, |previous| previous.max(own))
    }
}

/// A size of time bucket. A bucket is named by its first day, so every
/// level keys its buckets like the days, `(day, id)`.
///
/// Weeks start on Monday. Months and years follow the Gregorian calendar,
/// in UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// One day.
    Day,
    /// Monday to Sunday.
    Week,
    /// A calendar month.
    Month,
    /// A calendar year.
    Year,
}

impl Level {
    /// The first day of the bucket that holds `day`. A week that began
    /// before 1970-01-01 starts on day 0.
    #[must_use]
    pub fn start(self, day: Day) -> Day {
        let day = i64::from(day.0);
        let start = match self {
            Level::Day => day,
            // Day 0, 1970-01-01, was a Thursday.
            Level::Week => day - (day + 3).rem_euclid(7),
            Level::Month => {
                let (year, month, _) = civil_from_days(day);
                days_from_civil(year, month, 1)
            }
            Level::Year => days_from_civil(civil_from_days(day).0, 1, 1),
        };

        Day(clamp(start))
    }

    /// The first day of the bucket after the one that holds `day`.
    #[must_use]
    pub fn next(self, day: Day) -> Day {
        let day = i64::from(day.0);
        let next = match self {
            Level::Day => day + 1,
            Level::Week => day - (day + 3).rem_euclid(7) + 7,
            Level::Month => {
                let (year, month, _) = civil_from_days(day);
                if month == 12 {
                    days_from_civil(year + 1, 1, 1)
                } else {
                    days_from_civil(year, month + 1, 1)
                }
            }
            Level::Year => days_from_civil(civil_from_days(day).0 + 1, 1, 1),
        };

        Day(clamp(next))
    }
}

fn clamp(day: i64) -> u32 {
    u32::try_from(day.max(0)).unwrap_or(u32::MAX)
}

/// Days from 1970-01-01 to a Gregorian date, from Howard Hinnant's
/// `days_from_civil`.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_from_march = (month + 9) % 12;
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146_097 + day_of_era - 719_468
}

/// The Gregorian date of a day counted from 1970-01-01, as (year, month,
/// day), from Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    (year, month, day)
}

/// Whether the bucket of `level` that holds `day` has all its days in the
/// rollups. `mark` is how far they go, and `horizon` the day of the block
/// after the mark, which ended its day: no day before it can get a row.
#[must_use]
pub fn bucket_is_complete(
    level: Level,
    day: Day,
    mark: Option<RollupMark>,
    horizon: Option<Day>,
) -> bool {
    let Some(mark) = mark else {
        return false;
    };
    let last = Day(level.next(day).0 - 1);

    last <= mark.day || horizon.is_some_and(|horizon| last < horizon)
}

/// Adds up rows of the same id, and returns them sorted by id.
///
/// # Errors
///
/// Returns the id whose count does not fit in a u32.
pub fn sum_by_id<Id: Ord + Copy>(
    rows: impl IntoIterator<Item = (Id, DayRollupValue)>,
) -> Result<Vec<(Id, DayRollupValue)>, Id> {
    let mut sums: std::collections::BTreeMap<Id, DayRollupValue> =
        std::collections::BTreeMap::new();

    for (id, value) in rows {
        let sum = sums.entry(id).or_default();
        sum.as_input = sum.as_input.checked_add(value.as_input).ok_or(id)?;
        sum.as_output = sum.as_output.checked_add(value.as_output).ok_or(id)?;
    }

    Ok(sums.into_iter().collect())
}

/// An address on a day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct DayRollupKey {
    /// The day.
    pub day: Day,

    /// The address.
    pub addr_id: AddrId,
}

/// What an address did on a day.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DayRollupValue {
    /// Transactions with the address among their inputs.
    pub as_input: u32,

    /// Transactions with the address among their outputs.
    pub as_output: u32,
}

/// How far the rollups go: the last day written, and the last block of
/// that day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RollupMark {
    /// The last day written.
    pub day: Day,

    /// Its last block.
    pub height: Height,
}

fn pair(bytes: &[u8]) -> Result<(u32, u32), CodecError> {
    if bytes.len() != 8 {
        return Err(CodecError::InvalidLength {
            expected: 8,
            actual: bytes.len(),
        });
    }

    Ok((
        u32::from_be_bytes(bytes[..4].try_into().unwrap()),
        u32::from_be_bytes(bytes[4..].try_into().unwrap()),
    ))
}

fn encode_pair(a: u32, b: u32) -> [u8; 8] {
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&a.to_be_bytes());
    bytes[4..].copy_from_slice(&b.to_be_bytes());
    bytes
}

impl Encode for DayRollupKey {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        encode_pair(self.day.0, self.addr_id.0)
    }
}

impl Decode for DayRollupKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let (day, addr_id) = pair(bytes)?;

        Ok(Self {
            day: Day(day),
            addr_id: AddrId(addr_id),
        })
    }
}

impl Encode for DayRollupValue {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        encode_pair(self.as_input, self.as_output)
    }
}

impl Decode for DayRollupValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let (as_input, as_output) = pair(bytes)?;

        Ok(Self {
            as_input,
            as_output,
        })
    }
}

impl Encode for RollupMark {
    type Bytes = [u8; 8];

    fn encode(&self) -> Self::Bytes {
        encode_pair(self.day.0, self.height.0)
    }
}

impl Decode for RollupMark {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let (day, height) = pair(bytes)?;

        Ok(Self {
            day: Day(day),
            height: Height(height),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(year: i64, month: i64, day: i64) -> Day {
        Day(u32::try_from(days_from_civil(year, month, day)).unwrap())
    }

    #[test]
    fn the_calendar_matches_known_dates() {
        assert_eq!(date(1970, 1, 1), Day(0));
        assert_eq!(date(2009, 1, 3), Day(14_247));
        assert_eq!(date(2000, 3, 1).0, 11_017);
        // The start of each year from 2009 to 2030.
        let mut day = 14_245;
        for year in 2009..=2030 {
            assert_eq!(date(year, 1, 1), Day(day), "{year}");
            let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            day += if leap { 366 } else { 365 };
        }
        // Every month length, 2012 and 2100 in February.
        for (year, lengths) in [
            (2011, [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]),
            (2012, [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]),
            (2100, [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]),
        ] {
            for (month, length) in (1..).zip(lengths) {
                let first = date(year, month, 1);
                assert_eq!(
                    Level::Month.next(first).0 - first.0,
                    length,
                    "{year}-{month}"
                );
                assert_eq!(civil_from_days(i64::from(first.0)), (year, month, 1));
            }
        }
        assert_eq!(
            civil_from_days(i64::from(date(2012, 2, 29).0)),
            (2012, 2, 29)
        );
    }

    #[test]
    fn buckets_start_on_monday_the_first_of_the_month_and_of_the_year() {
        let genesis = date(2009, 1, 3);

        assert_eq!(Level::Day.start(genesis), genesis);
        assert_eq!(Level::Week.start(genesis), date(2008, 12, 29));
        assert_eq!(Level::Week.next(genesis), date(2009, 1, 5));
        assert_eq!(Level::Month.start(genesis), date(2009, 1, 1));
        assert_eq!(Level::Month.next(date(2009, 12, 31)), date(2010, 1, 1));
        assert_eq!(Level::Year.start(date(2012, 12, 31)), date(2012, 1, 1));
        assert_eq!(Level::Year.next(date(2012, 2, 29)), date(2013, 1, 1));
        // 1970 began on a Thursday: its first week is clamped to day 0.
        assert_eq!(Level::Week.start(Day(1)), Day(0));
        assert_eq!(Level::Week.next(Day(1)), Day(4));
    }

    #[test]
    fn every_day_is_in_the_bucket_it_names() {
        for level in [Level::Day, Level::Week, Level::Month, Level::Year] {
            for day in (0..30_000).step_by(7).chain(14_240..14_300) {
                let day = Day(day);
                let (start, next) = (level.start(day), level.next(day));
                assert!(start <= day && day < next, "{level:?} {day:?}");
                assert_eq!(level.start(Day(next.0 - 1)), start);
                assert_eq!(level.next(start), next);
            }
        }
    }

    #[test]
    fn a_bucket_is_complete_up_to_the_mark_and_across_the_days_after_it_with_no_block() {
        let mark = Some(RollupMark {
            day: Day(100),
            height: Height(9),
        });

        assert!(!bucket_is_complete(Level::Day, Day(50), None, None));
        assert!(bucket_is_complete(Level::Day, Day(100), mark, None));
        assert!(!bucket_is_complete(Level::Day, Day(101), mark, None));
        // The block after the mark is on day 104: days 101 to 103 have none.
        assert!(bucket_is_complete(
            Level::Day,
            Day(103),
            mark,
            Some(Day(104))
        ));
        assert!(!bucket_is_complete(
            Level::Day,
            Day(104),
            mark,
            Some(Day(104))
        ));
        // Day 100 is a Saturday, so its week ends on day 101.
        assert!(bucket_is_complete(
            Level::Week,
            Day(100),
            mark,
            Some(Day(104))
        ));
        assert!(!bucket_is_complete(
            Level::Week,
            Day(100),
            mark,
            Some(Day(101))
        ));
    }

    #[test]
    fn sums_are_by_id_in_id_order_and_checked() {
        let value = |as_input, as_output| DayRollupValue {
            as_input,
            as_output,
        };

        assert_eq!(
            sum_by_id([(3, value(1, 2)), (1, value(0, 1)), (3, value(4, 0))]),
            Ok(vec![(1, value(0, 1)), (3, value(5, 2))])
        );
        assert_eq!(
            sum_by_id([(7, value(u32::MAX, 0)), (7, value(1, 0))]),
            Err(7)
        );
    }

    #[test]
    fn a_day_starts_at_midnight_utc() {
        // 2009-01-03 18:15:05, the genesis block.
        assert_eq!(Day::of_block(None, 1_231_006_505), Day(14_247));
        assert_eq!(Day::of_block(None, 14_248 * 86_400 - 1), Day(14_247));
        assert_eq!(Day::of_block(None, 14_248 * 86_400), Day(14_248));
    }

    #[test]
    fn a_block_time_going_back_keeps_the_previous_day() {
        let midnight = 14_248 * 86_400;

        assert_eq!(
            Day::of_block(Some(Day(14_248)), midnight - 600),
            Day(14_248)
        );
        assert_eq!(
            Day::of_block(Some(Day(14_248)), midnight + 86_400),
            Day(14_249)
        );
        assert_eq!(Day::of_block(Some(Day(14_247)), midnight), Day(14_248));
    }

    #[test]
    fn records_round_trip_and_keys_sort_by_day_first() {
        let key = |day, addr_id| DayRollupKey {
            day: Day(day),
            addr_id: AddrId(addr_id),
        };
        let value = DayRollupValue {
            as_input: 3,
            as_output: 12,
        };
        let mark = RollupMark {
            day: Day(20_000),
            height: Height(99_999),
        };

        assert_eq!(DayRollupKey::decode(&key(1, 2).encode()), Ok(key(1, 2)));
        assert_eq!(DayRollupValue::decode(&value.encode()), Ok(value));
        assert_eq!(RollupMark::decode(&mark.encode()), Ok(mark));
        assert!(key(1, u32::MAX).encode() < key(2, 0).encode());
        assert!(DayRollupValue::decode(&[0; 7]).is_err());
    }
}
