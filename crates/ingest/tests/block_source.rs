use ingest::block_source::{BlockSource, FixtureBlockSource};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/regtest-chain.hex");

#[test]
fn fixture_replays_the_regtest_chain_in_order() {
    let mut source = FixtureBlockSource::open(FIXTURE).unwrap();

    let genesis = bitcoin::constants::genesis_block(bitcoin::Network::Regtest);

    let first = source
        .next_block()
        .unwrap()
        .expect("fixture has a genesis block");
    assert_eq!(first.block_hash(), genesis.block_hash());

    let mut previous_hash = first.block_hash();
    let mut count = 1;

    while let Some(block) = source.next_block().unwrap() {
        assert_eq!(block.header.prev_blockhash, previous_hash);
        previous_hash = block.block_hash();
        count += 1;
    }

    assert!(count > 1, "fixture should hold more than just genesis");

    // Exhausted sources keep returning None rather than erroring.
    assert!(source.next_block().unwrap().is_none());
}
