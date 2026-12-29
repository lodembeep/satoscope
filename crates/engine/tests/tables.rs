//! History, addresses, balances and coins through saves and reopening,
//! against the expected answers of random chains.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

use bitcoin::Block;
use bitcoin::hashes::Hash;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksEntry, LinksKey, LinksValue};
use engine::{Engine, Error, Reader, Source, UtxoKey, UtxoValue};
use testkit::chain::{Expected, Step, generate};

/// A limit large enough that no buffer fills.
const AMPLE: u64 = 1 << 30;

/// The coins a block creates and spends.
type Coins = (Vec<(UtxoKey, UtxoValue)>, Vec<(UtxoKey, UtxoValue)>);

/// What the chain of a seed should give.
struct Chain {
    expected: Expected,
    /// Of each block.
    coins: Vec<Coins>,
}

impl Chain {
    fn of(blocks: &[Block]) -> Self {
        let expected = Expected::of(blocks);
        let coins = expected
            .block_coins
            .iter()
            .map(|block| (block.created.clone(), block.spent.clone()))
            .collect();

        Self { expected, coins }
    }
}

/// Appends block `height` of the chain.
fn append(engine: &mut Engine, chain: &Chain, height: usize) -> Result<(), Error> {
    let expected = &chain.expected;
    let block = &expected.blocks[height];
    let (created, spent) = &chain.coins[height];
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
        sources: &expected.block_coins[height].sources,
        new_addresses: &expected.addresses[first..next],
        created,
        spent,
    })?;

    Ok(())
}

/// Panics unless the engine answers as the chain, which may go further than
/// its blocks.
fn check(engine: &Engine, chain: &Chain) {
    let expected = &chain.expected;
    let blocks = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
    let addresses = engine.next_addr_id().unwrap().0;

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

    // Every coin of the chain: unspent, spent, or not made yet.
    let mut unspent = HashMap::new();
    for (created, spent) in &chain.coins[..blocks as usize] {
        unspent.extend(created.iter().copied());
        for (key, _) in spent {
            unspent.remove(key);
        }
    }
    for (key, _) in chain.coins.iter().flat_map(|(created, _)| created) {
        assert_eq!(engine.coin(key).unwrap(), unspent.get(key).copied());
    }
    check_walks(
        chain,
        blocks,
        |height, tx| engine.sources(height, tx),
        |addr_id, height, tx| engine.spends(addr_id, height, tx),
    )
    .unwrap();
}

/// Panics unless the coins each transaction of the first `blocks` blocks
/// spends, and the transactions that spent the coins each one made, are the
/// chain's.
fn check_walks(
    chain: &Chain,
    blocks: u32,
    sources: impl Fn(Height, TxIndex) -> Result<Option<Vec<Source>>, Error>,
    spends: impl Fn(AddrId, Height, TxIndex) -> Result<Vec<(u32, LinksKey)>, Error>,
) -> Result<(), Error> {
    let expected = &chain.expected;
    for (height, block) in (0..blocks).zip(&expected.block_coins) {
        for (tx, row) in (0..).zip(&block.sources) {
            let found = sources(Height(height), TxIndex(tx))?;
            assert_eq!(found.as_ref(), Some(row), "block {height}, tx {tx}");
        }
    }
    assert_eq!(sources(Height(blocks), TxIndex(0))?, None);

    // Every address a transaction made a coin for, made yet or not.
    let made: BTreeSet<(u32, u32, u32)> = expected
        .block_coins
        .iter()
        .flat_map(|block| &block.created)
        .map(|(_, coin)| (coin.addr_id.0, coin.made.height.0, coin.made.tx_index.0))
        .collect();
    for (addr_id, height, tx) in made {
        let all = (addr_id, height, tx, 0)..=(addr_id, height, tx, u32::MAX);
        let wanted: Vec<_> = expected
            .spends
            .range(all)
            .filter(|(_, spender)| spender.0 < blocks)
            .map(|(coin, &(height, tx_index))| {
                let spender = LinksKey {
                    height: Height(height),
                    tx_index: TxIndex(tx_index),
                };
                (coin.3, spender)
            })
            .collect();
        let found = spends(AddrId(addr_id), Height(height), TxIndex(tx))?;
        assert_eq!(
            found, wanted,
            "coins of {addr_id} made by tx {tx} of block {height} at {blocks} blocks"
        );
    }

    Ok(())
}

