//! The coins and balances against plain maps.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::links::LinksKey;
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::Encode;
use coins::{CoinStore, Error, FixedReader, FixedTable, Save, Section, buffer_needs};
use proptest::prelude::*;

/// A saved table held in memory, which checks what a flush writes.
#[derive(Debug, Clone, Default)]
struct Memory<const K: usize, const V: usize> {
    rows: BTreeMap<[u8; K], [u8; V]>,
    /// Flushes so far, which is all its section says.
    flushes: u32,
    committed: Vec<u8>,
    /// Set by a test to make flushes fail.
    broken: Arc<AtomicBool>,
}

impl<const K: usize, const V: usize> FixedReader<K, V> for Memory<K, V> {
    fn get(&self, key: &[u8; K]) -> Result<Option<[u8; V]>, sorted::Error> {
        Ok(self.rows.get(key).copied())
    }
}

impl<const K: usize, const V: usize> FixedTable<K, V> for Memory<K, V> {
    type Snapshot = Self;
    type Merge = ();
    type Merged = ();

    fn flush(
        &mut self,
        rows: impl IntoIterator<Item = ([u8; K], Option<[u8; V]>)>,
    ) -> Result<(), sorted::Error> {
        if self.broken.load(Ordering::Relaxed) {
            return Err(sorted::Error::Section("broken"));
        }

        let mut last = None;
        for (key, value) in rows {
            assert!(last < Some(key), "rows in rising key order, each once");
            last = Some(key);
            assert_ne!(value, Some([0xFF; V]), "the delete marker as a value");
            match value {
                Some(value) => self.rows.insert(key, value),
                None => self.rows.remove(&key),
            };
        }
        self.flushes += 1;

        Ok(())
    }

    fn merge_step(&mut self) -> Result<bool, sorted::Error> {
        Ok(false)
    }

    fn prepare_merge(&mut self) -> Result<Option<()>, sorted::Error> {
        Ok(None)
    }

    fn merge_bytes((): &()) -> u64 {
        0
    }

    fn most_runs(&self) -> usize {
        0
    }

    fn run_merge((): ()) -> Result<(), sorted::Error> {
        Ok(())
    }

    fn install(&mut self, (): ()) -> Result<(), sorted::Error> {
        Ok(())
    }

    fn keep(&mut self) -> Self {
        self.snapshot()
    }

    fn set_views_bytes(&mut self, _: u64) {}

    fn snapshot(&self) -> Self {
        self.clone()
    }

    fn for_each(&self, mut f: impl FnMut(&[u8; K], &[u8; V])) -> Result<(), sorted::Error> {
        for (key, value) in &self.rows {
            f(key, value);
        }
        Ok(())
    }

    fn section(&self) -> Vec<u8> {
        self.flushes.to_be_bytes().to_vec()
    }

    fn minimum_bytes(&self, _rows: u64) -> u64 {
        0
    }

    fn set_ram_bytes(&mut self, _ram_bytes: u64) -> Result<(), sorted::Error> {
        Ok(())
    }

    fn committed(&mut self, stored: &[u8]) -> Result<(), sorted::Error> {
        self.committed = stored.to_vec();
        Ok(())
    }
}

type Coins = Memory<36, 20>;
type Balances = Memory<4, 8>;
type Store = CoinStore<Coins, Balances>;

fn empty(budget: u64) -> Store {
    CoinStore::new(Coins::default(), Balances::default(), Height(0), budget).unwrap()
}

/// Outpoints and addresses the tests draw from: few, so that they meet.
const OUTPOINTS: u8 = 48;
const ADDRESSES: u32 = 6;

fn key(n: u8) -> UtxoKey {
    UtxoKey {
        txid: [n / 3; 32],
        vout: u32::from(n % 3),
    }
}

fn coin(addr_id: u32, amount: u64) -> UtxoValue {
    UtxoValue {
        addr_id: AddrId(addr_id),
        amount,
        made: LinksKey {
            height: Height(addr_id),
            tx_index: TxIndex(1),
        },
    }
}

type Unspent = BTreeMap<UtxoKey, UtxoValue>;

/// The coins of each address added up, without the zeros.
fn balances(unspent: &Unspent) -> BTreeMap<AddrId, u64> {
    let mut balances = BTreeMap::new();
    for coin in unspent.values() {
        *balances.entry(coin.addr_id).or_insert(0) += coin.amount;
    }
    balances.retain(|_, balance| *balance != 0);
    balances
}

