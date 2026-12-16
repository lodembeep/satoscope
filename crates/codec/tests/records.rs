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
