# P2P Ingest

## 1. Purpose

Phase 1 builds the `ingest` crate: a real connection to a Bitcoin node over
the raw P2P protocol, used to sync block headers and fetch full blocks into
the `index` crate's LMDB databases. Setup and usage commands (the regtest
node, the mining script) live in `README.md`, not here; this document covers
what was built and why.

## 2. `BlockSource`: where blocks come from

`ingest::block_source::BlockSource` is a pull-based trait:

```rust
fn next_block(&mut self) -> Result<Option<bitcoin::Block>, Self::Error>;
```

Downstream code is written generically over `B: BlockSource`, never
`Box<dyn BlockSource>`, so it compiles against the trait alone and runs
against either implementation without change.

Two implementations exist:

- `FixtureBlockSource`, reading a checked-in chain of real regtest blocks
  (`crates/ingest/fixtures/regtest-chain.hex`, one hex-encoded block per
  line, dumped with `scripts/dump-fixture.sh`). Used for tests that need
  real block data without a live node.
- `P2pBlockSource` (section 5), the real network implementation.

## 3. The P2P handshake

`ingest::handshake` performs the `version`/`verack` exchange over any
`Read + Write` stream, not just `TcpStream`, using `rust-bitcoin` for
message encoding. `connect()` is the thin wrapper that dials a real
`TcpStream` and runs the handshake over it.

rust-bitcoin's own decode of a `RawNetworkMessage` does not check the
magic bytes against anything; it just reads whatever four bytes are
there. The handshake validates the peer's magic itself after decoding,
returning a typed `HandshakeError::WrongMagic` (via `thiserror`) on a
mismatch, rather than silently accepting a message meant for a different
network.

## 4. A rust-bitcoin decoding limitation, and how it's worked around

Real peers send other messages immediately after the handshake completes
(`sendheaders`, `sendcmpct`, `ping`, `feefilter`, ...) interleaved with
whatever we actually asked for. The installed version of `rust-bitcoin`
(0.32) does not cleanly decode every one of these message types end to
end; attempting to does not panic, it returns a decode error ("extra
bytes after network message payload").

Since header sync and block fetch only care about one specific message
type each (`headers`, `block`), both read every message by its raw
header and payload bytes first — magic, command string, and the
length-prefixed payload as an opaque blob — and only attempt a full
decode once the command name matches what they are waiting for.
Anything else is skipped without ever being parsed. This sidesteps the
decoding limitation entirely, rather than depending on a library fix or
reimplementing affected message types.

## 5. Header sync into the `blocks` database

`index::blocks::BlocksDb` is a typed handle to the `blocks` LMDB
database (block height to hash and time, per `docs/database-schema-v2.md`).
It owns the database definition and the read/write operations on it.
`index` has no knowledge of P2P or sync logic; it is storage only.

`ingest::header_sync::sync_headers` drives the sync: genesis is written
at height 0 directly (it is already known locally, no round trip
needed), then it loops `getheaders`/`headers` over an already-handshaken
stream, extending the locator with the last header received each time,
until the peer replies with an empty `headers` message. Each batch of up
to 2000 headers is written in one LMDB write transaction, committed
together; a failure partway through a batch aborts that transaction
instead of leaving a partial batch committed.

## 6. Pipelined block fetch

`ingest::fetch::P2pBlockSource` is the P2P `BlockSource` implementation.
Given a list of block hashes (typically read back from `BlocksDb` after
a header sync) and a window size, it keeps up to `window` `getdata`
requests in flight at once, tracked in a `VecDeque`: as each block
arrives, another request is sent immediately to refill the window,
rather than waiting for a reply before asking for the next block.

`crates/ingest/examples/fetch.rs` runs the whole pipeline end to end
against a real node (header sync, then pipelined fetch) and logs
elapsed time and blocks/second.

## 7. Error handling

Each `ingest` module defines its own `thiserror`-derived error enum
(`HandshakeError`, `HeaderSyncError`, `FetchError`), matching the
project's existing convention: libraries define concrete, matchable
error types. The example binaries (`handshake.rs`, `fetch.rs`) use
`anyhow` instead, since application code that just wants to report
failure and exit does not need to distinguish error variants.

## 8. Testing

Every `ingest` module has an offline test that plays a fake peer over
`std::os::unix::net::UnixStream::pair()`, letting tests exercise real
protocol logic (the handshake, header sync's pagination and
"skip-unrelated-messages" behavior, the fetch pipeline's windowing)
deterministically and without any live node or Docker involved.

Each also has an `#[ignore]`d test that runs the same logic against a
real regtest node, run by hand with `--ignored` once `bitcoind` is up
(see `README.md`). These cross-check against the live node rather than
only against each other: the handshake test dials the real node; the
header-sync test compares the final height written against the peer's
own `start_height`, reported during its `version` message; the fetch
test fetches the real chain and logs real throughput.

## 9. Inspecting the `blocks` database

`crates/ingest/examples/fetch.rs` normally opens its LMDB env in a
tempdir, deleted the moment the process exits, since tests and most dev
runs don't need the result to stick around. Passing it a directory as a
third argument keeps the env on disk instead.

`crates/index/examples/dump_blocks.rs` reads a `blocks` database back
and prints every `height: hash` pair it holds, decoded with the same
`codec` types used to write them. It exists purely for eyeballing what
ended up on disk; the generic `mdb_stat`/`mdb_dump` LMDB CLI tools can
also inspect any LMDB file directly, but only as raw hex-escaped bytes,
with no notion of our record formats. Exact commands are in
`README.md`.

## 10. Current status

Phase 1 covers:

- The `BlockSource` trait and its fixture-backed implementation.
- A real P2P handshake, with typed magic validation.
- Header sync of the `blocks` database to the peer's tip.
- Pipelined, windowed block fetch with throughput logging.
- Offline and live-regtest tests for all of the above.
- A dump tool for eyeballing the `blocks` database's contents.

Not yet covered: the output/input ingestion paths that populate
`addr_out`, `addr_rev`, `addr_dict`, and `tx_edges` from fetched blocks
(see `docs/Phase 2.md`), and reorg handling.