/// Saves until the days written are those the chain has closed, then panics
/// unless their counts and miners are the chain's. A save does not wait for
/// a day that is still being written.
fn check_days(engine: &mut Engine, dir: &Path, chain: &Chain) {
    let expected = &chain.expected;
    let closed = expected.closed();
    let deadline = Instant::now() + Duration::from_secs(30);
    let logs = loop {
        engine.save().unwrap();
        let logs = logs::Snapshot::open(dir).unwrap();
        let written = logs.rollup_mark().map(|mark| mark.height.0);
        if written == closed {
            break logs;
        }
        assert!(written < closed && Instant::now() < deadline, "{written:?}");
        std::thread::sleep(Duration::from_millis(5));
    };

    let mut rows = BTreeMap::new();
    for record in logs.days(engine::days::Day(0)..engine::days::Day(u32::MAX)) {
        let record = record.unwrap();
        for (addr_id, row) in record.rows {
            let counts = (row.as_input, row.as_output);
            assert_eq!(rows.insert((record.day.0, addr_id.0), counts), None);
        }
    }
    assert_eq!(
        rows,
        closed.map_or_else(BTreeMap::new, |last| expected.rollups(last))
    );

    let addresses = engine.next_addr_id().unwrap().0;
    let miners: BTreeSet<u32> = (0..addresses)
        .filter(|&addr_id| logs.is_miner(AddrId(addr_id)))
        .collect();
    assert_eq!(
        miners,
        closed.map_or_else(BTreeSet::new, |last| expected.miners(last))
    );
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

/// Appends blocks of `chain` from the engine's tip on, saving every `every`
/// on the way.
fn catch_up(engine: &mut Engine, chain: &Chain, every: usize) {
    let from = engine.tip().unwrap().map_or(0, |tip| tip.0 as usize + 1);
    for height in from..chain.expected.blocks.len() {
        append(engine, chain, height).unwrap();
        if height % every == 0 {
            engine.start_save().unwrap();
        }
    }
}

/// The height of the last block of a chain of `blocks` blocks, `back` blocks
/// shorter.
fn height_of(blocks: usize, back: usize) -> engine::Height {
    engine::Height(u32::try_from(blocks - 1 - back).unwrap())
}

#[test]
fn reorgs_and_restarts_keep_every_answer_right() {
    for seed in 0..4 {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
        // No save at all for one seed, a save every block for another.
        let every = [usize::MAX, 1, 9, 60][usize::try_from(seed).unwrap()];
        let mut blocks: Vec<Block> = Vec::new();
        let mut reorgs = 0;

        for step in generate(seed).0 {
            match step {
                Step::Block(block) => blocks.push(block),
                Step::Reorg(depth) => {
                    let chain = Chain::of(&blocks);
                    catch_up(&mut engine, &chain, every);
                    check(&engine, &chain);
                    engine.cut_to(height_of(blocks.len(), depth)).unwrap();
                    blocks.truncate(blocks.len() - depth);
                    check(&engine, &Chain::of(&blocks));
                    reorgs += 1;
                    // A cut is durable at once.
                    if reorgs % 2 == 0 {
                        drop(engine);
                        engine = Engine::open(dir.path(), AMPLE).unwrap();
                        check(&engine, &Chain::of(&blocks));
                        assert_eq!(
                            engine.tip().unwrap().map_or(0, |tip| tip.0 as usize + 1),
                            blocks.len()
                        );
                    }
                }
                Step::Refused(depth) => {
                    let chain = Chain::of(&blocks);
                    catch_up(&mut engine, &chain, every);
                    assert!(
                        engine.cut_to(height_of(blocks.len(), depth)).is_err(),
                        "seed {seed}: a reorg of {depth} was taken"
                    );
                    check(&engine, &chain);
                }
            }
        }
        let chain = Chain::of(&blocks);
        catch_up(&mut engine, &chain, every);
        engine.save().unwrap();
        check(&engine, &chain);
        assert!(reorgs > 0, "seed {seed} had no reorg");

        drop(engine);
        let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
        check(&engine, &chain);
        check_days(&mut engine, dir.path(), &chain);
        assert!(chain.expected.closed().is_some(), "no day was closed");
    }
}

#[test]
fn a_reorg_goes_100_blocks_deep_once() {
    let chain = Chain::of(&chain_of(2)[..300]);
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
    catch_up(&mut engine, &chain, 40);

    let height = |height| engine::Height(height);
    // Above the tip, and one too deep.
    assert!(engine.cut_to(height(300)).is_err());
    assert!(engine.cut_to(height(198)).is_err());
    check(&engine, &chain);
    engine.cut_to(height(299)).unwrap();
    engine.cut_to(height(199)).unwrap();
    // The coins have the blocks below 199 now, so there is no going on.
    assert!(matches!(
        engine.cut_to(height(100)),
        Err(Error::Settled { .. })
    ));
    let cut = Chain::of(&chain_of(2)[..200]);
    check(&engine, &cut);
    // A shorter one still goes, and the chain grows again.
    engine.cut_to(height(198)).unwrap();
    catch_up(&mut engine, &chain, 7);
    engine.save().unwrap();
    check(&engine, &chain);
    check_days(&mut engine, dir.path(), &chain);
}

fn files(dir: &Path) -> usize {
    std::fs::read_dir(dir).unwrap().count()
}

#[test]
fn every_answer_stays_right_through_saves_and_reopening() {
    for seed in 0..3 {
        let chain = Chain::of(&chain_of(seed));
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
        // Saves of one block for one seed, of many for another.
        let every = [1, 7, 90][usize::try_from(seed).unwrap()];
        let mut height = 0;
        let mut saved = 0;
        let mut reopened = 0;

        while height < chain.expected.blocks.len() {
            append(&mut engine, &chain, height).unwrap();
            height += 1;
            if height % every == 0 {
                // On another thread, while the next blocks come. One that
                // is only asked for would be lost by a drop.
                if !engine.start_save().unwrap() {
                    engine.wait().unwrap();
                }
                saved = height;
                if height % (every * 7) == 0 {
                    check(&engine, &chain);
                }
            }
            if height % 97 == 0 && reopened < height {
                reopened = height;
                check(&engine, &chain);
                drop(engine);
                engine = Engine::open(dir.path(), AMPLE).unwrap();
                // What was not saved is gone, and comes again.
                height = saved;
                assert_eq!(
                    engine.tip().unwrap().map_or(0, |tip| tip.0 as usize + 1),
                    saved,
                    "seed {seed}"
                );
                check(&engine, &chain);
            }
        }
        engine.save().unwrap();
        check(&engine, &chain);

        // The old blocks are in files, which were merged as they piled up.
        for table in ["history", "addresses", "coins", "balances"] {
            let files = files(&dir.path().join("tables").join(table));
            // One file per save and slice without merges, of 16 slices.
            assert!(files > 0 && files < 16 * 34, "{files} files of {table}");
        }
    }
}

#[test]
fn the_blocks_wait_for_a_save_when_memory_is_short() {
    let dir = tempfile::tempdir().unwrap();
    let Err(Error::Ram(too_little)) = Engine::open(dir.path(), 0) else {
        panic!("no limit is too small");
    };
    // Hardly more than the least, so that the buffers fill again and again.
    let limit = too_little.needed + (1 << 20);
    let chain = Chain::of(&chain_of(1));
    let mut engine = Engine::open(dir.path(), limit).unwrap();
    for height in 0..chain.expected.blocks.len() {
        append(&mut engine, &chain, height).unwrap();
        if height % 50 == 0 {
            check(&engine, &chain);
        }
    }
    check(&engine, &chain);
    // Saves began on their own.
    let tables = dir.path().join("tables");
    for table in ["history", "addresses"] {
        assert!(files(&tables.join(table)) > 0, "{table} was never saved");
    }

    drop(engine);
    let engine = Engine::open(dir.path(), limit).unwrap();
    assert!(engine.tip().unwrap().is_some());
    check(&engine, &chain);
}

#[test]
fn a_block_that_does_not_fit_is_refused_and_nothing_follows_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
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
            sources: &vec![Vec::new(); links.len()],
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

    let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
    let overspends = pays(vec![entry(0, 6)], vec![entry(0, 5)]);
    assert!(matches!(
        block(&overspends, &mut engine),
        Err(Error::Balance { addr_id: 0, .. })
    ));
    assert!(matches!(
        block(&pays(vec![], vec![]), &mut engine),
        Err(Error::Failed)
    ));
    assert!(matches!(engine.tip(), Err(Error::Failed)));
    assert!(matches!(engine.next_addr_id(), Err(Error::Failed)));
}

