//! The chains the engine is tested with hold the hard cases.

use testkit::chain::{Seen, generate};

#[test]
fn the_generated_chains_hold_every_hard_case() {
    let mut total = Seen::default();
    for seed in 0..6 {
        let (_, seen) = generate(seed);
        total.repeated_coinbases += seen.repeated_coinbases;
        total.spends_in_the_same_block += seen.spends_in_the_same_block;
        total.change_to_an_input_address += seen.change_to_an_input_address;
        total.an_address_paid_twice += seen.an_address_paid_twice;
        total.op_returns += seen.op_returns;
        total.zero_values += seen.zero_values;
        total.mined_again += seen.mined_again;
        total.reorgs_in_a_row += seen.reorgs_in_a_row;
        total.refused_reorgs += seen.refused_reorgs;
    }

    // A chain that lacks one of the hard cases would prove nothing about it.
    assert!(total.repeated_coinbases > 10, "{total:?}");
    assert!(total.spends_in_the_same_block > 100, "{total:?}");
    assert!(total.change_to_an_input_address > 100, "{total:?}");
    assert!(total.an_address_paid_twice > 100, "{total:?}");
    assert!(total.op_returns > 100, "{total:?}");
    assert!(total.zero_values > 100, "{total:?}");
    assert!(total.mined_again > 10, "{total:?}");
    assert!(total.reorgs_in_a_row > 5, "{total:?}");
    assert_eq!(total.refused_reorgs, 6, "{total:?}");
}
