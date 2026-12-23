//! Reads ahead of the writer, so that what it is about to read is already in
//! memory.

use codec::primitives::AddrId;
use codec::records::utxo::{UtxoKey, UtxoValue};
use codec::traits::{Decode, Encode};
use sorted::{AddrDict, Fixed, History, Snapshot};

/// The saved tables, for other threads to read ahead of the writer
/// ([`crate::Engine::lookahead`]): its reads bring into memory what the
/// writer reads a little later.
///
/// What it says is only a hint. It does not see what is not saved yet, may
/// be behind, and says nothing where a read fails. The writer asks the
/// [`crate::Engine`].
///
/// It never makes the writer wait: it takes no lock that the writer waits
/// for. It shares the block indexes and filters of the engine's tables, so
/// it adds none to the RAM. Those of a file that was replaced while it holds
/// it count in the readers' part of the limit ([`crate::ram::Shares::readers`]),
/// and past that part the file reads no more. Such a file also stays on the
/// disk until its last holder is gone, so take a new one every few blocks.
#[derive(Clone)]
pub struct Lookahead {
    history: Snapshot<History>,
    addresses: Snapshot<AddrDict>,
    coins: Snapshot<Fixed<36, 12>>,
    balances: Snapshot<Fixed<4, 8>>,
}

impl Lookahead {
    pub(crate) fn new(
        history: Snapshot<History>,
        addresses: Snapshot<AddrDict>,
        coins: Snapshot<Fixed<36, 12>>,
        balances: Snapshot<Fixed<4, 8>>,
    ) -> Self {
        Self {
            history,
            addresses,
            coins,
            balances,
        }
    }

    /// The `addr_id` of a script hash, if a saved table has it.
    #[must_use]
    pub fn addr_id(&self, script_hash: &[u8; 32]) -> Option<AddrId> {
        let bytes = self.addresses.get(script_hash).ok()??;

        Some(AddrId(u32::from_be_bytes(bytes)))
    }

    /// A coin that was unspent at the last save of the coins.
    #[must_use]
    pub fn coin(&self, key: &UtxoKey) -> Option<UtxoValue> {
        let row = self.coins.get(&key.encode()).ok()??;

        UtxoValue::decode(&row).ok()
    }

    /// Reads what the writer reads of an address that a block names: its
    /// last history row, and its balance, which changes once no reorg can
    /// reach the block.
    pub fn touch(&self, addr_id: AddrId) {
        // A failed read only means the writer reads from the disk.
        let _ = self.history.last(addr_id);
        let _ = self.balances.get(&addr_id.encode());
    }
}
