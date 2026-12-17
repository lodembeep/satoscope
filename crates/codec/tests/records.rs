use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::{
    addr_dict::{AddrDictKey, AddrDictValue},
    addr_in::{AddrInKey, AddrInValue},
    addr_out::{AddrOutKey, AddrOutValue},
    addr_rev::{AddrRevKey, AddrRevValue},
    blocks::{BlockKey, BlockValue},
    tx::{TxKey, TxValue},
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

    let value = AddrOutValue { coinbase: true };

    assert_eq!(AddrOutKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(AddrOutValue::decode(&value.encode()).unwrap(), value);

    assert_eq!(key.encode().len(), 20);
    assert_eq!(value.encode().len(), 1);
}

#[test]
fn address_input_roundtrip() {
    let key = AddrInKey {
        addr_id: AddrId(42),
        height: Height(1000),
        tx_index: TxIndex(5),
        vin: 3,
    };

    let value = AddrInValue {
        prev_txid: [11; 32],
        prev_vout: 7,
    };

    assert_eq!(AddrInKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(AddrInValue::decode(&value.encode()).unwrap(), value);

    assert_eq!(key.encode().len(), 20);
    assert_eq!(value.encode().len(), 36);
}

#[test]
fn primitives_use_big_endian() {
    assert_eq!(Height(1000).encode(), vec![0, 0, 3, 232]);

    assert_eq!(TxIndex(1).encode(), vec![0, 0, 0, 1]);

    assert_eq!(AddrId(1).encode(), vec![0, 0, 0, 0, 0, 0, 0, 1]);
}

#[test]
fn invalid_boolean_is_rejected() {
    assert!(AddrOutValue::decode(&[2]).is_err());
}

#[test]
fn invalid_lengths_are_rejected() {
    assert!(BlockValue::decode(&[0; 35]).is_err());
    assert!(TxKey::decode(&[0; 31]).is_err());
    assert!(AddrOutKey::decode(&[0; 19]).is_err());
    assert!(AddrInValue::decode(&[0; 35]).is_err());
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
        addr_id in any::<u64>(),
        height_a in any::<u32>(),
        height_b in any::<u32>(),
        tx_a in any::<u32>(),
        tx_b in any::<u32>(),
        vout_a in any::<u32>(),
        vout_b in any::<u32>(),
    ) {
        use codec::primitives::{AddrId, Height, TxIndex};
        use codec::records::addr_out::AddrOutKey;
        use codec::traits::Encode;

        let a = AddrOutKey {
            addr_id: AddrId(addr_id),
            height: Height(height_a),
            tx_index: TxIndex(tx_a),
            vout: vout_a,
        };

        let b = AddrOutKey {
            addr_id: AddrId(addr_id),
            height: Height(height_b),
            tx_index: TxIndex(tx_b),
            vout: vout_b,
        };

        let encoded_a = a.encode();
        let encoded_b = b.encode();

        prop_assert_eq!(&encoded_a[..8], &encoded_b[..8]);
    }
}
