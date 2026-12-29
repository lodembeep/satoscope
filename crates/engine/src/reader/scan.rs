//! Every row of the reader's tables, the newest blocks laid over what the
//! files hold, to compare a folder with another store (#59).
//!
//! The rows come in key order and are read as they are asked for: nothing
//! beyond what the reader holds already is kept, but the balances of the
//! addresses of the newest blocks.

use std::cmp::Ordering;
use std::iter::Peekable;

use codec::primitives::AddrId;
use codec::records::links::LinksKey;
use codec::records::spends::SpendsKey;
use codec::records::threads::{ThreadsKey, ThreadsValue};
use codec::traits::{Decode, Encode};
use logs::Snapshot;

use super::Reader;
use crate::Error;

/// A coin as the index's table keeps it: its encoded key and value.
type CoinRow = ([u8; 36], [u8; 20]);

/// The last balance of an address of the newest blocks, by encoded
/// `addr_id`.
type NewBalance = ([u8; 4], Option<Option<[u8; 8]>>);

/// The rows of a table in key order with newer rows laid over them: a newer
/// row takes the place of the table's row of the same key, and a newer
/// `None` deletes it.
struct Overlay<K, V, I: Iterator, J: Iterator> {
    table: Peekable<I>,
    newer: Peekable<J>,
    _rows: std::marker::PhantomData<(K, V)>,
}

impl<K, V, E, I, J> Overlay<K, V, I, J>
where
    I: Iterator<Item = Result<(K, V), E>>,
    J: Iterator<Item = (K, Option<V>)>,
{
    fn new(table: I, newer: J) -> Self {
        Self {
            table: table.peekable(),
            newer: newer.peekable(),
            _rows: std::marker::PhantomData,
        }
    }
}

impl<K: Ord, V, E, I, J> Iterator for Overlay<K, V, I, J>
where
    I: Iterator<Item = Result<(K, V), E>>,
    J: Iterator<Item = (K, Option<V>)>,
{
    type Item = Result<(K, V), E>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let order = match (self.table.peek(), self.newer.peek()) {
                (None, None) => return None,
                (Some(Err(_)), _) | (Some(Ok(_)), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(Ok((table, _))), Some((newer, _))) => table.cmp(newer),
            };
            if order == Ordering::Less {
                return self.table.next();
            }
            if order == Ordering::Equal {
                self.table.next();
            }
            if let Some((key, Some(value))) = self.newer.next() {
                return Some(Ok((key, value)));
            }
        }
    }
}

impl Reader {
    /// The logs as this reader has them: blocks, links, new addresses,
    /// coins by block and days.
    #[must_use]
    pub fn logs(&self) -> &Snapshot {
        &self.logs
    }

    /// Every history row, the newest blocks' included, in key order: the
    /// `threads` table of the index.
    ///
    /// # Errors
    ///
    /// Returns an error if a file cannot be read or is damaged, here or as
    /// the rows are read.
    pub fn history_rows(
        &self,
    ) -> Result<impl Iterator<Item = Result<(ThreadsKey, ThreadsValue), Error>> + '_, Error> {
        let table = self.tables.history_view_ref().rows()?;
        let newer = self
            .tables
            .unsaved_rows()
            .map(|(&key, &value)| (key, Some(value)));

        Ok(Overlay::new(table, newer).map(|row| row.map_err(Error::from)))
    }

    /// Every spent coin with its spender, the newest blocks' included, in
    /// key order.
    ///
    /// # Errors
    ///
    /// As [`Reader::history_rows`].
    pub fn spend_rows(
        &self,
    ) -> Result<impl Iterator<Item = Result<(SpendsKey, LinksKey), Error>> + '_, Error> {
        let table = self.tables.spends_view_ref().rows()?;
        let newer = self
            .tables
            .unsaved_spends()
            .map(|(key, spender)| (key.encode(), Some(Some(spender.encode()))));

        Ok(Overlay::new(table, newer).filter_map(|row| match row {
            Ok((key, Some(value))) => Some(
                SpendsKey::decode(&key)
                    .and_then(|key| Ok((key, LinksKey::decode(&value)?)))
                    .map_err(Error::Spend),
            ),
            Ok((_, None)) => None,
            Err(error) => Some(Err(Error::from(error))),
        }))
    }

    /// Every address with its id, the newest blocks' included, by script
    /// hash: the `addr_dict` table of the index.
    ///
    /// # Errors
    ///
    /// As [`Reader::history_rows`].
    pub fn address_rows(
        &self,
    ) -> Result<impl Iterator<Item = Result<([u8; 32], AddrId), Error>> + '_, Error> {
        let table = self.tables.addresses_view_ref().rows()?;
        let newer = self
            .tables
            .unsaved_ids()
            .map(|(&hash, &addr_id)| (hash, Some(Some(addr_id.encode()))));

        Ok(Overlay::new(table, newer).filter_map(|row| match row {
            Ok((hash, Some(id))) => Some(Ok((hash, AddrId(u32::from_be_bytes(id))))),
            Ok((_, None)) => None,
            Err(error) => Some(Err(Error::from(error))),
        }))
    }

    /// Every unspent coin as of the last block, by key, each key and value
    /// as the index's table encodes them: its `utxo` table.
    ///
    /// # Errors
    ///
    /// As [`Reader::history_rows`].
    pub fn coin_rows(&self) -> Result<impl Iterator<Item = Result<CoinRow, Error>> + '_, Error> {
        let table = self.coins.rows()?;
        let newer = self.newer.iter().map(|newer| {
            let coin = newer.coin.map(|coin| Some(coin.encode()));
            (newer.key.encode(), coin)
        });

        Ok(Overlay::new(table, newer).filter_map(|row| match row {
            Ok((key, Some(coin))) => Some(Ok((key, coin))),
            Ok((_, None)) => None,
            Err(error) => Some(Err(Error::from(error))),
        }))
    }

    /// Every address whose balance is not zero, with it, by `addr_id`, read
    /// from the balances table and the newest blocks.
    ///
    /// # Errors
    ///
    /// As [`Reader::history_rows`].
    pub fn balance_rows(
        &self,
    ) -> Result<impl Iterator<Item = Result<(AddrId, u64), Error>> + '_, Error> {
        let table = self.balances.rows()?;
        // The last row of each address of the newest blocks.
        let mut newest: Vec<NewBalance> = Vec::new();
        for (key, value) in self.tables.unsaved_rows() {
            let row = (
                key.addr_id.encode(),
                Some(Some(value.balance.to_be_bytes())),
            );
            match newest.last_mut() {
                Some(last) if last.0 == row.0 => *last = row,
                _ => newest.push(row),
            }
        }

        Ok(
            Overlay::new(table, newest.into_iter()).filter_map(|row| match row {
                Ok((addr_id, Some(balance))) => {
                    let balance = u64::from_be_bytes(balance);
                    (balance != 0).then(|| Ok((AddrId(u32::from_be_bytes(addr_id)), balance)))
                }
                Ok((_, None)) => None,
                Err(error) => Some(Err(Error::from(error))),
            }),
        )
    }
}
