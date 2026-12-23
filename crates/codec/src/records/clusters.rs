//! Cluster records: which addresses were spent together, so likely share
//! an owner.
//!
//! The rows of one grouping carry a generation byte first, so a new
//! grouping can be written beside the old one, which stays readable until
//! the state in `metadata` names the new generation.

use crate::error::CodecError;
use crate::primitives::{AddrId, Height};
use crate::records::rollups::Day;
use crate::traits::{Decode, Encode};

/// A group of addresses, named by its smallest `addr_id`. A separate type
/// from [`AddrId`], so the two cannot be mixed up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClusterId(pub u32);

/// The key of an `addr_clusters` row, whose value is the [`ClusterId`] as a
/// u32. Only addresses in a group of two or more have one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddrClusterKey {
    /// The grouping it belongs to.
    pub generation: u8,
    /// The address.
    pub addr_id: AddrId,
}

/// The key of a `cluster_members` row, whose value is empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterMemberKey {
    /// The grouping it belongs to.
    pub generation: u8,
    /// The group.
    pub cluster: ClusterId,
    /// One of its addresses.
    pub addr_id: AddrId,
}

/// The key of a `cluster_day_rollups` row, whose value is a
/// [`DayRollupValue`](crate::records::rollups::DayRollupValue). Only groups
/// of two or more have rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClusterDayKey {
    /// The grouping it belongs to.
    pub generation: u8,
    /// The day.
    pub day: Day,
    /// The group.
    pub cluster: ClusterId,
}

/// Which grouping is current, the `clusters_state` value in `metadata`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClustersState {
    /// The generation of its rows.
    pub generation: u8,
    /// The last block whose transactions it groups.
    pub through: Height,
    /// The version of the filter that kept transactions from grouping
    /// their inputs, 0 for none.
    pub filter: u32,
    /// The least number of input addresses, and of outputs of one value,
    /// that made a transaction a likely `CoinJoin` (#22).
    pub coinjoin_min: u32,
    /// The last day its rollups count, for groups and lone addresses
    /// alike, `None` if no day is counted yet.
    pub covered: Option<Day>,
}

fn word(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_be_bytes(word)
}

fn check(bytes: &[u8], expected: usize) -> Result<(), CodecError> {
    if bytes.len() == expected {
        Ok(())
    } else {
        Err(CodecError::InvalidLength {
            expected,
            actual: bytes.len(),
        })
    }
}

impl Encode for ClusterId {
    type Bytes = [u8; 4];

    fn encode(&self) -> Self::Bytes {
        self.0.to_be_bytes()
    }
}

impl Decode for ClusterId {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        check(bytes, 4)?;
        Ok(Self(word(bytes, 0)))
    }
}

impl Encode for AddrClusterKey {
    type Bytes = [u8; 5];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 5];
        bytes[0] = self.generation;
        bytes[1..].copy_from_slice(&self.addr_id.0.to_be_bytes());
        bytes
    }
}

impl Decode for AddrClusterKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        check(bytes, 5)?;
        Ok(Self {
            generation: bytes[0],
            addr_id: AddrId(word(bytes, 1)),
        })
    }
}

impl Encode for ClusterMemberKey {
    type Bytes = [u8; 9];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 9];
        bytes[0] = self.generation;
        bytes[1..5].copy_from_slice(&self.cluster.0.to_be_bytes());
        bytes[5..].copy_from_slice(&self.addr_id.0.to_be_bytes());
        bytes
    }
}

impl Decode for ClusterMemberKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        check(bytes, 9)?;
        Ok(Self {
            generation: bytes[0],
            cluster: ClusterId(word(bytes, 1)),
            addr_id: AddrId(word(bytes, 5)),
        })
    }
}

impl Encode for ClusterDayKey {
    type Bytes = [u8; 9];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 9];
        bytes[0] = self.generation;
        bytes[1..5].copy_from_slice(&self.day.0.to_be_bytes());
        bytes[5..].copy_from_slice(&self.cluster.0.to_be_bytes());
        bytes
    }
}

impl Decode for ClusterDayKey {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        check(bytes, 9)?;
        Ok(Self {
            generation: bytes[0],
            day: Day(word(bytes, 1)),
            cluster: ClusterId(word(bytes, 5)),
        })
    }
}

/// `covered` stored when there is none.
const NO_DAY: u32 = u32::MAX;

/// Bytes of the state before the `CoinJoin` limit was stored with it.
pub const CLUSTERS_STATE_BEFORE_22: usize = 13;

impl Encode for ClustersState {
    type Bytes = [u8; 17];

    fn encode(&self) -> Self::Bytes {
        let mut bytes = [0; 17];
        bytes[0] = self.generation;
        bytes[1..5].copy_from_slice(&self.through.0.to_be_bytes());
        bytes[5..9].copy_from_slice(&self.filter.to_be_bytes());
        let covered = self.covered.map_or(NO_DAY, |day| day.0);
        bytes[9..13].copy_from_slice(&covered.to_be_bytes());
        bytes[13..].copy_from_slice(&self.coinjoin_min.to_be_bytes());
        bytes
    }
}

impl Decode for ClustersState {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        check(bytes, 17)?;
        let covered = word(bytes, 9);
        Ok(Self {
            generation: bytes[0],
            through: Height(word(bytes, 1)),
            filter: word(bytes, 5),
            coinjoin_min: word(bytes, 13),
            covered: (covered != NO_DAY).then_some(Day(covered)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_sort_by_generation_first() {
        let key = AddrClusterKey {
            generation: 1,
            addr_id: AddrId(7),
        };
        assert_eq!(AddrClusterKey::decode(&key.encode()), Ok(key));
        let member = ClusterMemberKey {
            generation: 0,
            cluster: ClusterId(3),
            addr_id: AddrId(9),
        };
        assert_eq!(ClusterMemberKey::decode(&member.encode()), Ok(member));
        let later = ClusterMemberKey {
            generation: 1,
            cluster: ClusterId(0),
            addr_id: AddrId(0),
        };
        assert!(member.encode() < later.encode());
        let state = ClustersState {
            generation: 1,
            through: Height(99_899),
            filter: 0,
            coinjoin_min: 3,
            covered: Some(Day(14_975)),
        };
        assert_eq!(ClustersState::decode(&state.encode()), Ok(state));
        let none = ClustersState {
            covered: None,
            ..state
        };
        assert_eq!(ClustersState::decode(&none.encode()), Ok(none));
        let day = ClusterDayKey {
            generation: 1,
            day: Day(14_000),
            cluster: ClusterId(8),
        };
        assert_eq!(ClusterDayKey::decode(&day.encode()), Ok(day));
        assert_eq!(ClusterId::decode(&ClusterId(5).encode()), Ok(ClusterId(5)));
        assert!(AddrClusterKey::decode(&[0; 4]).is_err());
        assert!(
            ClustersState::decode(&[0; 9]).is_err(),
            "the state before #29"
        );
        assert!(
            ClustersState::decode(&[0; CLUSTERS_STATE_BEFORE_22]).is_err(),
            "the state before #22"
        );
    }
}