/// Every coin reads as in `unspent`, and the balance of every address is
/// the sum of its coins.
fn check(store: &Store, unspent: &Unspent) {
    for n in 0..OUTPOINTS {
        assert_eq!(store.get(&key(n)).unwrap(), unspent.get(&key(n)).copied());
    }
    let expected = balances(unspent);
    for addr_id in (0..ADDRESSES).map(AddrId) {
        assert_eq!(
            store.balance(addr_id).unwrap(),
            expected.get(&addr_id).copied().unwrap_or(0)
        );
    }
}

/// The saved tables hold exactly these coins and their sums.
fn check_saved(store: &Store, unspent: &Unspent) {
    let (coins, saved) = store.snapshots();
    let rows: BTreeMap<_, _> = unspent
        .iter()
        .map(|(key, coin)| (key.encode(), coin.encode()))
        .collect();
    assert_eq!(coins.rows, rows);
    let rows: BTreeMap<_, _> = balances(unspent)
        .iter()
        .map(|(addr_id, balance)| (addr_id.encode(), balance.to_be_bytes()))
        .collect();
    assert_eq!(saved.rows, rows);
}

/// What a test does next.
#[derive(Debug, Clone)]
enum Step {
    /// A block: the coins it creates, and for each outpoint drawn, a spend
    /// if it is unspent by then.
    Block {
        created: Vec<(u8, u32, u64)>,
        spent: Vec<u8>,
    },
    Flush,
    /// A save starts, and blocks go on while it is away.
    Freeze,
    /// The save comes back, written or failed.
    Finish {
        fails: bool,
    },
    /// The buffer is lost, and the blocks since the last flush replayed.
    Crash,
}

fn step() -> impl Strategy<Value = Step> {
    let created = prop::collection::vec((0..OUTPOINTS, 0..ADDRESSES, 0..4_u64), 0..6);
    let spent = prop::collection::vec(0..OUTPOINTS, 0..8);
    prop_oneof![
        6 => (created, spent).prop_map(|(created, spent)| Step::Block { created, spent }),
        1 => Just(Step::Flush),
        2 => Just(Step::Freeze),
        2 => any::<bool>().prop_map(|fails| Step::Finish { fails }),
        1 => Just(Step::Crash),
    ]
}

type Block = (Vec<(UtxoKey, UtxoValue)>, Vec<(UtxoKey, UtxoValue)>);

fn apply(store: &mut Store, height: usize, block: &Block) {
    let height = Height(u32::try_from(height).unwrap());
    store.apply(height, &block.0, &block.1).unwrap();
}

/// The save that is away, and the blocks it holds.
type Away = Option<(Save<Coins, Balances>, usize)>;

/// Writes the save that is away, or fails to, and gives it back.
fn finish(store: &mut Store, away: &mut Away, flushed: &mut usize, fails: bool) {
    let Some((mut save, blocks)) = away.take() else {
        return;
    };
    let broken = Arc::clone(&store.snapshots().1.broken);
    broken.store(fails, Ordering::Relaxed);
    assert_eq!(save.write().is_err(), fails);
    broken.store(false, Ordering::Relaxed);
    store.finish(save);
    if !fails {
        *flushed = blocks;
    }
    match store.section() {
        Ok(section) => assert_eq!(section.replay_from.0 as usize, *flushed),
        Err(error) => assert!(fails && matches!(error, Error::Unsaved), "{error}"),
    }
}

