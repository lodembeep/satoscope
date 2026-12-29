//! A folder through saves, reopening and a second writer.

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::{LinksEntry, LinksKey, LinksValue};
use codec::records::utxo::{UtxoKey, UtxoValue};
use engine::{Block, Engine, Error};
use logs::LogError;

/// Appends a block with one coinbase that pays one new address.
fn append(engine: &mut Engine) -> Height {
    let height = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
    let addr_id = engine.next_addr_id().unwrap();
    let byte = u8::try_from(height + 1).unwrap();
    let coin = UtxoValue {
        addr_id,
        amount: 50,
        made: LinksKey {
            height: Height(height),
            tx_index: TxIndex(0),
        },
    };

    engine
        .append(Block {
            hash: [byte; 32],
            header_time: height,
            bits: 0,
            links: &[row(addr_id)],
            sources: &[Vec::new()],
            new_addresses: &[[byte; 32]],
            created: &[(
                UtxoKey {
                    txid: [byte; 32],
                    vout: 0,
                },
                coin,
            )],
            spent: &[],
        })
        .unwrap()
}

/// The links row of such a coinbase.
fn row(addr_id: AddrId) -> LinksValue {
    LinksValue {
        inputs: Vec::new(),
        outputs: vec![LinksEntry {
            addr_id,
            amount: 50,
        }],
    }
}

#[test]
fn a_new_folder_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("engine"), 1 << 30).unwrap();

    assert_eq!(engine.tip().unwrap(), None);
    assert_eq!(engine.next_addr_id().unwrap(), AddrId(0));
    assert_eq!(engine.block(Height(0)).unwrap(), None);
}

#[test]
fn saved_blocks_stay_and_unsaved_ones_are_cut() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
    assert_eq!(append(&mut engine), Height(0));
    assert_eq!(append(&mut engine), Height(1));
    engine.save().unwrap();
    assert_eq!(append(&mut engine), Height(2));
    assert_eq!(engine.tip().unwrap(), Some(Height(2)));
    drop(engine);

    let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
    assert_eq!(engine.tip().unwrap(), Some(Height(1)));
    assert_eq!(engine.next_addr_id().unwrap(), AddrId(2));
    assert_eq!(engine.block(Height(1)).unwrap().unwrap().hash, [2; 32]);
    assert_eq!(
        engine.links(Height(1), TxIndex(0)).unwrap(),
        Some(row(AddrId(1)))
    );
    assert_eq!(engine.links(Height(2), TxIndex(0)).unwrap(), None);
    assert_eq!(append(&mut engine), Height(2));
}

#[test]
fn a_folder_that_was_never_saved_opens_empty() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), 1 << 30).unwrap();
    append(&mut engine);
    drop(engine);

    let engine = Engine::open(dir.path(), 1 << 30).unwrap();
    assert_eq!(engine.tip().unwrap(), None);
}

#[test]
fn a_second_writer_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path(), 1 << 30).unwrap();

    assert!(matches!(
        Engine::open(dir.path(), 1 << 30),
        Err(Error::Logs(LogError::InUse(_)))
    ));

    drop(engine);
    Engine::open(dir.path(), 1 << 30).unwrap();
}
