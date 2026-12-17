use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::{
    addr_dict::{AddrDictKey, AddrDictValue},
    addr_out::{AddrOutKey, AddrOutValue, SpentAt},
    addr_rev::{AddrRevKey, AddrRevValue},
    blocks::{BlockKey, BlockValue},
    tx::{TxKey, TxValue},
    tx_edges::{EdgeInput, TxEdgesKey, TxEdgesValue},
};
use codec::traits::{Decode, Encode};
use proptest::prelude::*;

#[test]
fn block_records_roundtrip() {
    let key = BlockKey {
        height: Height(1000),
    };

    let value = BlockValue {
        hash: [42; 32],
        header_time: 1_234_567_890,
    };

    assert_eq!(BlockKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(BlockValue::decode(&value.encode()).unwrap(), value);

    assert_eq!(key.encode().len(), 4);
    assert_eq!(value.encode().len(), 36);
}

#[test]
fn transaction_records_roundtrip() {
    let key = TxKey { txid: [7; 32] };

    let value = TxValue {
        height: Height(1000),
        tx_index: TxIndex(5),
    };

    assert_eq!(TxKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(TxValue::decode(&value.encode()).unwrap(), value);

    assert_eq!(key.encode().len(), 32);
    assert_eq!(value.encode().len(), 8);
}

#[test]
fn address_dictionary_roundtrip() {
    let key = AddrDictKey {
        script_hash: [9; 32],
    };

    let value = AddrDictValue {
        addr_id: AddrId(42),
    };

    assert_eq!(AddrDictKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(AddrDictValue::decode(&value.encode()).unwrap(), value);

    assert_eq!(key.encode().len(), 32);
    assert_eq!(value.encode().len(), 8);
}

#[test]
fn address_reverse_roundtrip() {
    let key = AddrRevKey {
        addr_id: AddrId(42),
    };

    let value = AddrRevValue {
        script_pub_key: vec![0x76, 0xa9, 0x14, 0x88, 0xac],
    };

    assert_eq!(AddrRevKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(AddrRevValue::decode(&value.encode()).unwrap(), value);
}

#[test]
fn address_output_roundtrip() {
    let key = AddrOutKey {
        addr_id: AddrId(42),
        height: Height(1000),
        tx_index: TxIndex(5),
        vout: 2,
    };

    let unspent = AddrOutValue {
        coinbase: true,
        spent_at: None,
    };

    let spent = AddrOutValue {
        coinbase: false,
        spent_at: Some(SpentAt {
            height: Height(1001),
            tx_index: TxIndex(9),
            vin: 4,
        }),
    };

    assert_eq!(AddrOutKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(AddrOutValue::decode(&unspent.encode()).unwrap(), unspent);
    assert_eq!(AddrOutValue::decode(&spent.encode()).unwrap(), spent);

    assert_eq!(key.encode().len(), 20);
    assert_eq!(unspent.encode().len(), 13);
    assert_eq!(spent.encode().len(), 13);
}

#[test]
fn transaction_edges_roundtrip() {
    let key = TxEdgesKey {
        height: Height(1000),
        tx_index: TxIndex(5),
    };

    let input = EdgeInput {
        addr_id: AddrId(42),
        prev_height: Height(900),
        prev_tx_index: TxIndex(3),
        prev_vout: 7,
    };

    let value = TxEdgesValue {
        inputs: vec![input, input],
        outputs: vec![AddrId(1), AddrId(2), AddrId(3)],
    };

    let coinbase = TxEdgesValue {
        inputs: vec![],
        outputs: vec![AddrId(1)],
    };

    assert_eq!(TxEdgesKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(TxEdgesValue::decode(&value.encode()).unwrap(), value);
    assert_eq!(TxEdgesValue::decode(&coinbase.encode()).unwrap(), coinbase);

    assert_eq!(key.encode().len(), 8);
    assert_eq!(value.encode().len(), 4 + 2 * 20 + 3 * 8);
    assert_eq!(coinbase.encode().len(), 4 + 8);
}

#[test]
fn edge_input_matches_addr_out_key() {
    let input = EdgeInput {
        addr_id: AddrId(42),
        prev_height: Height(900),
        prev_tx_index: TxIndex(3),
        prev_vout: 7,
    };

    let key = AddrOutKey {
        addr_id: AddrId(42),
        height: Height(900),
        tx_index: TxIndex(3),
        vout: 7,
    };

    assert_eq!(input.encode(), key.encode());
}

#[test]
fn malformed_transaction_edges_are_rejected() {
    // Truncated count.
    assert!(TxEdgesValue::decode(&[0; 3]).is_err());
    // One input announced, none present.
    assert!(TxEdgesValue::decode(&[0, 0, 0, 1]).is_err());
    // Largest possible count, no data.
    assert!(TxEdgesValue::decode(&[0xff; 4]).is_err());
    // Partial output.
    assert!(TxEdgesValue::decode(&[0; 4 + 7]).is_err());
}

#[test]
fn primitives_use_big_endian() {
    assert_eq!(Height(1000).encode(), [0, 0, 3, 232]);

    assert_eq!(TxIndex(1).encode(), [0, 0, 0, 1]);

    assert_eq!(AddrId(1).encode(), [0, 0, 0, 0, 0, 0, 0, 1]);
}

#[test]
fn invalid_output_flags_are_rejected() {
    let mut bytes = [0; 13];

    // Unknown flag bit.
    bytes[0] = 0b100;
    assert!(AddrOutValue::decode(&bytes).is_err());

    // Spend position on an output flagged as unspent.
    bytes[0] = 0;
    bytes[12] = 1;
    assert!(AddrOutValue::decode(&bytes).is_err());
}

#[test]
fn invalid_lengths_are_rejected() {
    assert!(BlockValue::decode(&[0; 35]).is_err());
    assert!(TxKey::decode(&[0; 31]).is_err());
    assert!(AddrOutKey::decode(&[0; 19]).is_err());
    assert!(AddrOutValue::decode(&[0; 12]).is_err());
    assert!(TxEdgesKey::decode(&[0; 7]).is_err());
}

#[test]
fn hash32_roundtrip() {
    use codec::primitives::Hash32;
    use codec::traits::{Decode, Encode};

    let hash = Hash32([42u8; 32]);

    let encoded = hash.encode();

    assert_eq!(encoded.len(), 32);
    assert_eq!(Hash32::decode(&encoded).unwrap(), hash);
}

#[test]
fn hash32_rejects_invalid_length() {
    use codec::primitives::Hash32;
    use codec::traits::Decode;

    assert!(Hash32::decode(&[0u8; 31]).is_err());
    assert!(Hash32::decode(&[0u8; 33]).is_err());
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 10_000,
        .. ProptestConfig::default()
    })]

    #[test]
    fn addr_out_key_order_matches_numeric_tuple_order(
        a_id in any::<u64>(),
        a_height in any::<u32>(),
        a_tx in any::<u32>(),
        a_vout in any::<u32>(),
        b_id in any::<u64>(),
        b_height in any::<u32>(),
        b_tx in any::<u32>(),
        b_vout in any::<u32>(),
    ) {
        use codec::primitives::{AddrId, Height, TxIndex};
        use codec::records::addr_out::AddrOutKey;
        use codec::traits::Encode;

        let a = AddrOutKey {
            addr_id: AddrId(a_id),
            height: Height(a_height),
            tx_index: TxIndex(a_tx),
            vout: a_vout,
        };

        let b = AddrOutKey {
            addr_id: AddrId(b_id),
            height: Height(b_height),
            tx_index: TxIndex(b_tx),
            vout: b_vout,
        };

        let numeric_order = (a_id, a_height, a_tx, a_vout)
            .cmp(&(b_id, b_height, b_tx, b_vout));

        let byte_order = a.encode().cmp(&b.encode());

        prop_assert_eq!(byte_order, numeric_order);
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 10_000,
        .. ProptestConfig::default()
    })]

    #[test]
    fn addr_out_keys_with_same_addr_id_are_contiguous(
        // A small range makes addr_id collisions between the three keys likely.
        addr_id_a in 0u64..8,
        addr_id_b in 0u64..8,
        addr_id_c in 0u64..8,
        height_a in any::<u32>(),
        height_b in any::<u32>(),
        height_c in any::<u32>(),
        tx_a in any::<u32>(),
        tx_b in any::<u32>(),
        tx_c in any::<u32>(),
        vout_a in any::<u32>(),
        vout_b in any::<u32>(),
        vout_c in any::<u32>(),
    ) {
        use codec::primitives::{AddrId, Height, TxIndex};
        use codec::records::addr_out::AddrOutKey;
        use codec::traits::Encode;

        let key = |addr_id, height, tx_index, vout| AddrOutKey {
            addr_id: AddrId(addr_id),
            height: Height(height),
            tx_index: TxIndex(tx_index),
            vout,
        };

        let mut keys = [
            key(addr_id_a, height_a, tx_a, vout_a),
            key(addr_id_b, height_b, tx_b, vout_b),
            key(addr_id_c, height_c, tx_c, vout_c),
        ];

        keys.sort_by_key(AddrOutKey::encode);

        // If the first and last keys, by encoded byte order, share an
        // addr_id, every key between them (here, the middle one) must too:
        // addr_id is the leading field, so its rows form one contiguous run.
        if keys[0].addr_id == keys[2].addr_id {
            prop_assert_eq!(keys[1].addr_id, keys[0].addr_id);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 10_000,
        .. ProptestConfig::default()
    })]

    #[test]
    fn tx_edges_key_order_matches_chain_order(
        a in any::<(u32, u32)>(),
        b in any::<(u32, u32)>(),
    ) {
        let key = |(height, tx_index)| TxEdgesKey {
            height: Height(height),
            tx_index: TxIndex(tx_index),
        };

        prop_assert_eq!(key(a).encode().cmp(&key(b).encode()), a.cmp(&b));
    }
}
