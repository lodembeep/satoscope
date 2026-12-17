use codec::primitives::{Height, TxIndex};
use codec::records::addr_out::AddrOutKey;
use codec::records::tx_edges::TxEdgesKey;
use index::addr_dict::AddrDictDb;
use index::addr_out::AddrOutDb;
use index::addr_rev::AddrRevDb;
use index::tx_edges::TxEdgesDb;
use ingest::block_source::{BlockSource, FixtureBlockSource};
use ingest::outputs::{Interner, index_block_outputs};

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/regtest-chain.hex");

#[test]
fn fixture_chain_produces_the_expected_addr_out_rows_and_tx_edges_outputs() {
    let main_dir = tempfile::tempdir().unwrap();
    let main_env = index::open_env(main_dir.path()).unwrap();
    let addr_dict = AddrDictDb::open(&main_env).unwrap();
    let addr_rev = AddrRevDb::open(&main_env).unwrap();
    let addr_out = AddrOutDb::open(&main_env).unwrap();
    let tx_edges = TxEdgesDb::open(&main_env).unwrap();

    let utxo_dir = tempfile::tempdir().unwrap();
    let utxo_env = index::utxo::open_env(utxo_dir.path()).unwrap();
    let utxo = index::utxo::UtxoDb::open(&utxo_env).unwrap();

    let mut interner = Interner::open(&main_env, addr_dict, addr_rev).unwrap();

    let mut source = FixtureBlockSource::open(FIXTURE).unwrap();
    let mut height = 0u32;

    while let Some(block) = source.next_block().unwrap() {
        let mut wtxn = main_env.write_txn().unwrap();
        let mut utxo_wtxn = utxo_env.write_txn().unwrap();

        index_block_outputs(
            &block,
            Height(height),
            &mut interner,
            &addr_out,
            &tx_edges,
            &utxo,
            &mut wtxn,
            &mut utxo_wtxn,
        )
        .unwrap();

        wtxn.commit().unwrap();
        utxo_wtxn.commit().unwrap();

        height += 1;
    }

    let rtxn = main_env.read_txn().unwrap();

    // Every block in the fixture is a single coinbase transaction. Past
    // genesis, segwit is active on regtest, so its outputs are the
    // reward (vout 0) plus a witness commitment (vout 1) - not just one.
    for h in 0..height {
        let edges = tx_edges
            .get(
                &rtxn,
                &TxEdgesKey {
                    height: Height(h),
                    tx_index: TxIndex(0),
                },
            )
            .unwrap()
            .unwrap_or_else(|| panic!("missing tx_edges row at height {h}"));

        assert!(
            edges.inputs.is_empty(),
            "height {h} should have no inputs yet"
        );
        assert!(
            !edges.outputs.is_empty(),
            "height {h} should have at least one output"
        );

        for (vout, &addr_id) in edges.outputs.iter().enumerate() {
            let vout = u32::try_from(vout).unwrap();

            let out = addr_out
                .get(
                    &rtxn,
                    &AddrOutKey {
                        addr_id,
                        height: Height(h),
                        tx_index: TxIndex(0),
                        vout,
                    },
                )
                .unwrap()
                .unwrap_or_else(|| panic!("missing addr_out row at height {h}, vout {vout}"));

            assert!(out.coinbase, "height {h} vout {vout} should be coinbase");
            assert!(
                out.spent_at.is_none(),
                "height {h} vout {vout} should be unspent"
            );
        }
    }
}

#[test]
fn interner_dedupes_repeated_scripts() {
    let main_dir = tempfile::tempdir().unwrap();
    let main_env = index::open_env(main_dir.path()).unwrap();
    let addr_dict = AddrDictDb::open(&main_env).unwrap();
    let addr_rev = AddrRevDb::open(&main_env).unwrap();

    let mut interner = Interner::open(&main_env, addr_dict, addr_rev).unwrap();

    let script_a = b"script a".as_slice();
    let script_b = b"script b".as_slice();

    let mut wtxn = main_env.write_txn().unwrap();

    let a1 = interner.intern(&mut wtxn, script_a).unwrap();
    let b1 = interner.intern(&mut wtxn, script_b).unwrap();
    let a2 = interner.intern(&mut wtxn, script_a).unwrap();

    wtxn.commit().unwrap();

    assert_eq!(a1, a2, "the same script should reuse its addr_id");
    assert_ne!(a1, b1, "different scripts should get different addr_ids");

    // A fresh interner, opened against the same env, should resume the
    // counter rather than reassign an addr_id already on disk.
    let addr_dict = AddrDictDb::open(&main_env).unwrap();
    let addr_rev = AddrRevDb::open(&main_env).unwrap();
    let mut second_interner = Interner::open(&main_env, addr_dict, addr_rev).unwrap();

    let mut wtxn = main_env.write_txn().unwrap();
    let a3 = second_interner.intern(&mut wtxn, script_a).unwrap();
    let c1 = second_interner
        .intern(&mut wtxn, b"script c".as_slice())
        .unwrap();
    wtxn.commit().unwrap();

    assert_eq!(a1, a3, "a script already on disk should keep its addr_id");
    assert_ne!(c1, a1);
    assert_ne!(c1, b1);
}
