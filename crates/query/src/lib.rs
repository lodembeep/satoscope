#![deny(missing_docs)]

//! Answers questions about addresses from an index.
//!
//! Everything reads through [`engine::Reader`], which takes no lock and never
//! makes a sync wait. An answer is as of the save the reader is on, and after
//! a reorg it is an error until the reader is refreshed.

pub mod details;
pub mod highlight;
pub mod lifeline;
pub mod report;
pub mod walk;

use bitcoin::Script;
use bitcoin::hashes::{Hash, sha256};
use codec::primitives::{AddrId, Height, TxIndex};
use engine::Reader;
use engine::clusters::{Groups, GroupsError};
use engine::days::BucketError;

/// Why a question has no answer.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    /// The index cannot be read, is damaged, or had a reorg.
    #[error(transparent)]
    Index(#[from] engine::Error),

    /// The address groups cannot be read or are damaged.
    #[error(transparent)]
    Groups(#[from] GroupsError),

    /// The counts of the days cannot be read or are damaged.
    #[error(transparent)]
    Days(#[from] BucketError),

    /// The addresses of the index were not grouped yet.
    #[error("the addresses are not grouped yet")]
    NotGrouped,

    /// The group has too many addresses to read each one's history.
    #[error("the group of address {group} has more than {most} addresses")]
    LargeGroup {
        /// The group.
        group: u32,
        /// The most there may be.
        most: usize,
    },

    /// The index does not agree with itself about a transaction.
    #[error(
        "the index is damaged: transaction {} of block {} does not match the history of its \
         addresses",
        tx_index.0,
        height.0
    )]
    Mismatch {
        /// The block.
        height: Height,
        /// The transaction in it.
        tx_index: TxIndex,
    },

    /// A block could not be fetched.
    #[error("could not fetch block {height}: {error}")]
    Fetch {
        /// The block.
        height: u32,
        /// What went wrong.
        #[source]
        error: Box<dyn std::error::Error + Send + Sync>,
    },
}

/// The id of the address with this scriptPubKey, or `None` if the index never
/// saw it.
///
/// # Errors
///
/// Returns an error if the index cannot be read.
pub fn find(reader: &Reader, script: &Script) -> Result<Option<AddrId>, QueryError> {
    let hash = sha256::Hash::hash(script.as_bytes()).to_byte_array();

    Ok(reader.addr_id(&hash)?)
}

/// The groups of the index.
fn groups(reader: &Reader) -> Result<&Groups, QueryError> {
    let (_, groups) = reader.grouping()?.ok_or(QueryError::NotGrouped)?;

    Ok(groups)
}

/// The addresses of the group that `addr_id` is in, itself alone if it is in
/// none, read as they are asked for.
fn members(
    groups: &Groups,
    addr_id: AddrId,
) -> Result<impl Iterator<Item = Result<AddrId, QueryError>> + '_, QueryError> {
    let mut found = groups.members(groups.group_of(addr_id)?)?.peekable();
    let alone = found.peek().is_none().then_some(Ok(addr_id));

    Ok(alone
        .into_iter()
        .chain(found.map(|member| member.map_err(QueryError::from))))
}
