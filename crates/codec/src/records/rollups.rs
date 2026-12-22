//! Day rollup records: per address and day, the number of transactions it
//! was an input of and an output of.
//!
//! A block's day is the UTC day of its header time, never earlier than the
//! day of the block before it, since block times can go back a little.

use crate::error::CodecError;
use crate::primitives::{AddrId, Height};
use crate::traits::{Decode, Encode};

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
