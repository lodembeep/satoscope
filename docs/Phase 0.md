# Foundation and Storage Design

## 1. Purpose

Satoscope is being built as a Rust workspace with a modular architecture.

The initial work establishes the storage foundation before implementing ingestion, indexing logic, querying, and visualization.

The goal is to make the data representation predictable, testable, and safe to evolve.

## 2. Workspace structure

The workspace currently contains five crates:

| Crate | Responsibility |
|---|---|
| `codec` | Binary encoding and decoding of database records |
| `ingest` | Data ingestion |
| `index` | LMDB-backed storage and index management |
| `query` | Query operations |
| `map` | Visualization and map-related functionality |

The `codec` and initial `index` foundations have been implemented. The remaining crates provide the workspace structure for subsequent development.

## 3. Binary codec (`codec`)

The codec crate defines how records are represented on disk.

Its implementation includes:

- Shared primitive types: `Height`, `TxIndex`, `TxPos`, `AddrHash`, and `Hash32`.
- `Encode` and `Decode` traits.
- `CodecError` for serialization and deserialization failures.
- Dedicated modules for database record definitions.

The record modules are:

- `addr`
- `blocks`
- `tx`
- `addr_dict`, `addr_out`, `addr_rev`, `tx_edges`, `txid` (optional tables)

The implementation uses explicit binary representations rather than relying on implicit serialization formats.

This gives us control over:

- Field ordering.
- Integer representation.
- Record size.
- Database key ordering.
- Compatibility between application versions.

Integration tests verify encoding and decoding for the record types.

## 4. Database key ordering

LMDB orders keys lexicographically by their encoded bytes.

This matters because we want related records to be stored contiguously and accessible through range scans.

For fixed-width unsigned integers, big-endian encoding preserves numeric ordering:

`1 < 2 < 10`

becomes the same ordering when comparing their encoded byte sequences.

Composite keys concatenate their encoded components.

For example:

`(address hash, height, tx_index, side)`

With fixed-width components and big-endian integers, lexicographical byte ordering matches tuple ordering.

This allows records sharing an address hash to occupy a contiguous key range.

Property-based tests using `proptest` exercise this ordering relationship over 10,000 generated cases.

## 5. Index storage and layout versioning

The `index` crate uses `heed`, a Rust wrapper around LMDB.

The database has a metadata database containing the layout version.

The current version is defined by:

`LAYOUT_VERSION = 3`

The metadata key is:

`layout_version`

The version is stored as a four-byte big-endian unsigned integer.

### Opening an environment

`open_env()` is responsible for opening the LMDB environment and validating its layout.

Its intended behaviour is:

1. Open the LMDB environment.
2. Open or create the metadata database.
3. Read the stored layout version.
4. Initialize the version for a new environment.
5. Reject an incompatible version.
6. Return the environment only after validation succeeds.

A version mismatch returns the typed error:

`IndexError::LayoutVersionMismatch`

The error contains both the expected and actual versions.

The error message explicitly indicates that a rebuild is required.

### Why versioning matters

Database layouts are part of the application's compatibility contract.

When an incompatible change is introduced, incrementing `LAYOUT_VERSION` ensures that an environment created with a different layout cannot silently be used by the application.

This gives us an explicit mechanism for detecting incompatible storage.

## 6. Error handling

The index crate defines `IndexError`, including:

- `LayoutVersionMismatch`
- `Lmdb`
- `Codec`
- `TableNotBuilt`

This separates application-level compatibility errors from underlying LMDB errors.

Callers can inspect the error variant instead of parsing error messages.

## 7. Testing and quality checks

The following checks have passed during this phase:

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

The codec also has dedicated integration tests and documentation checks.

The index crate has tests covering:

- Initialization of a fresh environment.
- Successful reopening with a matching version.
- Rejection of an incompatible version with a typed error.

## 8. Development conventions

The project uses standard Rust tooling:

- `rustfmt` for formatting.
- `clippy` for static linting.
- Cargo tests for verification.
- Rust documentation comments for public APIs.

Changes should preserve the workspace's lint and formatting requirements.

## 9. Current status

The foundation work establishes:

- The workspace crate structure.
- Shared binary primitives.
- Encoding and decoding traits.
- Database record definitions.
- Property-based key-ordering tests.
- LMDB environment opening.
- Database layout version validation.
- Automated tests and lint checks.

This is foundational work, not the completed application.

The next development stages can build on these contracts without having to redefine the binary storage format or database compatibility mechanism.