/// Runs `steps` with a budget of `bytes`, flushing whenever the buffer is
/// full.
fn run(steps: &[Step], bytes: u64) {
    let mut store = empty(bytes);
    let mut unspent = Unspent::new();
    // The coin log: every block, the flushed ones included.
    let mut log: Vec<Block> = Vec::new();
    let mut flushed = 0;
    let mut away: Away = None;
    // The blocks a failed save holds, which it is tried again with.
    let mut frozen = None;

    for step in steps {
        match step {
            Step::Block { created, spent } => {
                let mut block = Block::default();
                for &(n, addr_id, amount) in created {
                    unspent.entry(key(n)).or_insert_with(|| {
                        block.0.push((key(n), coin(addr_id, amount)));
                        coin(addr_id, amount)
                    });
                }
                for &n in spent {
                    if let Some(coin) = unspent.remove(&key(n)) {
                        block.1.push((key(n), coin));
                    }
                }
                apply(&mut store, log.len(), &block);
                log.push(block);
            }
            Step::Flush => {
                finish(&mut store, &mut away, &mut flushed, false);
                store.flush().unwrap();
                flushed = log.len();
                frozen = None;
            }
            Step::Freeze => {
                if away.is_none() {
                    let blocks = *frozen.get_or_insert(log.len());
                    away = Some((store.freeze().unwrap(), blocks));
                    assert!(matches!(store.freeze(), Err(Error::Saving)));
                }
            }
            Step::Finish { fails } => {
                if away.is_some() && !fails {
                    frozen = None;
                }
                finish(&mut store, &mut away, &mut flushed, *fails);
            }
            Step::Crash => {
                finish(&mut store, &mut away, &mut flushed, false);
                // A failed save has to be done again before the list is
                // written.
                if store.section().is_err() {
                    store.flush().unwrap();
                    flushed = log.len();
                }
                frozen = None;
                let replay_from = store.section().unwrap().replay_from;
                assert_eq!(replay_from.0 as usize, flushed);
                let (coins, saved) = store.into_tables().unwrap();
                store = CoinStore::new(coins, saved, replay_from, bytes).unwrap();
                for (height, block) in log.iter().enumerate().skip(flushed) {
                    apply(&mut store, height, block);
                }
            }
        }
        if store.buffer_bytes() >= store.buffer_room() {
            finish(&mut store, &mut away, &mut flushed, false);
            store.flush().unwrap();
            flushed = log.len();
            frozen = None;
        }
        check(&store, &unspent);
    }

    finish(&mut store, &mut away, &mut flushed, false);
    store.flush().unwrap();
    check_saved(&store, &unspent);
    // One id at a time, and all of them at once.
    store.verify(0).unwrap();
    store.verify(1 << 10).unwrap();
}

proptest! {
    /// Saves, saves running beside later blocks, failed saves and crashes
    /// all read back what the plain maps hold.
    #[test]
    fn any_budget_gives_the_coins_of_a_plain_map(
        steps in prop::collection::vec(step(), 1..60)
    ) {
        run(&steps, buffer_needs(0).min);
    }
}

#[test]
fn a_budget_below_the_minimum_is_refused() {
    let min = buffer_needs(0).min;
    let store = CoinStore::new(Coins::default(), Balances::default(), Height(0), min - 1);

    assert!(matches!(
        store,
        Err(Error::BudgetTooSmall { needed, .. }) if needed == min
    ));
}

#[test]
fn a_refused_change_changes_nothing() {
    let mut store = empty(buffer_needs(0).min);
    store.add(key(1), coin(1, 50)).unwrap();

    for flushed in [false, true] {
        if flushed {
            store.flush().unwrap();
        }
        assert!(matches!(
            store.add(key(1), coin(2, 7)),
            Err(Error::CoinExists(_))
        ));
        assert!(matches!(store.spend(&key(2)), Err(Error::MissingCoin(_))));
        assert!(matches!(
            store.add(key(2), coin(1, u64::MAX)),
            Err(Error::BalanceOverflow(AddrId(1)))
        ));
        assert!(matches!(
            store.apply(Height(1), &[], &[]),
            Err(Error::OutOfOrder { .. })
        ));
        check(&store, &Unspent::from([(key(1), coin(1, 50))]));
    }
}

#[test]
fn a_repeated_coinbase_takes_the_coins_place_and_adds_nothing() {
    let made = |height, tx_index| UtxoValue {
        made: LinksKey {
            height: Height(height),
            tx_index: TxIndex(tx_index),
        },
        ..coin(1, 50)
    };
    let mut store = empty(buffer_needs(0).min);
    store.add(key(1), made(1, 0)).unwrap();

    // Over a coin of the buffer, then over a saved one.
    for (height, flushed) in [(2, false), (3, true)] {
        if flushed {
            store.flush().unwrap();
        }
        store.add(key(1), made(height, 0)).unwrap();
        check(&store, &Unspent::from([(key(1), made(height, 0))]));
    }

    // Only a later coinbase that pays the same may do it.
    let other_amount = UtxoValue {
        amount: 49,
        ..made(4, 0)
    };
    let other_address = UtxoValue {
        addr_id: AddrId(2),
        ..made(4, 0)
    };
    for refused in [
        made(4, 1),
        made(3, 0),
        made(2, 0),
        other_amount,
        other_address,
    ] {
        assert!(matches!(
            store.add(key(1), refused),
            Err(Error::CoinExists(_))
        ));
    }

    store.flush().unwrap();
    check_saved(&store, &Unspent::from([(key(1), made(3, 0))]));
    // Spent once, it is gone, and no older one comes back.
    assert_eq!(store.spend(&key(1)).unwrap(), made(3, 0));
    store.flush().unwrap();
    check(&store, &Unspent::new());
    check_saved(&store, &Unspent::new());
}

