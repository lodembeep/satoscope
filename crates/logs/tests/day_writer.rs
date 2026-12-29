//! A day written apart from appending, by [`logs::DayWriter`].

use codec::primitives::{AddrId, Height};
use codec::records::links::LinksValue;
use codec::records::rollups::{Day, DayRollupValue};
use logs::{Block, DayLinks, LogError, Logs};

fn append(logs: &mut Logs, blocks: u32) {
    for _ in 0..blocks {
        let height = logs.blocks();
        let mut hash = [0; 32];
        hash[..4].copy_from_slice(&height.to_be_bytes());
        logs.append(Block {
            hash,
            header_time: height,
            bits: 0,
            links: &[LinksValue {
                inputs: Vec::new(),
                outputs: Vec::new(),
            }],
            sources: &[Vec::new()],
            new_addresses: &[],
            created: &[],
            spent: &[],
        })
        .unwrap();
    }
}

fn save(logs: &mut Logs) {
    let done = logs.start_commit().unwrap().run(&[]).unwrap();
    logs.finish_commit(done).unwrap();
}

fn links() -> DayLinks {
    DayLinks::Edges(vec![(AddrId(1), AddrId(2), 3)])
}

fn rows() -> Vec<(AddrId, DayRollupValue)> {
    let row = DayRollupValue {
        as_input: 1,
        as_output: 2,
    };

    vec![(AddrId(1), row), (AddrId(2), row)]
}

#[test]
fn a_day_is_there_only_once_finished_and_a_save_after_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut logs = Logs::create(dir.path()).unwrap();
    append(&mut logs, 150);

    let mut writer = logs.start_day(Day(1), Height(48)).unwrap();
    assert!(matches!(
        logs.start_day(Day(2), Height(49)),
        Err(LogError::Day("another one is being written"))
    ));
    // Blocks, saves and a reorg go on while it is written.
    std::thread::scope(|scope| {
        let written = scope.spawn(move || {
            writer.links(&links()).unwrap();
            writer.close(rows(), vec![AddrId(2)]).unwrap()
        });
        append(&mut logs, 1);
        save(&mut logs);
        assert!(logs.snapshot().day(Day(1)).unwrap().is_none());
        let written = written.join().unwrap();

        // The last block of the day being written stays.
        logs.cut_to(Height(60), &[]).unwrap();
        assert!(matches!(
            logs.cut_to(Height(48), &[]),
            Err(LogError::BelowDays { mark: 48, .. })
        ));
        logs.finish_day(written).unwrap();
    });
    assert!(logs.day(Day(1)).unwrap().is_some());
    assert!(logs.snapshot().day(Day(1)).unwrap().is_none());
    save(&mut logs);
    drop(logs);

    let logs = Logs::open(dir.path()).unwrap();
    assert_eq!(logs.day(Day(1)).unwrap().unwrap().rows, rows());
    let parts: Vec<_> = logs.day_links(Day(1)).map(Result::unwrap).collect();
    assert_eq!(parts, [links()]);
    assert!(logs.is_miner(AddrId(2)));
}

#[test]
fn a_dropped_day_is_written_over_and_cut_off_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let mut logs = Logs::create(dir.path()).unwrap();
    append(&mut logs, 150);
    let length = || {
        std::fs::metadata(dir.path().join("days.log"))
            .unwrap()
            .len()
    };

    // A writer of other logs is refused.
    let other_dir = tempfile::tempdir().unwrap();
    let mut other = Logs::create(other_dir.path()).unwrap();
    append(&mut other, 150);
    let foreign = other.start_day(Day(1), Height(48)).unwrap();
    let foreign = foreign.close(rows(), Vec::new()).unwrap();

    let mut writer = logs.start_day(Day(1), Height(48)).unwrap();
    assert!(matches!(logs.finish_day(foreign), Err(LogError::Day(_))));
    for _ in 0..10 {
        writer.links(&links()).unwrap();
    }
    assert!(matches!(
        writer.close(rows().into_iter().rev().collect(), Vec::new()),
        Err(LogError::Day("its addresses are out of order"))
    ));
    save(&mut logs);
    let left = length();
    assert!(left > 0);

    drop(logs);
    let mut logs = Logs::open(dir.path()).unwrap();
    assert_eq!(length(), 0);
    let writer = logs.start_day(Day(1), Height(48)).unwrap();
    let written = writer.close(rows(), Vec::new()).unwrap();
    logs.finish_day(written).unwrap();
    assert!(logs.day_links(Day(1)).next().is_none());
}
