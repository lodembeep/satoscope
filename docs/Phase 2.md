# Indexing Blocks

## 1. Purpose

Phase 2 turns fetched blocks into the index described in
`docs/database-schema.md` (schema v3): `blocks`, `addr_dict`, `links` and
`threads`. It covers issues #11, #12 and #58.

Two rules apply everywhere:

- `OP_RETURN` outputs are not addresses. They get no `addr_id` and appear
  in no table.
- No amounts or balances are stored, in the index or in the UTXO map.

## 2. The UTXO map

An input names the coin it spends (txid, vout), not its address. The UTXO
map bridges that gap: `outpoint -> addr_id`, written when an output is
created and removed when it is spent.

It is sync state, not part of the index, so `index::utxo` gives it its own
LMDB environment with no layout version.

`index::utxo_cache::UtxoCache` sits in front of it. New coins stay in
memory until the next flush, so a coin spent before that never touches
the disk. Spending a coin that is on disk leaves a marker in memory, and
the flush deletes it. The cache counts hits (spent coins found in memory)
and misses (spent coins read from disk).

## 3. Interning scripts

`ingest::indexer::Interner` turns a `scriptPubKey` into its `addr_id`:
hash it with SHA256, look the hash up in `addr_dict`, and if it is new,
store it with the next id. A `HashMap` of scripts already seen in this run
saves repeated lookups.

Ids start at 0 (the genesis address), have no gaps and are never removed,
so the next id is the number of `addr_dict` rows. No counter is stored.

## 4. Indexing a block

`ingest::indexer::Indexer` takes blocks in chain order, genesis first. For
each block it appends the `blocks` row, with the next free id as its
`first addr_id`. Then, for each transaction, inputs first:

- **Inputs** (coinbase excluded): take the coin out of the UTXO map to get
  its address. A coin that is not in the map is an error, never skipped.
- **Outputs** (`OP_RETURN` excluded): intern the script and add the coin
  to the UTXO map.
- Append the `links` row, listing each address once per side.
- Queue one `threads` row per address, even if it is on both sides.

Going one transaction at a time lets a transaction spend the outputs of an
earlier one in the same block.

`Indexer::flush` sorts the queued `threads` rows, writes them, and flushes
the UTXO cache. The two environments are then committed one after the
other. Recovering from a crash between the two commits is issue #13.

## 5. Dev tools

`crates/ingest/examples/index_chain.rs` indexes a live node's whole chain
in batches of 1000 blocks and prints the cache hit rate after each one. It
always starts from genesis, so it needs fresh directories until #13 adds
resume. `crates/index/examples/dump_links.rs` prints the `links` rows.
Commands are in `README.md`.

## 6. Testing

`crates/ingest/tests/indexer.rs` compares every table, row by row, against
small hand-built blocks, since the fixture chain only holds coinbase
transactions: a normal spend, a spend inside the same block, an address
paid twice, an address on both sides, `OP_RETURN` outputs, a coin spent
after it was flushed, a restart, and unknown or already spent coins. The
fixture chain is indexed as well.
