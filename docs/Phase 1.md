# P2P Ingest

## 1. Purpose

Phase 1 builds the `ingest` crate: a real connection to a Bitcoin peer over
the raw P2P protocol, used to sync block headers and fetch full blocks.
Usage commands, and the regtest fixture used by dev tests, live in
`README.md`, not here; this document covers what was built and why.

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
  real block data without a live peer.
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
header and payload bytes first (magic, command string, and the
length-prefixed payload as an opaque blob), and only attempt a full
decode once the command name matches what they are waiting for.
Anything else is skipped without ever being parsed, with one exception:
block fetch answers a `ping` with its `pong`, since a peer drops a
connection whose pings stay unanswered for 20 minutes, and a download can
last longer than that. This sidesteps the decoding limitation entirely,
rather than depending on a library fix or reimplementing affected message
types.

A failed read says what happened. `FetchError` and `HeaderSyncError` turn
the bare "IO error" of a failed read into one of these, with the same text
in both: `the peer closed the connection`, `the peer stopped sending` (a
timeout), `reading from the peer failed: <kind>` for any other I/O error,
and `could not decode message: <error>` when the bytes were read but are
wrong.

## 5. Header sync

`ingest::header_sync::sync_headers` appends the hash of every block to a
list that starts with a known block, in chain order. If the list starts
with the genesis block, a hash's position is its height. The hashes are
added after each reply, so they stay if a later reply fails. It
loops `getheaders`/`headers` over an already-handshaken stream, asking
from the last header received each time, until the peer replies with an
empty `headers` message. Each header must link to the one before it, see
`docs/Phase 2.md`, section 6.

It does not write to the `blocks` table. A `blocks` row holds the block's
first `addr_id`, which is only known when the block is indexed, so the
indexer writes it (see `docs/Phase 2.md`). The hashes stay in memory: at
32 bytes each, that is about 30 MB for mainnet.

## 6. Pipelined block fetch

`ingest::fetch::P2pBlockSource` is the P2P `BlockSource` implementation.
Given a list of block hashes (from a header sync) and a window size, it keeps up to `window` `getdata`
requests in flight at once, tracked in a `VecDeque`: as each block
arrives, another request is sent immediately to refill the window,
rather than waiting for a reply before asking for the next block.

`crates/ingest/examples/fetch.rs` runs the whole pipeline end to end
against a real peer (header sync, then pipelined fetch) and logs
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
deterministically and without any live peer or Docker involved.

Each also has an `#[ignore]`d test that runs the same logic against a
real regtest peer, run by hand with `--ignored` once the regtest fixture
is up (see `README.md`, "Dev tests"). These cross-check against the live
peer rather than only against each other: the handshake test dials the
real peer; the
header-sync test compares the final height against the peer's
own `start_height`, reported during its `version` message; the fetch
test fetches the real chain and logs real throughput.

## 9. Inspecting the `blocks` database

`crates/index/examples/dump_blocks.rs` prints every `blocks` row, decoded
with the same `codec` types used to write it. The generic
`mdb_stat`/`mdb_dump` LMDB tools can also inspect any LMDB file, but only
as raw bytes. Exact commands are in `README.md`.

## 10. Current status

Phase 1 covers:

- The `BlockSource` trait and its fixture-backed implementation.
- A real P2P handshake, with typed magic validation.
- Header sync up to the peer's tip.
- Pipelined, windowed block fetch with throughput logging.
- Offline and live-regtest tests for all of the above.
- A dump tool for eyeballing the `blocks` database's contents.

Turning blocks into index rows is covered in `docs/Phase 2.md`.
