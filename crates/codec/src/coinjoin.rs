//! Spots likely `CoinJoin`s (#28), whose inputs belong to strangers, so
//! the clusters can leave them out.
//!
//! The rule (#22): a transaction is a likely `CoinJoin` when some output
//! value appears at least N times and it has at least N distinct input
//! addresses. N is a setting, [`DEFAULT_COINJOIN_MIN`] unless another is
//! given, and at least [`LEAST_COINJOIN_MIN`]. An exchange payout can have equal
//! outputs, but it spends few addresses, so the rule looks at both. Coins,
//! not addresses, would make one address spending many coins look like
//! many people.
//!
//! `links` keeps one amount per address and side, so two equal outputs to
//! one address read as one of twice the value. No `CoinJoin` tool pays one
//! address twice, and where it happens the transaction is missed, never
//! skipped wrongly.

/// The least number of outputs of one value, and of input addresses, that
/// makes a transaction a likely `CoinJoin` when no other is given.
pub const DEFAULT_COINJOIN_MIN: u32 = 5;

/// The smallest limit allowed: under 2, every transaction would be one.
pub const LEAST_COINJOIN_MIN: u32 = 2;

/// The version of the rule, for a grouping to record. Raise it with any
/// change to the rule. The limit is stored on its own.
pub const FILTER_VERSION: u32 = 1;

/// Whether a transaction with `inputs` distinct input addresses and
/// outputs of `output_values` satoshis is likely a `CoinJoin`, at a limit
/// of `min` for both.
#[must_use]
pub fn is_likely_coinjoin(inputs: usize, output_values: &[u64], min: u32) -> bool {
    let min = usize::try_from(min).unwrap_or(usize::MAX);
    if inputs < min || output_values.len() < min {
        return false;
    }
    let mut values = output_values.to_vec();
    values.sort_unstable();
    values.chunk_by(|a, b| a == b).any(|run| run.len() >= min)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `count` outputs of `value` satoshis.
    fn equal(count: usize, value: u64) -> Vec<u64> {
        vec![value; count]
    }

    /// `count` outputs of different values, from `from` on.
    fn different(count: u64, from: u64) -> Vec<u64> {
        (0..count).map(|i| from + i * 7_919).collect()
    }

    fn join(parts: &[Vec<u64>]) -> Vec<u64> {
        parts.concat()
    }

    #[test]
    fn known_shapes_are_told_apart() {
        let n = DEFAULT_COINJOIN_MIN as usize;
        // Wasabi 2 rounds pay standard amounts, several copies of each.
        let wasabi_2 = join(&[
            equal(8, 5_000_000),
            equal(6, 2_000_000),
            equal(5, 1_000_000),
            equal(3, 500_000),
            equal(2, 200_000),
            different(10, 70_000),
        ]);
        let cases: Vec<(&str, usize, Vec<u64>, bool)> = vec![
            ("plain payment", 1, vec![150_000], false),
            ("payment with change", 2, vec![150_000, 849_000], false),
            (
                "exchange batch payout, some equal",
                2,
                join(&[equal(6, 1_000_000), different(14, 30_000)]),
                false,
            ),
            ("consolidation", 40, vec![12_345_678], false),
            (
                "many inputs, all outputs different",
                30,
                different(30, 10_000),
                false,
            ),
            ("Whirlpool mix", 5, equal(5, 5_000_000), true),
            (
                "Whirlpool fee and change after",
                5,
                join(&[equal(5, 1_000_000), vec![17]]),
                true,
            ),
            (
                "Wasabi 1 round",
                60,
                join(&[equal(50, 10_000_000), different(40, 1_000), vec![3_000_000]]),
                true,
            ),
            ("Wasabi 2 round", 150, wasabi_2, true),
            (
                "JoinMarket round of five",
                7,
                join(&[equal(5, 25_000_000), different(4, 400_000)]),
                true,
            ),
            (
                "JoinMarket round of four, under the rule",
                4,
                join(&[equal(4, 25_000_000), different(3, 400_000)]),
                n <= 4,
            ),
            (
                "as many equal outputs as needed, one input short",
                n - 1,
                equal(n, 9),
                false,
            ),
            (
                "one equal output short",
                50,
                join(&[equal(n - 1, 9), vec![10]]),
                false,
            ),
            ("both just enough", n, equal(n, 9), true),
            ("zero values count like any other", n, equal(n, 0), true),
            ("no outputs", 10, Vec::new(), false),
            (
                "one address spending many coins into equal outputs",
                1,
                equal(10, 50_000),
                false,
            ),
            (
                "a CoinJoin with one address twice among six coins",
                5,
                join(&[equal(5, 1_000_000), different(5, 3_000)]),
                true,
            ),
            (
                "five coins from four addresses",
                4,
                join(&[equal(5, 1_000_000), different(5, 3_000)]),
                n <= 4,
            ),
            ("no inputs", 0, equal(10, 9), false),
        ];

        for (name, inputs, outputs, expected) in cases {
            assert_eq!(
                is_likely_coinjoin(inputs, &outputs, DEFAULT_COINJOIN_MIN),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn the_order_of_the_outputs_does_not_matter() {
        let mut outputs = join(&[different(7, 500), equal(5, 42)]);
        assert!(is_likely_coinjoin(5, &outputs, DEFAULT_COINJOIN_MIN));
        outputs.reverse();
        assert!(is_likely_coinjoin(5, &outputs, DEFAULT_COINJOIN_MIN));
        outputs.rotate_left(3);
        assert!(is_likely_coinjoin(5, &outputs, DEFAULT_COINJOIN_MIN));
    }
}
