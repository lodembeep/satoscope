use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::{
    addr_dict::{AddrDictKey, AddrDictValue},
    blocks::{BlockKey, BlockValue},
    links::{LinksEntry, LinksKey, LinksValue},
    threads::{ThreadsKey, ThreadsValue},
    utxo::{UtxoKey, UtxoValue},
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
        first_addr_id: AddrId(77),
    };

    assert_eq!(BlockKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(BlockValue::decode(&value.encode()).unwrap(), value);

    assert_eq!(key.encode().len(), 4);
    assert_eq!(value.encode().len(), 40);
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
    assert_eq!(value.encode().len(), 4);
}

#[test]
fn links_roundtrip() {
    let key = LinksKey {
        height: Height(1000),
        tx_index: TxIndex(5),
    };

    let entry = |addr_id, amount| LinksEntry {
        addr_id: AddrId(addr_id),
        amount,
    };

    let value = LinksValue {
        inputs: vec![entry(42, 1), entry(7, u64::MAX)],
        outputs: vec![entry(1, 0), entry(42, 5_000_000_000), entry(3, 2)],
    };

    let coinbase = LinksValue {
        inputs: vec![],
        outputs: vec![entry(1, 5_000_000_000)],
    };

    let empty = LinksValue {
        inputs: vec![],
        outputs: vec![],
    };

    assert_eq!(LinksKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(key.encode().len(), 8);

    for (value, size) in [(value, 4 + 2 * 12 + 3 * 12), (coinbase, 4 + 12), (empty, 4)] {
        assert_eq!(LinksValue::decode(&value.encode()).unwrap(), value);
        assert_eq!(value.encode().len(), size);
    }
}

#[test]
fn threads_roundtrip() {
    let key = ThreadsKey {
        addr_id: AddrId(42),
        height: Height(1000),
        tx_index: TxIndex(5),
    };

    assert_eq!(ThreadsKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(key.encode().len(), 12);

    for balance in [0, 1, 2_100_000_000_000_000, u64::MAX] {
        let value = ThreadsValue { balance };

        assert_eq!(ThreadsValue::decode(&value.encode()).unwrap(), value);
        assert_eq!(value.encode(), balance.to_be_bytes());
    }
    assert!(ThreadsValue::decode(&[0; 7]).is_err());
    assert!(ThreadsValue::decode(&[0; 9]).is_err());
}

#[test]
fn utxo_value_roundtrip() {
    let value = UtxoValue {
        addr_id: AddrId(0x0102_0304),
        amount: 0x0506_0708_090a_0b0c,
        made: LinksKey {
            height: Height(7),
            tx_index: TxIndex(3),
        },
    };

    assert_eq!(UtxoValue::decode(&value.encode()).unwrap(), value);
    assert_eq!(
        value.encode(),
        [
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0, 0, 0, 7, 0, 0, 0, 3
        ]
    );
    assert!(UtxoValue::decode(&[0; 19]).is_err());
    assert!(UtxoValue::decode(&[0; 21]).is_err());
}

#[test]
fn links_entries_are_the_id_then_the_amount() {
    let value = LinksValue {
        inputs: vec![LinksEntry {
            addr_id: AddrId(1),
            amount: 2,
        }],
        outputs: vec![LinksEntry {
            addr_id: AddrId(3),
            amount: 4,
        }],
    };

    assert_eq!(
        value.encode(),
        [
            [0, 0, 0, 1].as_slice(),
            &[0, 0, 0, 1],
            &[0, 0, 0, 0, 0, 0, 0, 2],
            &[0, 0, 0, 3],
            &[0, 0, 0, 0, 0, 0, 0, 4]
        ]
        .concat()
    );
}

#[test]
fn utxo_key_roundtrip() {
    let key = UtxoKey {
        txid: [7; 32],
        vout: 2,
    };

    assert_eq!(UtxoKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(key.encode().len(), 36);
}

#[test]
fn malformed_links_are_rejected() {
    // Truncated count.
    assert!(LinksValue::decode(&[0; 3]).is_err());
    // One input announced, none present.
    assert!(LinksValue::decode(&[0, 0, 0, 1]).is_err());
    // Largest possible count, no data.
    assert!(LinksValue::decode(&[0xff; 4]).is_err());
    // Partial output.
    assert!(LinksValue::decode(&[0; 4 + 3]).is_err());
    assert!(LinksValue::decode(&[0; 4 + 11]).is_err());
    // A v3 row: one input of 4 bytes.
    assert!(LinksValue::decode(&[0, 0, 0, 1, 0, 0, 0, 9]).is_err());
}

#[test]
fn primitives_use_big_endian() {
    assert_eq!(Height(1000).encode(), [0, 0, 3, 232]);

    assert_eq!(TxIndex(1).encode(), [0, 0, 0, 1]);

    assert_eq!(AddrId(1).encode(), [0, 0, 0, 1]);
}

#[test]
fn invalid_lengths_are_rejected() {
    assert!(AddrId::decode(&[0; 8]).is_err());
    assert!(BlockValue::decode(&[0; 36]).is_err());
    assert!(LinksKey::decode(&[0; 7]).is_err());
    assert!(ThreadsKey::decode(&[0; 11]).is_err());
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

    // Threads of one address are contiguous and in chain order because
    // addr_id, then height, then tx_index lead the byte order.
    #[test]
    fn threads_key_order_matches_numeric_tuple_order(
        a in (0u32..8, any::<u32>(), any::<u32>()),
        b in (0u32..8, any::<u32>(), any::<u32>()),
    ) {
        let key = |(addr_id, height, tx_index)| ThreadsKey {
            addr_id: AddrId(addr_id),
            height: Height(height),
            tx_index: TxIndex(tx_index),
        };

        prop_assert_eq!(key(a).encode().cmp(&key(b).encode()), a.cmp(&b));
        prop_assert_eq!(key(a).cmp(&key(b)), a.cmp(&b));
    }

    #[test]
    fn links_key_order_matches_chain_order(
        a in any::<(u32, u32)>(),
        b in any::<(u32, u32)>(),
    ) {
        let key = |(height, tx_index)| LinksKey {
            height: Height(height),
            tx_index: TxIndex(tx_index),
        };

        prop_assert_eq!(key(a).encode().cmp(&key(b).encode()), a.cmp(&b));
    }

    #[test]
    fn links_values_roundtrip(
        inputs in proptest::collection::vec(any::<(u32, u64)>(), 0..8),
        outputs in proptest::collection::vec(any::<(u32, u64)>(), 0..8),
    ) {
        let entries = |side: Vec<(u32, u64)>| {
            side.into_iter()
                .map(|(addr_id, amount)| LinksEntry { addr_id: AddrId(addr_id), amount })
                .collect()
        };
        let value = LinksValue { inputs: entries(inputs), outputs: entries(outputs) };

        prop_assert_eq!(LinksValue::decode(&value.encode()).unwrap(), value);
    }
}