#[test]
fn a_block_whose_coins_do_not_fit_is_refused_before_it_is_taken() {
    let key = |number| UtxoKey {
        txid: [number; 32],
        vout: 0,
    };
    let coin = |addr_id, amount| UtxoValue {
        addr_id: AddrId(addr_id),
        amount,
        made: LinksKey {
            height: Height(0),
            tx_index: TxIndex(0),
        },
    };
    let block = |created: &[(UtxoKey, UtxoValue)], spent: &[(UtxoKey, UtxoValue)], new: u8| {
        let new: Vec<[u8; 32]> = (0..new).map(|number| [number + 1; 32]).collect();
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
        let first = engine.append(engine::Block {
            hash: [1; 32],
            header_time: 0,
            bits: 0,
            links: &[],
            sources: &[],
            new_addresses: &[[0; 32]],
            created: &[(key(1), coin(0, 5))],
            spent: &[],
        });
        first.unwrap();
        let second = engine.append(engine::Block {
            hash: [2; 32],
            header_time: 0,
            bits: 0,
            // One transaction that spends them all, and moves no balance.
            links: &[LinksValue {
                inputs: Vec::new(),
                outputs: Vec::new(),
            }],
            sources: &[spent.iter().map(|&(_, coin)| coin.into()).collect()],
            new_addresses: &new,
            created,
            spent,
        });
        second.map(drop)
    };

    // Created and spent in the same block.
    let both = [(key(2), coin(0, 1))];
    assert!(block(&both, &both, 0).is_ok());
    let refused = |result: Result<(), Error>| result.unwrap_err().to_string();
    assert!(refused(block(&[(key(1), coin(0, 5))], &[], 0)).contains("is there already"));
    assert!(refused(block(&[], &[(key(3), coin(0, 5))], 0)).contains("unknown coin"));
    assert!(refused(block(&[], &[(key(1), coin(0, 6))], 0)).contains("does not have"));
    let twice = [(key(1), coin(0, 5)); 2];
    assert!(refused(block(&[], &twice, 0)).contains("unknown coin"));
    assert!(refused(block(&[(key(4), coin(1, 1))], &[], 0)).contains("has no id"));
}

