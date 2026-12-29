//! The examples of section 4.1 of `docs/engine-file-formats.md`, a grouping
//! of addresses, written by the engine and compared with bytes copied from
//! the document into this test. So a change of the format in the code fails
//! here. A change of the document alone goes unnoticed: nothing reads it.
//! The empty `days` file, the section's limit and its last twelve bytes are
//! newer than the document.

use std::fs;

use codec::coinjoin::DEFAULT_COINJOIN_MIN;
use codec::primitives::AddrId;
use codec::records::links::{LinksEntry, LinksValue};
use engine::{Block, Engine};

/// A limit large enough that no buffer fills.
const RAM: u64 = 1 << 30;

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

/// A row from the addresses in to the addresses out, each with its amount.
fn row(inputs: &[(u32, u64)], outputs: &[(u32, u64)]) -> LinksValue {
    let side = |entries: &[(u32, u64)]| {
        entries
            .iter()
            .map(|&(id, amount)| LinksEntry {
                addr_id: AddrId(id),
                amount,
            })
            .collect()
    };

    LinksValue {
        inputs: side(inputs),
        outputs: side(outputs),
    }
}

fn append(engine: &mut Engine, links: &[LinksValue], new: u8) {
    let height = engine.tip().unwrap().map_or(0, |tip| tip.0 + 1);
    let mut hash = [0; 32];
    hash[..4].copy_from_slice(&height.to_be_bytes());
    let new: Vec<[u8; 32]> = (0..new).map(|id| [id + 1; 32]).collect();
    engine
        .append(Block {
            hash,
            header_time: height,
            bits: 0,
            links,
            sources: &vec![Vec::new(); links.len()],
            new_addresses: &new,
            created: &[],
            spent: &[],
        })
        .unwrap();
}

/// Appends blocks with a coinbase alone until there are `blocks`, saves, and
/// groups the addresses.
fn group_at(engine: &mut Engine, blocks: u32) {
    while engine.tip().unwrap().map_or(0, |tip| tip.0 + 1) < blocks {
        append(engine, &[row(&[], &[(0, 1)])], 0);
    }
    engine.save().unwrap();
    engine.prepare_grouping(DEFAULT_COINJOIN_MIN).unwrap();
    engine.start_grouping(0).unwrap();
    engine.finish_grouping().unwrap().unwrap();
    engine.save().unwrap();
}

/// The sections of a list (section 2.1), each whole: part, `replay_from`, the
/// `keep_id` and whether there is one, length and bytes.
fn sections(list: &[u8]) -> Vec<&[u8]> {
    let count = u32::from_be_bytes(list[72..76].try_into().unwrap());
    let mut rest = &list[76..];

    (0..count)
        .map(|_| {
            let len = u32::from_be_bytes(rest[10..14].try_into().unwrap());
            let (section, after) = rest.split_at(14 + usize::try_from(len).unwrap());
            rest = after;
            section
        })
        .collect()
}

#[test]
fn a_grouping_and_its_section_are_the_bytes_of_the_format_document() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::open(dir.path(), RAM).unwrap();
    // Six addresses: 1 and 4 are spent together, and so are 2, 3 and 5.
    let paid: Vec<_> = (0..6).map(|id| (id, 1)).collect();
    append(&mut engine, &[row(&[], &paid)], 6);
    append(
        &mut engine,
        &[
            row(&[], &[(0, 1)]),
            row(&[(1, 1), (4, 1)], &[(0, 2)]),
            row(&[(2, 1), (3, 1), (5, 1)], &[(0, 3)]),
        ],
        0,
    );
    // The third grouping, through block 700.
    group_at(&mut engine, 103);
    group_at(&mut engine, 104);
    group_at(&mut engine, 802);
    drop(engine);

    let file = |name| fs::read(dir.path().join("clusters/3").join(name)).unwrap();
    let roots = hex(
        "00 00 00 00  00 00 00 01  00 00 00 02  00 00 00 02  00 00 00 01
         00 00 00 02  ed 00 7f 6d",
    );
    assert_eq!(roots.len(), 28);
    assert_eq!(file("roots"), roots);
    let members = hex("00 00 00 01 00 00 00 01  00 00 00 01 00 00 00 04
         00 00 00 02 00 00 00 02  00 00 00 02 00 00 00 03
         00 00 00 02 00 00 00 05  b3 e1 7a 6b");
    assert_eq!(members.len(), 44);
    assert_eq!(file("members"), members);

    // No day has closed, so no day is counted.
    assert_eq!(file("days"), []);

    let list = fs::read(dir.path().join("list")).unwrap();
    let sections = sections(&list);
    let of = |part| *sections.iter().find(|section| section[0] == part).unwrap();
    let mut wanted = hex("04  00 00 00 05  00  00 00 00 00  00 00 00 28
         00 00 00 00 00 00 00 03  00 00 02 bc  00 00 00 01  00 00 00 05  00 00 00 06
         00 00 00 05
         ff ff ff ff  00 00 00 00 00 00 00 00");
    assert_eq!(wanted.len(), 54);
    // The example's `replay_from` is 5. The engine writes the coins' one,
    // which is not that low here.
    wanted[1..5].copy_from_slice(&of(3)[1..5]);
    assert_eq!(of(4), wanted);
}
