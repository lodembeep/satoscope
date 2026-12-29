//! How deep back-to-back reorgs can cut: never into the blocks up to
//! `tip - 101` of a tip that was saved, so what is built from them, as a
//! grouping of addresses is, stays true, and their addresses keep their ids.

use std::path::Path;

use codec::records::links::{LinksEntry, LinksValue};
use engine::{AddrId, Block, Engine, Error, Height};

const RAM: u64 = 1 << 30;

/// Appends a block whose coinbase pays one new address.
fn append(engine: &mut Engine, branch: u8) {
    let height = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
    let mut hash = [branch; 32];
    hash[..4].copy_from_slice(&height.to_be_bytes());
    let addr_id: AddrId = engine.next_addr_id().unwrap();
    engine
        .append(Block {
            hash,
            header_time: height,
            bits: 0,
            links: &[LinksValue {
                inputs: Vec::new(),
                outputs: vec![LinksEntry { addr_id, amount: 1 }],
            }],
            sources: &[Vec::new()],
            new_addresses: &[hash],
            created: &[],
            spent: &[],
        })
        .unwrap();
}

/// Says that a cut to `last` is refused and nothing changes.
fn refused(engine: &mut Engine, last: u32, floor: u32) {
    let tip = engine.tip().unwrap();
    let cut = engine.cut_to(Height(last));
    assert!(
        matches!(cut, Err(Error::Settled { floor: found, .. }) if found == floor),
        "cut to {last}: {cut:?}"
    );
    assert_eq!(engine.tip().unwrap(), tip);
}

/// 250 blocks saved, so a grouping of them goes through block
/// 249 - 101 = 148, and 50 more that no save has.
fn saved_and_more(dir: &Path) -> Engine {
    let mut engine = Engine::open(dir, RAM).unwrap();
    for _ in 0..250 {
        append(&mut engine, 1);
    }
    engine.save().unwrap();
    for _ in 0..50 {
        append(&mut engine, 1);
    }

    engine
}

#[test]
fn back_to_back_reorgs_stop_at_the_floor_of_the_highest_tip() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = saved_and_more(dir.path());

    // The blocks below the highest tip, 299, less 100 are settled as they
    // come, so a second reorg gets no further than the first.
    engine.cut_to(Height(250)).unwrap();
    engine.cut_to(Height(198)).unwrap();
    refused(&mut engine, 197, 199);
    refused(&mut engine, 148, 199);

    // A save after the cuts, whose tip is lower, keeps the floor.
    engine.save().unwrap();
    drop(engine);
    let mut engine = Engine::open(dir.path(), RAM).unwrap();
    refused(&mut engine, 197, 199);
}

#[test]
fn blocks_lost_with_no_save_leave_the_floor_of_the_last_save() {
    let dir = tempfile::tempdir().unwrap();
    drop(saved_and_more(dir.path()));
    let mut engine = Engine::open(dir.path(), RAM).unwrap();

    engine.cut_to(Height(200)).unwrap();
    engine.cut_to(Height(148)).unwrap();
    refused(&mut engine, 147, 149);

    for _ in 0..10 {
        append(&mut engine, 2);
    }
    engine.save().unwrap();
    engine.cut_to(Height(148)).unwrap();
    refused(&mut engine, 147, 149);
}
