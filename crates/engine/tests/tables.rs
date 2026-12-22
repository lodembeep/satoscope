//! History, addresses and balances through saves and reopening, against the
//! expected answers of random chains.

use std::path::Path;

use bitcoin::Block;
use codec::primitives::AddrId;
use codec::records::links::{LinksEntry, LinksValue};
use engine::{Engine, Error};
use testkit::chain::{Expected, Step, generate};

/// Appends block `height` of the chain that `expected` describes.
fn append(engine: &mut Engine, expected: &Expected, height: usize) -> Result<(), Error> {
    let block = &expected.blocks[height];
    let first = block.first_addr_id as usize;
    let next = expected
        .blocks
        .get(height + 1)
        .map_or(expected.addresses.len(), |next| next.first_addr_id as usize);
    engine.append(engine::Block {
        hash: block.hash,
        header_time: block.header_time,
        bits: 0x207f_ffff,
        links: &block.links,
        new_addresses: &expected.addresses[first..next],
        created: &[],
        spent: &[],
    })?;

    Ok(())
}

/// Panics unless the engine answers as `expected`, which may go further
/// than its blocks.
fn check(engine: &Engine, expected: &Expected) {
    let blocks = engine.tip().map_or(0, |tip| tip.0 + 1);
    let addresses = engine.next_addr_id().0;

    let mut wanted = vec![Vec::new(); addresses as usize];
    for (&(addr_id, height, tx_index), &balance) in &expected.history {
        if height < blocks {
            wanted[addr_id as usize].push((height, tx_index, balance));
        }
    }
    for (addr_id, wanted) in (0..).zip(wanted) {
        let addr_id = AddrId(addr_id);
        let history: Vec<_> = engine
            .history(addr_id)
            .unwrap()
            .into_iter()
            .map(|(key, value)| {
                assert_eq!(key.addr_id, addr_id);
                (key.height.0, key.tx_index.0, value.balance)
            })
            .collect();
        assert_eq!(history, wanted, "history of {addr_id:?}");
        assert_eq!(
            engine.balance(addr_id).unwrap(),
            wanted.last().map_or(0, |row| row.2)
        );
        let script_hash = expected.addresses[addr_id.0 as usize];
        assert_eq!(engine.addr_id(&script_hash).unwrap(), Some(addr_id));
    }
    // One that no block has yet.
    if let Some(script_hash) = expected.addresses.get(addresses as usize) {
        assert_eq!(engine.addr_id(script_hash).unwrap(), None);
    }
}

/// The chain of a seed once its reorgs are over.
fn chain_of(seed: u64) -> Vec<Block> {
    let mut chain = Vec::new();
    for step in generate(seed).0 {
        match step {
            Step::Block(block) => chain.push(block),
            Step::Reorg(depth) => chain.truncate(chain.len() - depth),
            Step::Refused(_) => {}
        }
    }

    chain
}

fn files(dir: &Path) -> usize {
    std::fs::read_dir(dir).unwrap().count()
}

#[test]
fn history_and_addresses_stay_right_through_saves_and_reopening() {
    for seed in 0..3 {
        let expected = Expected::of(&chain_of(seed));
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path()).unwrap();
        // Saves of one block for one seed, of many for another.
        let every = [1, 7, 90][usize::try_from(seed).unwrap()];
        let mut height = 0;
        let mut saved = 0;
        let mut reopened = 0;

        while height < expected.blocks.len() {
            append(&mut engine, &expected, height).unwrap();
            height += 1;
            if height % every == 0 {
                engine.save().unwrap();
                saved = height;
            }
            if height % 97 == 0 && reopened < height {
                reopened = height;
                check(&engine, &expected);
                drop(engine);
                engine = Engine::open(dir.path()).unwrap();
                // What was not saved is gone, and comes again.
                height = saved;
                assert_eq!(
                    engine.tip().map_or(0, |tip| tip.0 as usize + 1),
                    saved,
                    "seed {seed}"
                );
                check(&engine, &expected);
            }
        }
        engine.save().unwrap();
        check(&engine, &expected);

        // The old blocks are in files, which were merged as they piled up.
        for table in ["history", "addresses"] {
            let files = files(&dir.path().join("tables").join(table));
            // One file per save and slice without merges: up to 16 slices.
            assert!(files > 0 && files < 16 * 12, "{files} files of {table}");
        }
    }
}

#[test]
fn a_block_that_does_not_fit_is_refused_and_nothing_follows_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path()).unwrap();
    let entry = |addr_id, amount| LinksEntry {
        addr_id: AddrId(addr_id),
        amount,
    };
    let block = |links: &[LinksValue], engine: &mut Engine| {
        engine.append(engine::Block {
            hash: [1; 32],
            header_time: 0,
            bits: 0,
            links,
            new_addresses: &[[1; 32]],
            created: &[],
            spent: &[],
        })
    };
    let pays = |inputs, outputs| [LinksValue { inputs, outputs }];

    let unknown = pays(vec![], vec![entry(1, 5)]);
    assert!(matches!(
        block(&unknown, &mut engine),
        Err(Error::UnknownAddress { addr_id: 1, .. })
    ));
    assert!(matches!(engine.save(), Err(Error::Failed)));
    drop(engine);

    let mut engine = Engine::open(dir.path()).unwrap();
    let overspends = pays(vec![entry(0, 6)], vec![entry(0, 5)]);
    assert!(matches!(
        block(&overspends, &mut engine),
        Err(Error::Balance { addr_id: 0, .. })
    ));
    assert!(matches!(
        block(&pays(vec![], vec![]), &mut engine),
        Err(Error::Failed)
    ));
    assert_eq!(engine.tip(), None);
}

/// Each step of a save, and a name that must be free for it.
const STEPS: [&str; 3] = [
    "tables/history/0000000000000000.sorted.tmp",
    "tables/addresses/0000000000000000.sorted.tmp",
    "list.tmp",
];

#[test]
fn after_a_save_that_failed_no_read_answers() {
    // Deep enough that a save has rows for the files.
    let expected = Expected::of(&chain_of(0)[..150]);

    for step in STEPS {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path()).unwrap();
        for height in 0..expected.blocks.len() {
            append(&mut engine, &expected, height).unwrap();
        }
        // A folder where the file is to be made.
        std::fs::create_dir(dir.path().join(step)).unwrap();
        assert!(engine.save().is_err(), "{step}");

        let first = AddrId(0);
        let script_hash = expected.addresses[0];
        for answer in [
            engine.addr_id(&script_hash).map(drop),
            engine.balance(first).map(drop),
            engine.history(first).map(drop),
            engine.block(engine::Height(0)).map(drop),
            engine
                .links(engine::Height(0), engine::TxIndex(0))
                .map(drop),
        ] {
            assert!(matches!(answer, Err(Error::Failed)), "{step}");
        }

        drop(engine);
        std::fs::remove_dir(dir.path().join(step)).unwrap();
        let mut engine = Engine::open(dir.path()).unwrap();
        // Nothing was saved, so it all comes again.
        assert_eq!(engine.tip(), None, "{step}");
        for height in 0..expected.blocks.len() {
            append(&mut engine, &expected, height).unwrap();
        }
        engine.save().unwrap();
        check(&engine, &expected);
    }
}
