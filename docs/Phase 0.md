# Foundation and Storage Design

## 1. Purpose

Satoscope is a Rust workspace. The storage format came first, before ingest,
indexing, queries and the map, to make the data predictable, testable and safe
to change.

## 2. Workspace

| Crate | Responsibility |
|---|---|
| `codec` | Binary encoding and decoding of the records |
| `ingest` | Reads blocks from peers and feeds the index |
| `engine` | The storage engine, over `sorted`, `logs` and `coins` |
| `sorted` | Sorted files that never change, for the tables written at random places |
| `logs` | The data that only grows |
| `coins` | The unspent coins and the balances |
| `query` | Answers questions about addresses |
| `os` | What Linux and Windows do differently |
| `satoscope` | The command line program |
| `satoscope-ui` | The map in a window (it started as `map`) |
| `faults`, `testkit` | For the engine's tests only |

The first index used LMDB, in an `index` crate. That was removed in M4 (#68):
the index is kept by the storage engine (#59, `docs/engine-file-formats.md`).

## 3. Binary codec (`codec`)

The codec crate defines how records are represented on disk.

Its implementation includes:

- Shared primitive types: `Height`, `TxIndex`, `AddrId`, and `Hash32`.
- `Encode` and `Decode` traits.
- `CodecError` for serialization and deserialization failures.
- Dedicated modules for database record definitions.

The record modules are:

- `addr_dict`
- `blocks`
- `links`
- `threads`
- `utxo` (sync state, not part of the index)

Later milestones added `clusters`, `edges`, `flags`, `rollups`, `sources`,
`spends` and `undo` (`docs/database-schema.md`).

The implementation uses explicit binary representations rather than relying on implicit serialization formats.

This gives us control over:

- Field ordering.
- Integer representation.
- Record size.
- Database key ordering.
- Compatibility between application versions.

Integration tests verify encoding and decoding for the record types.

## 4. Database key ordering

The storage engine orders keys lexicographically by their encoded bytes.

This matters because we want related records to be stored contiguously and accessible through range scans.

For fixed-width unsigned integers, big-endian encoding preserves numeric ordering:

`1 < 2 < 10`

becomes the same ordering when comparing their encoded byte sequences.

Composite keys concatenate their encoded components.

For example:

`(addr_id, height, tx_index)`

With fixed-width big-endian components, lexicographical byte ordering matches tuple ordering.

This allows records sharing an address identifier to occupy a contiguous key range.

Property-based tests using `proptest` exercise this ordering relationship over 10,000 generated cases.

## 5. Format versions

The engine writes a version into each of its file formats and refuses one it
cannot read, leaving the folder unchanged (`docs/engine-file-formats.md`).

## 6. Conventions

`rustfmt`, `clippy` and Cargo tests, and Rust documentation comments for public
APIs. The checks to pass are in `README.md`, "Format and lint checks".
