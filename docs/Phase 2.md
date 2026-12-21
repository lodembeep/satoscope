# Indexing Blocks

## 1. Purpose

Phase 2 turns fetched blocks into the index described in
`docs/database-schema.md` (schema v3): `blocks`, `addr_dict`, `links` and
`threads`. It covers issues #11, #12, #13, #14, #16 and #58, and the dev
tools for the first mainnet sync (#17).

Two rules apply everywhere:

- `OP_RETURN` outputs are not addresses. They get no `addr_id` and appear
  in no table.
- No amounts or balances are stored, in the index or in the UTXO map.

## 2. The UTXO map

An input names the coin it spends (txid, vout), not its address. The UTXO
map bridges that gap: `outpoint -> addr_id`, written when an output is
created and removed when it is spent.

It is sync state, not part of the index, so `index::utxo` gives it its own
LMDB environment. It carries the same layout version as the index, and a
map with another version, or with coins but no version, is rejected.

`index::utxo_cache::UtxoCache` sits in front of it. New coins stay in
memory until the next flush, so a coin spent before that never touches
the disk. Spending a coin that is on disk leaves a marker in memory, and
the flush deletes it. The cache counts hits (spent coins found in memory)
and misses (spent coins read from disk).

## 3. Interning scripts

`ingest::indexer::Interner` turns a `scriptPubKey` into its `addr_id`:
hash it with SHA256, look the hash up in `addr_dict`, and if it is new,
store it with the next id. A cache of recently used scripts saves repeated
lookups. It keeps the last 15 to 29 million scripts, about 1.2 GB, and
drops the ones unused for longest.

Ids start at 0 (the genesis address), have no gaps and are never removed,
so the next id is the number of `addr_dict` rows. No counter is stored.

## 4. Indexing a block

The work is split in two. `ingest::prepare::PreparedBlock::new` does
everything that only needs the CPU: it hashes the block, its txids and its
scripts, and drops `OP_RETURN` outputs. `ingest::indexer::Indexer` then
does everything that needs the databases.

The indexer takes prepared blocks in chain order, genesis first. For each
block it appends the `blocks` row, with the next free id as its
`first addr_id`. Then, for each transaction, inputs first:

- **Inputs** (coinbase excluded): take the coin out of the UTXO map to get
  its address. A coin that is not in the map is an error, never skipped.
- **Outputs**: intern the script and add the coin to the UTXO map.
- Append the `links` row, listing each address once per side.
- Queue one `threads` row per address, even if it is on both sides.

Going one transaction at a time lets a transaction spend the outputs of an
earlier one in the same block.

`Indexer::flush` sorts the queued `threads` rows, writes them, and flushes
the UTXO cache.

## 5. Checkpoints and resume

`ingest::sync::Syncer` commits each time enough transactions are pending.
It counts transactions, not blocks, because early blocks are nearly empty.

- **The index** needs no separate marker: its last `blocks` row is the
  last indexed block, committed together with the rest of its rows.
- **The UTXO map** stores the height of the last block applied to it,
  written in the same transaction as the coins. It exists only for this
  resume.

The two environments cannot commit together, so the index always goes
first. After a crash between the two commits the UTXO map is behind. On
the next start, the missing blocks are fetched again and applied to the
UTXO map only, using the ids already in `addr_dict`.

`Syncer::open` compares the two heights. Equal means nothing to repair, a
lower or missing UTXO height means blocks to replay, and a higher one is
an error, since no crash can cause it.

`Syncer::missing` returns the hashes still to fetch. It refuses to resume
if the last indexed block is not on the node's chain. Rolling back is
issue #15, after the first full sync.

A stop flag is checked between blocks. Once set, the blocks done so far
are committed and the sync returns. A source that is waiting for the node
would delay that, so Ctrl+C also cuts the connection, and
the error this causes is ignored. Without Ctrl+C, 30 seconds of silence
from the node is an error.

`Syncer::run` has three stages, joined by bounded queues of 64 blocks:

1. One thread reads blocks from the source.
2. One thread prepares them on every core with rayon, which keeps their
   order.
3. The calling thread is the only writer, and applies them in height order.

If a stage fails, it drops its end of the queue and the others stop.

## 6. Following the tip

`ingest::follow::follow` catches up with the node, then waits for its block
announcements, on tokio. One connection only listens: it answers pings, and
an `inv` holding a block is a wake-up. Each wake-up starts another
catch-up, over its own connection, which asks for the headers after the
last known block. A missed announcement is therefore harmless.

Everything that touches LMDB is blocking code, run by `spawn_blocking`.

`Config::last_height` limits a run (issue #17). With `Some(n)`, the first
catch-up stops at height `n`, or at the node's tip if that is lower, and
`follow` returns without listening for announcements. With `None` it
follows the tip. Height 0 is the genesis block, so `Some(n)` leaves `n + 1`
rows in `blocks`. A later run with a higher limit, or none, resumes.

- **Lost connection:** retried every second, then caught up. Only the first
  connection has to succeed.
- **Reorg:** if the node's headers do not continue from the last known
  block, following stops with an error and the index is left as it was.
  Rolling back is issue #15.

### Reorgs at the tip

Until #15 exists, a reorg of even one block at the tip stops the follower
for good. The error is `NotOnChain`, it is not a connection error, so it
is not retried, `follow` returns it, and `index_chain` exits. Nothing
restarts it, and nothing is rolled back: the index keeps the blocks it has,
including the ones that left the node's chain. That is acceptable for the
first full sync (#17), but it matters before following the tip on mainnet.

### Peers and verification

Decisions of 2026-12-21:

- **No node of our own.** The project runs none, so a sync reads from
  public mainnet peers. The only source of peers is the DNS seeds in
  Bitcoin Core's chainparams, written into the code. There is no `addr`
  gossip and no other list. The seed operators are mostly Bitcoin Core
  developers, and that trust is accepted. A local node (regtest, or one
  given by address) still works as a single peer.
- **Known, accepted gap: blocks and headers are not verified beyond
  linking.** A header must continue the previous one (see below), but its
  proof of work is not checked, and a block is not checked against the
  merkle root of its header. A peer could therefore send altered
  transactions under a header that links. This was weighed and declined on
  purpose, because of the trust above. It is not planned, and nothing
  should be added for it unasked.
- **Multi-peer download** and **`indicatif` progress bars** (plain lines
  when the output is not a terminal) are approved. Both are on the closed
  list of exceptions in `CLAUDE.md`. This document describes them when the
  code lands.

### Additions beyond issue #16

Issue #16 asked for following the tip. The five items below go beyond its
text. They were kept on purpose (decision of 2026-12-21), because a
follower that runs for days on mainnet needs them. They are the approved
exceptions to "no extra mechanics" in `CLAUDE.md`, and nothing more of the
kind is approved.

- **Reconnect retry, every second.**
  - What: when the listening connection or a catch-up fails in a way that
    connecting again can fix, `follow` reports `Event::Retrying`, drops the
    listener, waits one second and connects again. Only the first
    connection has to succeed. Errors from the databases, from resuming and
    from indexing a bad block are never retried.
  - Why: a node restarts, or a socket dies, and the follower must carry on
    without a person.
  - Where: `RETRY_DELAY` and the `follow` loop, and
    `FollowError::is_connection`, in `crates/ingest/src/follow.rs`.
- **Listener silence limit, 5 minutes.**
  - What: the listening connection reads with a 5 minute timeout. When it
    expires, the connection counts as lost and is retried as above.
  - Why: Bitcoin Core pings every 2 minutes, so 5 minutes of silence means
    the connection is dead, even if the socket does not say so. Without the
    limit, the follower would wait forever for an announcement that cannot
    arrive.
  - Where: `SILENCE_LIMIT` and `listen`, in `crates/ingest/src/follow.rs`.
- **Read timeout on handshake streams, 30 seconds.**
  - What: every stream made by `handshake::connect` has a 30 second read
    timeout. It covers the handshake, header sync and block fetching over
    that stream. A timeout is an I/O error. In `follow` it is retried like
    any lost connection. It is the same 30 seconds of silence that section 5
    mentions.
  - Why: a node that accepts the connection and then says nothing would
    block a blocking read for ever, including the one that must be cut on
    Ctrl+C.
  - Where: `READ_TIMEOUT` and `connect` in `crates/ingest/src/handshake.rs`.
    The listener switches to non-blocking reads after the handshake, so
    only the 5 minute limit applies to it from then on.
- **Header chain validation.**
  - What: `sync_headers` checks that each header's `prev_blockhash` is the
    hash of the header before it, starting from the block it asked after.
    If one does not link, it returns `HeaderSyncError::NotOnChain`. This is
    also how a reorg is noticed: the node's headers no longer continue from
    the last known block. Proof of work is not checked, an accepted gap
    (see "Peers and verification").
  - Why: without it, a reorg or a bad peer would be read as a chain, and
    blocks that do not continue the index would be indexed on top of it.
  - Where: `sync_headers` and `HeaderSyncError::NotOnChain`, in
    `crates/ingest/src/header_sync.rs`.
- **`network` argument of `index_chain`.**
  - What: an optional fifth argument that names the network: `regtest`
    (default), `bitcoin` and so on. It sets the magic and the genesis hash
    passed to `follow`.
  - Why: the example used to be regtest only, and the full mainnet sync
    (#17) needs it to run on mainnet.
  - Where: `crates/ingest/examples/index_chain.rs`. The command is in
    `README.md`.

## 7. Dev tools

`crates/ingest/examples/index_chain.rs` indexes a live node's chain, then
follows the tip. Ctrl+C commits and exits, and running it again resumes.
`crates/index/examples/dump_blocks.rs` and `dump_links.rs` print the
`blocks` and `links` rows. The commands, and how to run a test sync on
mainnet, are in `README.md`.

**Arguments of `index_chain`,** in order, each optional: peer address
(`127.0.0.1:18444`), window (`16`), main db directory (`./satoscope-db`),
UTXO db directory (`./satoscope-utxo-db`), network (`regtest`, mainnet is
`bitcoin`) and last height (none). A later argument needs the ones before
it. The last height maps to `Config::last_height` (section 6).

**Progress lines** come from `follow` as events, and `index_chain` prints
them to stderr, in this order:

- `Connecting to <addr>...`, once at the start.
- `Connected to <user agent>, its tip is at height <n>`, after each
  handshake that starts a catch-up. The height is what the node says.
- `Headers: <height> of <target>`, every 50,000 headers and once at the
  end. On mainnet this phase took about 75 seconds in the first run, and
  nothing is stored yet, so stopping with Ctrl+C then is safe.
- `Blocks: fetched up to height <h>, <n> blocks/s, <x.y> MB/s`, about every
  5 seconds while blocks arrive. The speed averages the whole catch-up,
  from the first block asked for.
- `Indexed up to height <h>, UTXO cache hit rate <r>% (<hits> hits, <misses> misses)`,
  after each commit.
- `Up to date at height <h>`, when the catch-up is done. With a last
  height, `<h>` is that limit or the node's tip if lower.
- `<error>, retrying`, when the connection is lost (section 6).

`dump_blocks` prints each block hash in explorer order, so it can be pasted
into an explorer. The database keeps the raw digest, as the schema says,
which is the same bytes reversed: a stored hash that ends in zeros is the
explorer's hash that starts with them.

The two paths printed at the end, `Main env at` and `UTXO env at`, go to
stdout. That is why a log needs `2>&1 | tee run.log`.

**Test plan for the first mainnet sync (#17).** The syncs are run by hand.
First a run limited to height 10000, then `dump_blocks | wc -l` must
print 10001. If a peer is slow or drops, another address from `getent
ahostsv4 seed.bitcoin.sipa.be` can take over with the same directories,
and the run resumes. Only after that does the full sync run, with no last
height, against public peers from the seeds (section 6).

## 8. Testing

`crates/ingest/tests/indexer.rs` compares every table, row by row, against
small hand-built blocks, since the fixture chain only holds coinbase
transactions: a normal spend, a spend inside the same block, an address
paid twice, an address on both sides, `OP_RETURN` outputs, a coin spent
after it was flushed, a restart, and unknown or already spent coins. The
fixture chain is indexed as well.

`crates/ingest/tests/sync.rs` compares every row of both environments with
an uninterrupted run, after: different batch sizes, clean stops, a crash
between the two commits, and a child process killed with `kill -9` again
and again until it finishes. It also checks that a failing source or a bad
block stops every stage and keeps the earlier commits.

`crates/ingest/tests/follow.rs` follows a small fake node: new blocks must
be indexed within a second, a dropped connection is made again, a reorg
stops with an error, and a last height ends the run at that height, or at
the tip if it is lower. A unit test in `crates/ingest/src/follow.rs`
checks the block counts and heights in the `Fetched` progress events.