/// Each step of a save, and a name that must be free for it.
const STEPS: [&str; 5] = [
    "tables/history/0000000000000000.sorted.tmp",
    "tables/addresses/0000000000000000.sorted.tmp",
    "tables/coins/0000000000000000.sorted.tmp",
    "tables/balances/0000000000000000.sorted.tmp",
    "list.tmp",
];

#[test]
fn after_a_save_that_failed_no_read_answers() {
    // Deep enough that a save has rows for the files.
    let chain = Chain::of(&chain_of(0)[..150]);
    let blocks = chain.expected.blocks.len();

    for step in STEPS {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
        for height in 0..blocks {
            append(&mut engine, &chain, height).unwrap();
        }
        // A folder where the file is to be made.
        std::fs::create_dir(dir.path().join(step)).unwrap();
        assert!(engine.save().is_err(), "{step}");

        let first = AddrId(0);
        let script_hash = chain.expected.addresses[0];
        for answer in [
            engine.coin(&chain.coins[0].0[0].0).map(drop),
            engine.addr_id(&script_hash).map(drop),
            engine.balance(first).map(drop),
            engine.history(first).map(drop),
            engine.block(engine::Height(0)).map(drop),
            engine
                .links(engine::Height(0), engine::TxIndex(0))
                .map(drop),
            engine.tip().map(drop),
            engine.next_addr_id().map(drop),
        ] {
            assert!(matches!(answer, Err(Error::Failed)), "{step}");
        }

        drop(engine);
        std::fs::remove_dir(dir.path().join(step)).unwrap();
        let mut engine = Engine::open(dir.path(), AMPLE).unwrap();
        // Nothing was saved, so it all comes again.
        assert_eq!(engine.tip().unwrap(), None, "{step}");
        for height in 0..blocks {
            append(&mut engine, &chain, height).unwrap();
        }
        engine.save().unwrap();
        check(&engine, &chain);
    }
}

/// The folder the reading process looks at.
const READ_DIR: &str = "SATOSCOPE_READ_DIR";

/// The file that tells it the writer is done.
const DONE: &str = "done";

