# Foundation and Storage Design

## 1. Purpose

Satoscope is being built as a Rust workspace with a modular architecture.

The initial work establishes the storage foundation before implementing ingestion, indexing logic, querying, and visualization.

The goal is to make the data representation predictable, testable, and safe to evolve.

## 2. Workspace structure

This document records the foundation work. The workspace started with five
crates:

| Crate | Responsibility |
|---|---|
| `codec` | Binary encoding and decoding of database records |
| `ingest` | Data ingestion |
| `query` | Query operations |
| `satoscope-ui` | The map in a window (it started as `map`) |

The `codec` foundation was implemented first. The first index used LMDB, in an
`index` crate. That was removed in M4 (#68): the index is now kept by the
storage engine (#59, `docs/engine-file-formats.md`), in the crates `engine`,
`sorted`, `logs` and `coins`.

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

## 6. Testing and quality checks

The following checks have passed during this phase:

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

The codec also has dedicated integration tests and documentation checks.

## 7. Development conventions

The project uses standard Rust tooling:

- `rustfmt` for formatting.
- `clippy` for static linting.
- Cargo tests for verification.
- Rust documentation comments for public APIs.

Changes should preserve the workspace's lint and formatting requirements.

## 8. Current status

The foundation work establishes:

- The workspace crate structure.
- Shared binary primitives.
- Encoding and decoding traits.
- Database record definitions.
- Property-based key-ordering tests.
- Automated tests and lint checks.

This is foundational work, not the completed application.

The next development stages can build on these contracts without having to redefine the binary storage format or database compatibility mechanism.