//! The rows of the addresses mode: which addresses of a scope get one, from
//! the addresses and amounts of its transactions.

use std::cmp::Reverse;
use std::collections::HashMap;

use crate::coins::At;

/// The addresses of one transaction, as its `links` row has them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    pub at: At,
    /// The id of each address it spends from, and the satoshis spent.
    pub inputs: Vec<(u32, u64)>,
    /// The id of each address it pays, and the satoshis paid.
    pub outputs: Vec<(u32, u64)>,
}

/// An address and what it moved within the scope, in satoshis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    /// Its id in the index.
    pub id: u32,
    pub spent: u64,
    pub got: u64,
}

impl Row {
    fn still(id: u32) -> Self {
        Self {
            id,
            spent: 0,
            got: 0,
        }
    }

    fn moved(self) -> u64 {
        self.spent.saturating_add(self.got)
    }
}

/// The rows of a scope with these `flows`, one for each of its addresses.
///
/// The `kept` addresses (the pinned and searched ones) come first, in their
/// order and each once, also if the scope does not have them. The others
/// follow: those that moved most, spent and got together, lead, and of equal
/// ones the lower id.
#[must_use]
pub fn rows(flows: &[Flow], kept: &[u32]) -> Vec<Row> {
    let mut scope = HashMap::new();
    for flow in flows {
        for &(id, amount) in &flow.inputs {
            let row = scope.entry(id).or_insert_with(|| Row::still(id));
            row.spent = row.spent.saturating_add(amount);
        }
        for &(id, amount) in &flow.outputs {
            let row = scope.entry(id).or_insert_with(|| Row::still(id));
            row.got = row.got.saturating_add(amount);
        }
    }

    let mut shown: Vec<Row> = Vec::new();
    for &id in kept {
        if shown.iter().all(|row| row.id != id) {
            shown.push(scope.remove(&id).unwrap_or_else(|| Row::still(id)));
        }
    }

    let mut others: Vec<Row> = scope.into_values().collect();
    others.sort_unstable_by_key(|row| (Reverse(row.moved()), row.id));
    shown.append(&mut others);

    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow(inputs: &[(u32, u64)], outputs: &[(u32, u64)]) -> Flow {
        Flow {
            at: (0, 0),
            inputs: inputs.to_vec(),
            outputs: outputs.to_vec(),
        }
    }

    fn row(id: u32, spent: u64, got: u64) -> Row {
        Row { id, spent, got }
    }

    /// Address 1 moves 90, addresses 2 and 3 move 40 each, address 4 moves 5.
    fn scope() -> Vec<Flow> {
        vec![
            flow(&[], &[(1, 50), (3, 40)]),
            // Address 1 pays itself back the change.
            flow(&[(1, 30)], &[(2, 20), (1, 10)]),
            flow(&[(2, 20)], &[(4, 5)]),
        ]
    }

    #[test]
    fn those_that_moved_most_come_first() {
        assert_eq!(
            rows(&scope(), &[]),
            [row(1, 30, 60), row(2, 20, 20), row(3, 0, 40), row(4, 0, 5)]
        );
    }

    #[test]
    fn kept_addresses_lead_in_their_order_and_each_once() {
        assert_eq!(
            rows(&scope(), &[4, 9, 4]),
            [
                row(4, 0, 5),
                row(9, 0, 0),
                row(1, 30, 60),
                row(2, 20, 20),
                row(3, 0, 40),
            ]
        );
    }

    #[test]
    fn a_sum_stops_at_the_most_it_can_say() {
        let flows = [
            flow(&[(1, u64::MAX)], &[]),
            flow(&[(1, 1)], &[(1, u64::MAX)]),
        ];

        assert_eq!(rows(&flows, &[]), [row(1, u64::MAX, u64::MAX)]);
    }

    #[test]
    fn a_scope_without_transactions_has_only_the_kept_rows() {
        assert_eq!(rows(&[], &[]), []);
        assert_eq!(rows(&[], &[7]), [row(7, 0, 0)]);
    }
}
