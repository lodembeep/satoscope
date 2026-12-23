//! Writes the byte examples of `docs/engine-file-formats.md`, sections 3.1
//! and 3.2, and compares them with bytes copied from the document into this
//! test. So a change of the format in the code fails here. A change of the
//! document alone goes unnoticed: nothing reads it.

use std::fs;

use anyhow::Result;
use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::threads::{ThreadsKey, ThreadsValue};
use sorted::{History, Options, Store};

/// The bytes written in hex, spaces and new lines aside.
fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| u8::try_from(c.to_digit(16).unwrap()).unwrap())
        .collect();

    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[high, low]| high << 4 | low)
        .collect()
}

#[test]
fn the_history_file_and_its_section_of_the_format_document() -> Result<()> {
    let row = |addr_id, height, tx, balance| {
        let key = ThreadsKey {
            addr_id: AddrId(addr_id),
            height: Height(height),
            tx_index: TxIndex(tx),
        };
        (key, ThreadsValue { balance })
    };
    let dir = tempfile::tempdir()?;
    let options = Options {
        ram_bytes: u64::MAX,
        ..Options::ids()
    };
    let mut store = Store::<History>::open(dir.path(), &[], options)?;

    store.flush([row(1, 5, 0, 100), row(1, 9, 2, 40), row(4, 7, 0, 7)])?;

    let file = hex("5341544f534f5254 0000000100000001
         0102050064040228 0301070007ebbbe3
         6700000001000000 0500000000000000
         0000000010000000 0400000007000000
         0000000000000000 0300000000000000
         2100000000000000 212c6f7ac2534154
         4f534f5254");
    let names: Vec<_> = fs::read_dir(dir.path())?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?;
    assert_eq!(names.len(), 1, "{names:?}");
    assert_eq!(fs::read(&names[0])?, file);

    let section = hex("01 00000019 0000000000000001 00000001
                       00000000 00000001 00000000 00000001
                       0000000000000000 0000000000000065 2c6f7ac2");
    assert_eq!(store.section(), section);

    Ok(())
}