/// Panics unless the reader answers as the chain that ends at its tip. An
/// answer that a reorg has overtaken is an error.
fn check_reader(reader: &Reader, chain: &Chain) -> Result<(), Error> {
    let expected = &chain.expected;
    let blocks = reader.tip()?.map_or(0, |tip| tip.0 + 1);
    let addresses = reader.next_addr_id()?.0;

    let mut wanted = vec![Vec::new(); addresses as usize];
    for (&(addr_id, height, tx_index), &balance) in &expected.history {
        if height < blocks {
            wanted[addr_id as usize].push((height, tx_index, balance));
        }
    }
    for (addr_id, wanted) in (0..).zip(wanted) {
        let addr_id = AddrId(addr_id);
        let history: Vec<_> = reader
            .history(addr_id)?
            .into_iter()
            .map(|(key, value)| (key.height.0, key.tx_index.0, value.balance))
            .collect();
        assert_eq!(history, wanted, "history of {addr_id:?} at {blocks} blocks");
        let balance = wanted.last().map_or(0, |row| row.2);
        assert_eq!(reader.balance(addr_id)?, balance, "{addr_id:?}");
        let script_hash = expected.addresses[addr_id.0 as usize];
        assert_eq!(reader.addr_id(&script_hash)?, Some(addr_id));
    }

    let mut unspent = HashMap::new();
    for (created, spent) in &chain.coins[..blocks as usize] {
        unspent.extend(created.iter().copied());
        for (key, _) in spent {
            unspent.remove(key);
        }
    }
    for (key, _) in chain.coins.iter().flat_map(|(created, _)| created) {
        assert_eq!(reader.coin(key)?, unspent.get(key).copied());
    }
    check_walks(
        chain,
        blocks,
        |height, tx| {
            let mut rows = reader.sources_each([(height, tx)], |row| row)?;
            Ok(rows.pop().flatten())
        },
        |addr_id, height, tx| reader.spends(addr_id, height, tx),
    )?;

    Ok(())
}

/// Run by the test below, in its own process: reads and checks until the
/// writer is done.
#[test]
fn reading_child() {
    let Some(dir) = std::env::var_os(READ_DIR) else {
        return;
    };
    let dir = Path::new(&dir);
    // Every chain the writer goes through, by the hash of its last block.
    let mut chains = HashMap::new();
    let mut chain = Vec::new();
    for step in generate(SHOWN).0 {
        match step {
            Step::Block(block) => chain.push(block),
            Step::Reorg(depth) => chain.truncate(chain.len() - depth),
            Step::Refused(_) => continue,
        }
        if let Some(tip) = chain.last() {
            let hash = tip.block_hash().to_byte_array();
            chains.insert(hash, chain.clone());
        }
    }

    let mut reader = Reader::open(dir.join("engine"), AMPLE).unwrap();
    let (mut tips, mut reorged, mut seen) = (0, 0, None);
    loop {
        // Looked at first, so that the last save is checked.
        let done = dir.join(DONE).exists();
        reader.refresh().unwrap();
        let checked = (|| {
            let Some(tip) = reader.tip()? else {
                return Ok::<_, Error>(None);
            };
            let hash = reader.block(tip)?.expect("the tip is there").hash;
            if seen == Some(hash) {
                return Ok(None);
            }
            check_reader(&reader, &Chain::of(&chains[&hash]))?;
            Ok(Some(hash))
        })();
        match checked {
            Ok(Some(hash)) => {
                seen = Some(hash);
                tips += 1;
            }
            Ok(None) if done => break,
            Ok(None) => std::thread::yield_now(),
            Err(Error::Logs(logs::LogError::Reorged)) => reorged += 1,
            Err(error) => panic!("{error}"),
        }
    }
    println!(
        "read {tips} tips, {reorged} reorged, last {:?}",
        reader.tip()
    );
}

/// The seed of the chain the two processes follow.
const SHOWN: u64 = 1;

#[test]
fn a_reader_in_another_process_answers_as_the_writer_goes() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path().join("engine"), AMPLE).unwrap();
    engine.save().unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "reading_child", "--nocapture"])
        .env(READ_DIR, dir.path())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let mut chain = Vec::new();
    let mut expected = None;
    for (number, step) in generate(SHOWN).0.into_iter().enumerate() {
        match step {
            Step::Block(block) => {
                chain.push(block);
                let now = Chain::of(&chain);
                append(&mut engine, &now, chain.len() - 1).unwrap();
                expected = Some(now);
                if number % 5 == 0 {
                    engine.save().unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            Step::Reorg(depth) => {
                chain.truncate(chain.len() - depth);
                engine.cut_to(height_of(chain.len(), 0)).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Step::Refused(_) => {}
        }
    }
    engine.save().unwrap();
    check(&engine, &expected.unwrap());
    std::fs::write(dir.path().join(DONE), "").unwrap();

    let output = child.wait_with_output().unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    println!("{printed}");
    assert!(output.status.success(), "{printed}");
    let tips: u32 = printed
        .lines()
        .find_map(|line| line.split_once("read ")?.1.split(' ').next()?.parse().ok())
        .expect("the child says what it read");
    assert!(tips > 10, "{printed}");
}
