use codec::primitives::{AddrHash, Hash32, Height, TxIndex, TxPos};
use codec::records::addr::{AddrKey, Side};
use codec::records::tx::{TxInput, TxValue};
use index::addr::AddrDb;
use index::open_env;
use index::tx::TxDb;

const ALICE: AddrHash = AddrHash([1; 10]);
const BOB: AddrHash = AddrHash([2; 10]);

fn pos(height: u32, tx_index: u32) -> TxPos {
    TxPos {
        height: Height(height),
        tx_index: TxIndex(tx_index),
    }
}

/// Alice mines a coin in block 1, then pays Bob and herself with it in
/// block 300.
#[test]
fn transactions_can_be_walked_both_ways() {
    let dir = tempfile::tempdir().unwrap();
    let env = open_env(dir.path()).unwrap();
    let txs = TxDb::open(&env).unwrap();
    let addrs = AddrDb::open(&env).unwrap();

    let mined = pos(1, 0);
    let payment = pos(300, 2);

    let mined_tx = TxValue {
        txid: Hash32([10; 32]),
        inputs: vec![],
        outputs: vec![ALICE],
    };

    let payment_tx = TxValue {
        txid: Hash32([11; 32]),
        inputs: vec![TxInput {
            addr: ALICE,
            from: mined,
        }],
        outputs: vec![BOB, ALICE],
    };

    let mut wtxn = env.write_txn().unwrap();

    // Written out of order on purpose: reads must still be in chain order.
    for (pos, tx) in [(payment, &payment_tx), (mined, &mined_tx)] {
        txs.put(&mut wtxn, pos, tx).unwrap();

        for input in &tx.inputs {
            let key = AddrKey {
                addr: input.addr,
                tx: pos,
                side: Side::Out,
            };
            addrs.put(&mut wtxn, &key).unwrap();
        }

        for &addr in &tx.outputs {
            let key = AddrKey {
                addr,
                tx: pos,
                side: Side::In,
            };
            addrs.put(&mut wtxn, &key).unwrap();
            // The same appearance twice is still one row.
            addrs.put(&mut wtxn, &key).unwrap();
        }
    }

    wtxn.commit().unwrap();

    let rtxn = env.read_txn().unwrap();

    let history = |addr| {
        addrs
            .history(&rtxn, addr)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };

    assert_eq!(
        history(ALICE),
        [(mined, Side::In), (payment, Side::In), (payment, Side::Out)]
    );
    assert_eq!(history(BOB), [(payment, Side::In)]);
    assert!(history(AddrHash([3; 10])).is_empty());

    // Back from the payment to where the coin came from.
    let tx = txs.get(&rtxn, payment).unwrap().unwrap();
    assert_eq!(tx, payment_tx);
    assert_eq!(
        txs.get(&rtxn, tx.inputs[0].from).unwrap().unwrap(),
        mined_tx
    );

    assert!(txs.get(&rtxn, pos(2, 0)).unwrap().is_none());
}
