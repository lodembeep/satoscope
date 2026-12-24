//! Checks the saved balances against the saved coins.

use codec::primitives::AddrId;
use codec::records::utxo::UtxoValue;
use codec::traits::Decode;

use sorted::FixedTable;

use crate::Error;

/// Checks that each saved balance is the sum of the saved coins of its
/// address, holding the sums of `width` ids at a time.
pub(crate) fn balances_add_up(
    coins: &impl FixedTable<36, 12>,
    balances: &impl FixedTable<4, 8>,
    width: usize,
) -> Result<(), Error> {
    let mut from = 0_u64;

    loop {
        let mut sums = vec![0_u64; width];
        // Where an id falls in this range, and whether any is above it.
        let mut above = false;
        let mut place = |addr_id: AddrId| {
            let at = u64::from(addr_id.0).checked_sub(from)?;
            let at = usize::try_from(at).unwrap_or(usize::MAX);
            above |= at >= width;
            (at < width).then_some(at)
        };

        let mut wrong = None;
        let mut broken = None;
        coins.for_each(|_, value| match UtxoValue::decode(value) {
            Ok(coin) => {
                if let Some(at) = place(coin.addr_id) {
                    match sums[at].checked_add(coin.amount) {
                        Some(sum) => sums[at] = sum,
                        None => wrong = Some(coin.addr_id),
                    }
                }
            }
            Err(error) => broken = Some(error),
        })?;
        balances.for_each(|key, value| match AddrId::decode(key) {
            Ok(addr_id) => {
                if let Some(at) = place(addr_id) {
                    if sums[at] != u64::from_be_bytes(*value) {
                        wrong = Some(addr_id);
                    }
                    sums[at] = 0;
                }
            }
            Err(error) => broken = Some(error),
        })?;
        if let Some(error) = broken {
            return Err(error.into());
        }

        // What is left are coins of an address without a balance.
        let left = sums
            .iter()
            .position(|&sum| sum != 0)
            .map(|at| AddrId(u32::try_from(from + at as u64).expect("the id of a coin")));
        if let Some(addr_id) = wrong.or(left) {
            return Err(Error::Unbalanced(addr_id));
        }

        if !above {
            return Ok(());
        }
        from += width as u64;
    }
}
