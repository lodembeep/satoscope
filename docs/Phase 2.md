# Output Path

## 1. Purpose

Phase 2 starts the actual indexing logic: turning fetched blocks into
the permanent records described in `docs/database-schema.md`. This
first slice (issue #11) covers outputs only — interning scripts, and
writing `addr_out`, the UTXO map, and the outputs half of `tx_edges`.
The input path (issue #12: spending an output, filling in `tx_edges`'
inputs) is separate, later work.

## 2. The UTXO map

An input only carries the outpoint (txid, vout) of the output it
spends — not that output's height or tx_index, which is how `addr_out`
is actually keyed. The UTXO map bridges that gap: `outpoint ->
(addr_id, height, tx_index)`, written here as each output is created,
to be read (and removed) by the input path when that output is later
spent.

It is working state, not part of the schema in `database-schema.md`
(that document is frozen), so `index::utxo` gives it its own LMDB
environment with no layout version of its own, opened with
`index::utxo::open_env`. `index::utxo::UtxoDb` is the typed handle, the
same shape as every other `*Db` type in `index` (`open`/`put`/`get`,
plus `remove` for when issue #12 needs it).

## 3. Interning scripts

`ingest::outputs::Interner` turns a `scriptPubKey` into a stable
`addr_id`: hash it with SHA256, look the hash up in `addr_dict`, and if
it is new, assign the next `addr_id` and write both `addr_dict` (hash
to id) and `addr_rev` (id to the original script).

Two things make repeated interning cheap and safe to resume:

- A `HashMap<[u8; 32], AddrId>` cache of scripts already seen in this
  run, so the same script appearing many times (the same address
  receiving several outputs) costs one LMDB round trip instead of one
  per occurrence.
- The `addr_id` counter resumes from `AddrRevDb::max_addr_id`, rather
  than starting at 0 every run. Since `addr_id` is assigned
  sequentially and used as `addr_rev`'s key, the last key in byte order
  is always the highest `addr_id` ever assigned — no separate counter
  needs to be stored anywhere.

## 4. Indexing a block's outputs

`ingest::outputs::index_block_outputs` processes one block at a given
height: for every output of every transaction, it interns the script,
writes the `addr_out` row (coinbase flag set correctly, `spent_at`
left empty since nothing has spent it yet), and inserts the UTXO map
entry. It also builds the outputs half of that transaction's
`tx_edges` row — every output's `addr_id`, in `vout` order, `OP_RETURN`
included — and writes it with `inputs` left as an empty list.

That empty `inputs` list is intentional, not a placeholder bug: issue
#12 is expected to read this same row back and fill `inputs` in once it
exists. For an actual coinbase transaction, `inputs` stays empty
forever either way, since coinbase inputs do not spend anything.

All of `addr_out` and `tx_edges` are written in one LMDB write
transaction per block (the main index env); the UTXO map, being a
separate environment, is committed in its own transaction alongside it.

## 5. A real-world surprise caught by testing

The first version of the fixture test assumed every block in the
regtest fixture chain was a single coinbase transaction with a single
output. That held for genesis, but segwit is active on regtest from
genesis onward, so every later block's coinbase has a second output: a
witness commitment (`OP_RETURN`, `aa21a9ed...` payload).

A second surprise followed: that commitment script is often *identical*
across many consecutive blocks. This is not an interning bug — a block
containing only a coinbase and no other transactions always commits to
the same all-zero witness root with the same reserved value, so the
commitment script really is byte-identical block after block.
Interning correctly collapses that to a single `addr_id`, same as any
other repeated script.

## 6. Dev tools

`crates/ingest/examples/index_outputs.rs` runs the whole pipeline
against a live node — handshake, header sync, pipelined fetch, then
output indexing for every block fetched — and persists the result.
`crates/index/examples/dump_tx_edges.rs` reads the result back, one
line per `(height, tx_index)` row, with every output (and input, once
issue #12 exists) `addr_id` resolved to its script via `addr_rev` for
legibility. Exact commands are in `README.md`.

## 7. Testing

`crates/ingest/tests/outputs.rs` has two tests:

- One runs the whole pipeline against the checked-in fixture chain
  (real block data, no live node needed, since this is pure data
  transformation with no network I/O) and checks every height's
  `addr_out` rows and `tx_edges` outputs are structurally correct.
- A dedicated `Interner` test, against controlled synthetic scripts
  rather than whatever happens to be in the fixture, checking dedup
  (the same script reuses its `addr_id`) and counter resumption (a
  fresh `Interner` opened against the same env does not reassign an
  `addr_id` already on disk).

## 8. Current status

Phase 2 so far covers:

- The UTXO map, in its own LMDB environment.
- Script interning, with an in-memory cache and a resumable counter.
- `addr_out` and the outputs half of `tx_edges`, written per block.
- Dev tools for running the pipeline against a live node and
  inspecting the result.

Not yet covered: the input path (issue #12) — spending an output,
updating `addr_out`'s `spent_at`, filling in `tx_edges`' inputs, and
removing the UTXO map entry.
