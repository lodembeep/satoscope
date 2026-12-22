use codec::primitives::{AddrId, Height, TxIndex};
use codec::records::{
    addr_dict::{AddrDictKey, AddrDictValue},
    blocks::{BlockKey, BlockValue},
    links::{LinksKey, LinksValue},
    threads::ThreadsKey,
    utxo::UtxoKey,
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

    let value = LinksValue {
        inputs: vec![AddrId(42), AddrId(7)],
        outputs: vec![AddrId(1), AddrId(42), AddrId(3)],
    };

    let coinbase = LinksValue {
        inputs: vec![],
        outputs: vec![AddrId(1)],
    };

    let empty = LinksValue {
        inputs: vec![],
        outputs: vec![],
    };

    assert_eq!(LinksKey::decode(&key.encode()).unwrap(), key);
    assert_eq!(key.encode().len(), 8);

    for (value, size) in [(value, 4 + 2 * 4 + 3 * 4), (coinbase, 4 + 4), (empty, 4)] {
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
}
