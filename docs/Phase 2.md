# Indexing Blocks

## 1. Purpose

Phase 2 turns fetched blocks into the records described in
`docs/database-schema-v2.md`. It covers the output path (issue #11) and the
input path (issue #12).

Two rules apply everywhere:

- `OP_RETURN` outputs are not addresses. They get no `addr_id` and appear
  in no table.
- No amounts or balances are stored, in the index or in the UTXO map.

## 2. The UTXO map

An input only carries the outpoint (txid, vout) of the output it spends,
not that output's height or tx_index, which is how `addr_out` is keyed.
The UTXO map bridges that gap: `outpoint -> (addr_id, height, tx_index)`,
written when an output is created and removed when it is spent.

It is working state, not part of the index schema, so
`index::utxo` gives it its own LMDB environment with no layout version.

`index::utxo_cache::UtxoCache` sits in front of it. New coins stay in
memory until the next flush, so a coin spent before that never touches
the disk. Spending a coin that is on disk leaves a marker in memory, and
the flush deletes it. The cache counts hits (spent coins found in memory)
and misses (spent coins read from disk).

## 3. Interning scripts

`ingest::indexer::Interner` turns a `scriptPubKey` into a stable
`addr_id`: hash it with SHA256, look the hash up in `addr_dict`, and if it
is new, assign the next `addr_id` and write both `addr_dict` and
`addr_rev`.

- A `HashMap` of scripts already seen in this run saves an LMDB lookup
  for repeated scripts.
- The counter resumes from the last key in `addr_rev`, so no separate
  counter is stored.

## 4. Indexing a block

`ingest::indexer::Indexer` handles one transaction at a time, inputs
first, then outputs. A later transaction in the same block can therefore
spend the outputs of an earlier one.

- **Inputs** (coinbase excluded): take the coin out of the UTXO map, set
  `spent_at` on its `addr_out` row, and add it to the `tx_edges` inputs.
  A coin that is not in the map is an error, never skipped. The old
  `addr_out` row is not read back: an output is a coinbase output exactly
  when its `tx_index` is 0.
- **Outputs** (`OP_RETURN` excluded): intern the script, add the
  `addr_out` row and the UTXO entry, and list the `addr_id` in
  `tx_edges`.

`addr_out` rows are held in a `BTreeMap` and written in key order by
`Indexer::flush`, which also flushes the UTXO cache. A coin created and
spent in the same batch is written once, already spent.

The two environments are committed one after the other. Recovering from a
crash between the two commits is issue #13.

## 5. Dev tools

`crates/ingest/examples/index_chain.rs` runs the whole pipeline against a
live node in batches of 1000 blocks and prints the cache hit rate after
each one. `crates/index/examples/dump_tx_edges.rs` prints the resulting
`tx_edges` rows with each `addr_id` resolved to its script. Commands are
in `README.md`.

## 6. Testing

`crates/ingest/tests/indexer.rs` uses small hand-built blocks for the
spend cases, since the fixture chain only holds coinbase transactions: a
normal spend, a spend inside the same block, one address paid twice in a
transaction, `OP_RETURN` outputs, a coin spent after it was flushed, and
unknown or already spent coins. The fixture chain is indexed as well.
