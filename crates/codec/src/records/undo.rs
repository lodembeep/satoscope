//! Undo record of a block: what rolling it back needs and the index lacks.
//!
//! Kept next to the index for the last few blocks only.

use crate::error::CodecError;
use crate::records::utxo::{UtxoKey, UtxoValue};
use crate::traits::{Decode, Encode};

/// Number of blocks, counted back from the last one, that keep an undo
/// record. This is the deepest reorg that can be rolled back.
pub const UNDO_BLOCKS: u32 = 100;

/// What a block changed, beyond its index rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UndoValue {
    /// The `bits` field of the block's header, to weigh its chain against
    /// another one.
    pub bits: u32,

    /// The coins the block created.
    pub created: Vec<UtxoKey>,

    /// The coins the block spent, with their addresses and values.
    pub spent: Vec<(UtxoKey, UtxoValue)>,

    /// The `addr_dict` keys of the addresses first seen in the block, in
    /// `addr_id` order.
    pub new_addresses: Vec<[u8; 32]>,
}

impl Encode for UndoValue {
    type Bytes = Vec<u8>;

    fn encode(&self) -> Self::Bytes {
        let mut bytes = Vec::with_capacity(
            12 + 36 * self.created.len() + 56 * self.spent.len() + 32 * self.new_addresses.len(),
        );

        bytes.extend(self.bits.to_be_bytes());
        bytes.extend(count(self.created.len()));
        for key in &self.created {
            bytes.extend(key.encode());
        }
        bytes.extend(count(self.spent.len()));
        for (key, coin) in &self.spent {
            bytes.extend(key.encode());
            bytes.extend(coin.encode());
        }
        for script_hash in &self.new_addresses {
            bytes.extend(script_hash);
        }

        bytes
    }
}

impl Decode for UndoValue {
    fn decode(bytes: &[u8]) -> Result<Self, CodecError> {
        let mut reader = Reader(bytes);

        let bits = u32::from_be_bytes(reader.take()?);
        let created = (0..u32::from_be_bytes(reader.take()?))
            .map(|_| UtxoKey::decode(&reader.take::<36>()?))
            .collect::<Result<_, _>>()?;
        let spent = (0..u32::from_be_bytes(reader.take()?))
            .map(|_| {
                Ok((
                    UtxoKey::decode(&reader.take::<36>()?)?,
                    UtxoValue::decode(&reader.take::<20>()?)?,
                ))
            })
            .collect::<Result<_, CodecError>>()?;

        let (new_addresses, rest) = reader.0.as_chunks::<32>();
        if !rest.is_empty() {
            return Err(CodecError::InvalidLength {
                expected: reader.0.len() - rest.len(),
                actual: reader.0.len(),
            });
        }
        let new_addresses = new_addresses.to_vec();

        Ok(Self {
            bits,
            created,
            spent,
            new_addresses,
        })
    }
}

fn count(len: usize) -> [u8; 4] {
    u32::try_from(len)
        .expect("a block has fewer than 2^32 coins")
        .to_be_bytes()
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], CodecError> {
        let Some((head, rest)) = self.0.split_first_chunk::<N>() else {
            return Err(CodecError::InvalidLength {
                expected: N,
                actual: self.0.len(),
            });
        };
        self.0 = rest;
        Ok(*head)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives::{AddrId, Height, TxIndex};
    use crate::records::links::LinksKey;

    #[test]
    fn round_trip() {
        let key = |n: u8| UtxoKey {
            txid: [n; 32],
            vout: u32::from(n),
        };
        let undo = UndoValue {
            bits: 0x1d00_ffff,
            created: vec![key(1), key(2)],
            spent: vec![(
                key(3),
                UtxoValue {
                    addr_id: AddrId(7),
                    amount: 5_000_000_000,
                    made: LinksKey {
                        height: Height(4),
                        tx_index: TxIndex(2),
                    },
                },
            )],
            new_addresses: vec![[9; 32], [8; 32]],
        };

        assert_eq!(UndoValue::decode(&undo.encode()), Ok(undo));
        assert_eq!(
            UndoValue::decode(&UndoValue::default().encode()),
            Ok(UndoValue::default())
        );
        assert!(UndoValue::decode(&[0; 11]).is_err());
    }
}
