use codec::primitives::{AddrHash, Hash32, Height, TxIndex, TxPos};
use codec::records::{
    addr::{AddrKey, Side},
    blocks::{BlockKey, BlockValue},
    tx::{TxInput, TxValue},
};
use codec::traits::{Decode, Encode};
use proptest::prelude::*;

fn pos(height: u32, tx_index: u32) -> TxPos {
    TxPos {
        height: Height(height),
        tx_index: TxIndex(tx_index),
    }
}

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
fn transaction_roundtrip() {
    let input = TxInput {
        addr: AddrHash([1; 10]),
        from: pos(900, 3),
    };

    let value = TxValue {
        txid: Hash32([7; 32]),
        inputs: vec![input, input],
        outputs: vec![AddrHash([2; 10]), AddrHash([3; 10]), AddrHash([4; 10])],
    };

    let coinbase = TxValue {
        txid: Hash32([8; 32]),
        inputs: vec![],
        outputs: vec![AddrHash([5; 10])],
    };

    assert_eq!(TxValue::decode(&value.encode()).unwrap(), value);
    assert_eq!(TxValue::decode(&coinbase.encode()).unwrap(), coinbase);

    assert_eq!(value.encode().len(), 36 + 2 * 18 + 3 * 10);
    assert_eq!(coinbase.encode().len(), 36 + 10);
}

#[test]
fn malformed_transactions_are_rejected() {
    // Truncated head.
    assert!(TxValue::decode(&[0; 35]).is_err());

    // One input announced, none present.
    let mut bytes = [0; 36];
    bytes[35] = 1;
    assert!(TxValue::decode(&bytes).is_err());

    // Largest possible count, no data.
    assert!(TxValue::decode(&[0xff; 36]).is_err());

    // Partial output.
    assert!(TxValue::decode(&[0; 36 + 9]).is_err());
}

#[test]
fn address_key_roundtrip() {
    for side in [Side::In, Side::Out] {
        let key = AddrKey {
            addr: AddrHash([9; 10]),
            tx: pos(1000, 5),
            side,
        };

        assert_eq!(AddrKey::decode(&key.encode()).unwrap(), key);
        assert_eq!(key.encode().len(), 19);
    }
}

#[test]
fn unknown_side_is_rejected() {
    let mut bytes = [0; 19];
    bytes[18] = 2;

    assert!(AddrKey::decode(&bytes).is_err());
}

#[test]
fn primitives_use_big_endian() {
    assert_eq!(Height(1000).encode(), [0, 0, 3, 232]);

    assert_eq!(TxIndex(1).encode(), [0, 0, 0, 1]);

    assert_eq!(pos(1000, 1).encode(), [0, 0, 3, 232, 0, 0, 0, 1]);
}

#[test]
fn address_hash_is_the_start_of_the_digest() {
    let mut digest = [0xff; 32];
    digest[..10].copy_from_slice(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);

    assert_eq!(
        AddrHash::from_digest(digest),
        AddrHash([0, 1, 2, 3, 4, 5, 6, 7, 8, 9])
    );
}

#[test]
fn invalid_lengths_are_rejected() {
    assert!(BlockValue::decode(&[0; 35]).is_err());
    assert!(TxPos::decode(&[0; 7]).is_err());
    assert!(AddrHash::decode(&[0; 11]).is_err());
    assert!(TxInput::decode(&[0; 17]).is_err());
    assert!(AddrKey::decode(&[0; 18]).is_err());
    assert!(Hash32::decode(&[0; 31]).is_err());
    assert!(Hash32::decode(&[0; 33]).is_err());
}

#[test]
fn hash32_roundtrip() {
    let hash = Hash32([42; 32]);

    assert_eq!(Hash32::decode(&hash.encode()).unwrap(), hash);
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 10_000,
        .. ProptestConfig::default()
    })]

    #[test]
    fn tx_key_order_matches_chain_order(
        a in any::<(u32, u32)>(),
        b in any::<(u32, u32)>(),
    ) {
        let byte_order = pos(a.0, a.1).encode().cmp(&pos(b.0, b.1).encode());

        prop_assert_eq!(byte_order, a.cmp(&b));
    }

    #[test]
    fn address_key_order_is_address_then_chain(
        // A small range makes shared addresses and transactions likely.
        a in (0u8..3, 0u32..3, any::<u32>(), any::<bool>()),
        b in (0u8..3, 0u32..3, any::<u32>(), any::<bool>()),
    ) {
        let key = |(addr, height, tx_index, out): (u8, u32, u32, bool)| AddrKey {
            addr: AddrHash([addr; 10]),
            tx: pos(height, tx_index),
            side: if out { Side::Out } else { Side::In },
        };

        prop_assert_eq!(key(a).encode().cmp(&key(b).encode()), a.cmp(&b));
    }
}