#[test]
fn a_block_that_disagrees_with_the_coins_is_an_error() {
    let mut store = empty(buffer_needs(0).min);
    store.add(key(1), coin(1, 50)).unwrap();

    assert!(matches!(
        store.apply(Height(0), &[], &[(key(1), coin(1, 49))]),
        Err(Error::CoinMismatch(_))
    ));
}

/// Saved tables with these rows, which nothing made sure add up.
fn saved(coins: &[(u8, u32, u64)], balances: &[(u32, u64)]) -> Store {
    let mut tables = (Coins::default(), Balances::default());
    for &(n, addr_id, amount) in coins {
        let coin = coin(addr_id, amount);
        tables.0.rows.insert(key(n).encode(), coin.encode());
    }
    for &(addr_id, balance) in balances {
        let row = balance.to_be_bytes();
        tables.1.rows.insert(AddrId(addr_id).encode(), row);
    }
    CoinStore::new(tables.0, tables.1, Height(0), buffer_needs(0).min).unwrap()
}

#[test]
fn verify_finds_the_address_that_does_not_add_up() {
    let coins = [(1, 1, 50), (2, 4, 7)];
    // Too high, too low, missing, and a balance without a coin.
    for (balances, wrong) in [
        (vec![(1, 50), (4, 8)], 4),
        (vec![(1, 49), (4, 7)], 1),
        (vec![(1, 50)], 4),
        (vec![(1, 50), (4, 7), (5, 1)], 5),
    ] {
        let store = saved(&coins, &balances);

        for budget in [0, 1 << 10] {
            assert!(matches!(
                store.verify(budget),
                Err(Error::Unbalanced(AddrId(found))) if found == wrong
            ));
        }
    }

    saved(&coins, &[(1, 50), (4, 7)]).verify(16).unwrap();
}

#[test]
fn a_saved_coin_without_its_balance_cannot_be_spent() {
    let mut store = saved(&[(1, 1, 50)], &[]);

    assert!(matches!(
        store.spend(&key(1)),
        Err(Error::NegativeBalance(AddrId(1)))
    ));
}

#[test]
fn a_flush_that_fails_on_the_second_table_can_be_done_again() {
    let mut store = empty(buffer_needs(0).min);
    let created = [(key(1), coin(1, 50)), (key(2), coin(2, 7))];
    store.apply(Height(0), &created, &[]).unwrap();
    store.flush().unwrap();
    store.apply(Height(1), &[], &created[..1]).unwrap();

    let broken = Arc::clone(&store.snapshots().1.broken);
    broken.store(true, Ordering::Relaxed);
    assert!(matches!(store.flush(), Err(Error::Table(_))));
    assert!(matches!(store.section(), Err(Error::Unsaved)));
    let left: Unspent = created[1..].iter().copied().collect();
    check(&store, &left);

    broken.store(false, Ordering::Relaxed);
    store.flush().unwrap();
    assert_eq!(store.section().unwrap().replay_from, Height(2));
    check_saved(&store, &left);
}

#[test]
fn the_section_names_the_first_block_not_saved() {
    let mut store = empty(buffer_needs(0).min);
    store
        .apply(Height(0), &[(key(1), coin(1, 50))], &[])
        .unwrap();
    assert_eq!(store.section().unwrap().replay_from, Height(0));

    store.flush().unwrap();
    store
        .apply(Height(1), &[], &[(key(1), coin(1, 50))])
        .unwrap();
    let section = store.section().unwrap();
    assert_eq!(section.replay_from, Height(1));
    assert_eq!(
        Section::from_bytes(section.replay_from, &section.to_bytes()).unwrap(),
        section
    );

    store.committed(&section).unwrap();
    for short in [&[][..], &[0, 0, 0, 9, 1]] {
        assert!(matches!(
            Section::from_bytes(Height(0), short),
            Err(Error::Section)
        ));
    }
    let (coins, balances) = store.into_tables().unwrap();
    assert_eq!(coins.committed, section.coins);
    assert_eq!(balances.committed, section.balances);
}

/// A block weighs at most 4,000,000 and an output at least 36.
#[test]
fn the_smallest_buffer_holds_a_block_of_the_largest_size() {
    let mut store = empty(buffer_needs(0).min);
    let created: Vec<_> = (0..4_000_000 / 36_u32)
        .map(|n| {
            let mut txid = [0; 32];
            txid[..4].copy_from_slice(&n.to_be_bytes());
            (UtxoKey { txid, vout: 0 }, coin(n, 1))
        })
        .collect();

    store.apply(Height(0), &created, &[]).unwrap();
    assert!(store.buffer_bytes() <= store.buffer_room());
}
