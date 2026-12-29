# Indexing Blocks

## 1. Purpose

Phase 2 turns fetched blocks into the index described in
`docs/database-schema.md` (schema v5): `blocks`, `addr_dict`, `links`,
`sources`, `threads` and `spends`, and the day counts (`day_rollups`, section 4). The storage engine
(#59) keeps them in its folder, described in `docs/engine-file-formats.md`.
This document covers issues #11, #12, #13, #14, #15, #16 and #58, the day
rollups of #23, and the dev tools for the mainnet sync (#17).

The index was first built on LMDB. That was removed in M4 (#68), and the
engine is the only index.

A fast and solid sync with minimal data comes first. Range and fast scan modes
and other toggles come after.

Two rules apply everywhere:

- `OP_RETURN` outputs are not addresses. They get no `addr_id` and appear
  in no table.
- Amounts and balances are stored (schema v4, approved on 2026-12-22): the
  amount of each address per transaction in `links`, its balance after the
  transaction in `threads`, and the value of each coin with the unspent coins
  and in the coin log. Fees and the amounts of `OP_RETURN` outputs are not
  stored.

## 2. The unspent coins

An input names the coin it spends (txid, vout), not its address. The engine
keeps the unspent coins to bridge that gap: `outpoint -> addr_id, value and
maker`, the transaction that made the coin (20 bytes), added when an output is created and removed when it is spent. The
value is what the input then brings to its address. The coins of blocks out of
reach of a reorg are in sorted files (`docs/engine-file-formats.md`, section
4), the newer ones are in memory, and the coin log holds what each block
created and spent, so that a reorg can undo it and opening the folder can
replay it. An input whose coin is not there is an error, never skipped.

**Following coins (decided on 2026-12-29).** For each transaction the writer
also keeps the coins it spends, with where each was made (`sources`, in
`sources.log`), and for each spent coin where it was spent (`spends`, a
sorted table). So a walk can go back and forward from transaction to
transaction. The rows are in `docs/database-schema.md`, and the files in
`docs/engine-file-formats.md`. A folder made before this is refused: sync
from block 0 into a new one.

## 3. Interning scripts

The writer (`crates/ingest/src/engine_store.rs`) turns a `scriptPubKey` into
its `addr_id`: it is hashed with SHA256, the hash is looked up in the engine,
and if it is new it gets the next id. A cache of recently used scripts
(`crates/ingest/src/script_cache.rs`) saves repeated lookups. It keeps two
generations of scripts and drops the older one when the newer is full, so the
ones unused for longest go first. It is emptied after a reorg, since the ids
of the addresses that went are handed out again.

Ids start at 0 (the genesis address) and have no gaps, so the next id is
the number of addresses. Nothing removes an id except a reorg (#15), which
gives back the ids of the blocks it removes, see `docs/database-schema.md`
and "Reorgs and rollback" in section 6.

**Memory.** The limit entered at the start (the memory argument, or
`memory_gb`) is the limit of the whole run. It is not a fixed number anywhere:
42 is only an example value. `engine::ram::split` divides it between the
engine's parts, the queues between the stages, the download and the address
cache (`docs/engine-file-formats.md`, section 9). The engine shares it again
at each save, so the queues and the cache are resized while the run goes on.
The cache is made smaller at once, and larger only if a generation fits in
nine tenths of its share.

- **Refusals,** approved on 2026-12-23, made before any work
  (`crates/ingest/src/memory.rs`): a limit under `MIN_GB`, 1, with `<n> GB of
  memory is too little: the sync needs at least <m> MB, so 1 GB or more`; a
  number of transactions per save that does not fit, with `<t> transactions
  per save do not fit in <n> GB of memory: the largest that fits is <k>`; and
  a limit over the machine's memory, asked of the system (`crates/os`), with `<n> GB
  of memory is more than this machine's <m> GB`. The engine also refuses, as
  it opens, a limit too small for what its folder holds.
- **The save size** is 200,000 transactions, or fewer when the limit is
  small, unless one is entered (section 7).
- **The prices behind these figures**, per transaction, input and output of a
  save (`crates/ingest/src/memory.rs`), decide the refusals and the default
  save size. They were measured on 2026-12-23 on the LMDB index, which the
  engine replaced, and have not been measured again on the engine.

## 4. Indexing a block

The work is split in two. `ingest::prepare::PreparedBlock::new` does
everything that only needs the CPU: it hashes the block, its txids and its
scripts, takes the value of each output, and drops `OP_RETURN` outputs. The
writer then does everything that needs the engine.

The writer takes prepared blocks in chain order, genesis first. For each
transaction, inputs first:

- **Inputs** (coinbase excluded): take the unspent coin to get its address,
  its value and its maker, the transaction that made it. A coin that is not
  there is an error, never skipped. The values
  of the coins of one address are summed.
- **Outputs**: intern the script and add the coin, with its value. The values
  of the outputs of one address are summed.
- Add the `links` row, listing each address once per side, each with its
  summed amount, and the `sources` row, with the maker of each coin spent.

Going one transaction at a time lets a transaction spend the outputs of an
earlier one in the same block. `Engine::append` then takes the whole block and
works out the `threads` rows: one row per address, even if it is on both
sides, with the address's balance after the transaction: its balance before,
plus what it received, minus what it sent. It also works out the `spends`
rows, one for each coin spent. The addition comes first, so that
spending what the same transaction pays back never looks negative. A balance
that would go below zero, or past a u64, stops the run with an error that
names the block and the `addr_id`. There is no separate balance table in the
schema.

**A repeated coinbase.** A coinbase can repeat the txid of an earlier one
whose coins are still unspent, which happened twice in Bitcoin's history.
It is told by its coin already being there, not by its height. As in Bitcoin
Core, the new coin takes the earlier one's place: the address and value are
the same, and its maker is the later coinbase. The earlier coin can never
be spent now, so it counts as spent by this transaction: it is the
transaction's input in `links`, with its address and amount, and it is taken
from the balance. The balance after the block comes out unchanged. These two
are the only coinbases with input entries in `links`, so an empty input side
is not the test for a coinbase.

**The genesis coin.** The genesis block is indexed like any other, so its
coin is among the unspent coins and counts in its address's balance, though it
can never be spent. Bitcoin Core's own coin set leaves it out. That is the one
known difference between ours and Bitcoin's, besides one more that is
possible: Core also leaves out any output script over 10,000 bytes, and
satoscope keeps it. Nobody has scanned real blocks for such a script.

**Day rollups (#23).** `day_rollups` counts, per address and UTC day, the
transactions it was an input of and an output of (counts only, no amounts).
The rules are in `docs/database-schema.md`, section "day_rollups". The engine
counts a block once no reorg can reach it, gives it its day (the UTC day of
its header time, never before the day of the block before it,
`Day::of_block`), and closes a day as soon as a block of a later day is
counted. So the daily counts always end about 100 blocks, and up to a day,
behind the newest block. A closed day is written on a thread of its own
(`crates/engine/src/days.rs`) while blocks go on being appended, and the next
save commits it. A run that reached its last height waits for the closed days
to be written.

**Weeks, months and years (#24).** They are not stored. They are summed from
the days when asked (`engine::days::bucket`), and the result says whether the
bucket is complete. Weeks start on Monday and a bucket is named by its first
day. The rules are in `docs/database-schema.md`, section "Weeks, months and
years".

**Miner tags (#26).** With the counts of a day, the engine writes the
addresses that its coinbases (`tx_index` 0) paid. They share the delay of the
counts, so no reorg reaches them. See `docs/database-schema.md`, section
"addr_flags".

**Edges (#25).** With the counts, the engine also writes the links between
addresses of each day. The rules (what a self link is, `MAX_EDGE_PAIRS` =
10,000, the big transactions) are in `docs/database-schema.md`, section
"day_edges and big_edge_txs". A day's links are written a slice of input
addresses at a time, each within its share of the limit (at least 20 MB), so a
busy day never has to fit in RAM.

**Clusters (#27, #28, #29).** The addresses that were spent together are
grouped as a batch job, on a thread of its own, from the saved blocks up to
101 below the tip, so that no reorg reaches a grouping. The files are in
`docs/engine-file-formats.md`, section 4.1, and the rules in
`docs/database-schema.md`, section "addr_clusters, cluster_members and
cluster_day_rollups".

- **When it runs.** At the end of a run that reached its last height, and
  with `satoscope regroup` (section 7). A run stopped before that height,
  such as with Ctrl+C, keeps the groups it had. A run that follows the tip
  never groups.
- **What it prints.** `Clusters: grouped up to block <h>, <n> likely CoinJoins
  left out (at least <m> input addresses and outputs of one value)` after a
  new grouping, `<m>` being the CoinJoin limit it used, `Clusters: already
  grouped up to block <h>` when the grouping was already current, or
  `Clusters: the chain is too short to group` when no block is 101 below the
  tip.
- **Memory.** A grouping borrows from the address cache: about 4 bytes and one
  bit for each address, and 6 MB more. If that does not fit, it is refused
  saying how much is missing, and the old groups stay.
- **The CoinJoin rule (#28).** A transaction joins no addresses if it is a
  likely CoinJoin: at least N distinct input addresses and at least N
  outputs of the same amount (`crates/codec/src/coinjoin.rs`,
  `is_likely_coinjoin`). It is still indexed and counted like any other
  transaction. A grouping records the version of the rule (`FILTER_VERSION`,
  1), which is raised with any change to it. Known limit: `links` merges
  several equal outputs to one address into one, so they count once, and such
  a transaction is missed and not skipped wrongly.
- **The CoinJoin limit N (#22).** Decided on 2026-12-23: it must be
  configurable, with 5 as the default. A value under 2 is refused, since every
  transaction would be a CoinJoin. It is stored with the grouping, and a run
  keeps the stored one: only `regroup` changes it, from the saved blocks, with
  no new sync.
- **What each group did each day (#29).** A grouping also counts the
  transactions of each group of two or more on each day, up to the last day
  that both the grouping and the daily counts cover. A transaction counts once
  per group and side, CoinJoins included.

## 5. Checkpoints and resume

The writer asks for a save every time enough transactions are appended
(section 7). It counts transactions, not blocks, because early blocks are
nearly empty. A save runs on a thread of its own and never stops the appends
unless a buffer is full (`docs/engine-file-formats.md`, section 5.1). It has
one commit point, the rename of the engine's list, so there is nothing to
repair between two stores.

Opening the folder cuts the logs back to the list and makes the newest blocks
again from the logs (section 5.3 of the same document). `follow_engine` then
reads the hashes of the indexed blocks and asks the peers for the headers
after the last one. If the peer's chain cannot continue from it, the run stops
with `could not sync headers: the peer's chain does not continue from block
<hash>` (`HeaderSyncError::NotOnChain`, not retried). This is what a folder of
another chain gives. When the peer's chain has more work, the index is rolled
back first (section 6, "Reorgs and rollback").

A stop flag is checked between blocks. Once set, what was appended is saved
and the run returns. A source that is waiting for a peer would delay that, so
asking to stop also cuts the connection, and the error this causes is ignored.
Otherwise 30 seconds of silence from the peer is an error.

A catch-up has four stages, joined by bounded queues, each with a budget of
bytes from the split (`budget::channel`, #60): a block enters while it fits,
and always when nothing is held, so one block of any size still moves.

1. One thread reads blocks from the source.
2. One thread prepares them on every core with rayon, which keeps their
   order.
3. One thread looks up, ahead of the writer, the scripts and the spent coins
   of up to 8 blocks together, on every core, and then touches what the engine
   holds about the addresses it found. The results are thrown away: it only
   brings files into memory, and the writer asks the engine for its answers. A
   failed lookup only means that the writer reads from the disk.
4. The calling thread is the only writer, and appends them in height order.

The writer keeps what it is doing in a few atomic counters (`Writing`): the
height of its block, the block's number of transactions, how many are indexed,
whether a save is being waited for, and how long the last save took.
`follow_engine` reads them for the `Indexing` progress event (section 7).

If a stage fails, it drops its end of the queue and the others stop.

## 6. Following the tip

`ingest::follow::follow_engine` catches up with its peer, then waits for its block
announcements, on tokio. One connection only listens: it answers pings, and
an `inv` holding a block is a wake-up. Each wake-up starts another
catch-up, over its own connection, which asks for the headers after the
last known block. A missed announcement is therefore harmless. A start does
the same, from the last indexed block (see "Slow header peer").

Everything that touches the engine's folder is blocking code, run by
`spawn_blocking`.

`Config::last_height` limits a run (issue #17). With `Some(n)`, the first
catch-up stops at height `n`, or at the peer's tip if that is lower, and
`follow_engine` returns without listening for announcements. With `None` it
follows the tip. Height 0 is the genesis block, so `Some(n)` leaves `n + 1`
blocks. A later run with a higher limit, or none, resumes.

- **Lost connection:** retried every second, then caught up. With a single
  peer, the first connection has to succeed. With several, a failure at
  any time moves on to the next peer (see "Several peers").
- **Reorg:** if the peer's headers leave the chain we know and its chain
  has more work, the blocks that left are rolled back and the new ones are
  indexed. See "Reorgs and rollback".

### Reorgs and rollback

Issue #15. The network has no message for a reorg. One shows up as headers
from the peer that leave the chain we know, so that is how it is noticed.

- **Finding the fork.** `getheaders` sends a block locator like Bitcoin
  Core's: the last 10 hashes one by one, then further and further back, then
  the genesis. A peer answers from the newest of them that is on its chain,
  so after a reorg its reply starts right after the fork. If the first
  header continues a block we know but not the last one, `sync_headers`
  returns `HeaderSyncError::Fork` and `follow_engine` swaps the peer's branch into
  its list of hashes. The store then walks back from the tip to the last
  indexed block that is on that chain (`fork` in
  `crates/ingest/src/engine_store.rs`).
- **Does the index follow?** Only if the peer's branch has more work. The
  work of each header comes from its `bits`. The work of the indexed blocks
  that left the chain is the sum of the `bits` kept in the logs, counted down
  from the last block for at most 100 blocks. The fork is found at any depth,
  so a peer that is on our chain but far behind (more than 100 blocks, say) is
  weighed like any other. With less or equal work, at any depth, the run fails
  with `LessWork`, which counts as a connection error: it prints `the peer is
  on a chain with less work than ours, retrying` and the next peer is tried,
  with the index untouched. With more work, the blocks that left the chain are
  rolled back, `Event::RolledBack` is reported, and the new blocks are indexed
  as usual.
- **Rolling back** is `Engine::cut_to`: it renames a new list, the one commit
  point, then cuts the logs (`docs/engine-file-formats.md`, section 5.2). The
  blocks of the last 100 (`UNDO_BLOCKS`) can be undone, since the coin log has
  what each one created and spent. Balances need nothing more: an address's
  balance is its last `threads` row, so once the rows of the removed blocks
  are gone, every balance is the one it had at the new tip. The day counts
  never cover a block that can be rolled back, and the groups stop 101 blocks
  below the tip, so neither is touched.
- **Ids are given back.** The address ids of the removed blocks are handed
  out again by the next blocks, so ids keep following chain order and the
  next id is again the number of addresses (see `docs/database-schema.md`).
- **Too deep.** Only a branch with more work than ours whose fork is further
  back than the last 100 blocks fails with `RollbackError::TooDeep`: `could
  not roll back: block N cannot be rolled back: only the last 100 blocks can`
  (`FollowError::Rollback`). It is not a connection error, so the run ends and
  `satoscope sync` exits with nothing changed. A branch with no more work is
  skipped at any depth. One limit: our side of the work comparison counts only
  the last 100 blocks. So a competing branch that forks more than 100 blocks
  back can stop the follower with `TooDeep` even if its work is less than that
  of our whole branch above the fork.
- **`NotOnChain`** now means only that the peer's headers do not link to
  each other, or start from a block we do not know at all. It is still not
  retried and still stops following.

### Peers and verification

Decisions of 2026-12-21:

- **No node.** Satoscope never needs or suggests running one (hard rule in
  `CLAUDE.md`), so a sync reads from public mainnet peers. The only source of peers is the DNS seeds in
  Bitcoin Core's chainparams, written into the code. There is no `addr`
  gossip and no other list. The seed operators are mostly Bitcoin Core
  developers, and that trust is accepted. A single address still works
  as one peer, as a debugging option only.
- **Known, accepted gap: blocks and headers are not verified beyond linking.**
  A header must continue the previous one (see below), but its proof of work
  is not checked, and a block is not checked against the merkle root of its
  header. A peer could therefore send altered transactions under a header that
  links. This was weighed and declined on purpose, because of the trust above,
  and on 2026-12-22 both checks were postponed again, at a known cost. Nothing
  should be added for them unasked.
- **What the gap means for rollback.** The work of a peer's branch is read
  from the `bits` of its headers, and those are not checked against their
  hashes. Until proof of work is checked, a peer that lies about the work
  of its chain could make `follow_engine` replace up to the last 100 indexed
  blocks with blocks that are not real. This is accepted for now.
- **Multi-peer download** and **`indicatif` progress bars** (plain lines
  when the output is not a terminal) are approved. Both are on the closed
  list of exceptions (section 9), and are described below and in
  section 7.

### Several peers

`Config::peers` holds the addresses to use. With one, the sync is as
before: one connection, with `Config::window` block requests in flight.
With several, `follow_engine` downloads blocks from many at once. The code is in
`crates/ingest/src/peers.rs`, `multi_fetch.rs` and `follow.rs`.

- **Finding peers.** `peers::from_dns_seeds` asks the seven mainnet DNS
  seeds of Bitcoin Core v32.1 (`src/kernel/chainparams.cpp`, listed in
  `peers.rs`) for addresses, port 8333. It takes them in turn from each
  seed, so that no seed supplies all the first peers, and drops duplicates.
  A seed that does not answer is skipped. If none answers, `satoscope sync`
  stops with an error. There is no other source. `satoscope sync` uses it when
  its address is `seeds`, on mainnet only.

  Do not confuse the two numbers. The 7 DNS seeds are host names that are
  asked once for addresses, and each answers with a few dozen of them, so
  the run knows many more peers than it connects to. The download starts
  with 100 connected at the same time, or the number entered, and never goes
  below it, see "Peer speed". The seeds themselves are only asked for
  addresses, not connected to.
- **Chunks.** `multi_fetch::MultiPeerSource` cuts the blocks to fetch into
  chunks of consecutive ones. A chunk of a peer with no known speed aims at
  just enough blocks to reach 100 kB, which measures it (see "Peer speed"),
  and never at more than about 1 MB, going by a moving average of the size of
  recent blocks: up to 16 small blocks (16 is Bitcoin Core's limit per peer),
  or a single big one, so that a big block does not wait behind 15 others on
  one slow peer. A peer with a speed gets what it sends in about 5 seconds
  (`CHUNK_TIME`), from 1 to 16 blocks, so a slow peer holds one block and
  never a minute of them (`3e09660`; the
  finer mechanics were approved on 2026-12-29). Until a block has arrived and
  said how large blocks are (`1795e00`), a chunk is one block. Each worker has
  one peer and one chunk at a time. Blocks are handed out ahead of the next
  block the indexer needs up to a window of 250, or two chunks of 16 for each
  peer if that is more (`BLOCKS_AHEAD`), so that every peer has work, and
  `follow_engine` also gives the download a share of bytes from the split. A worker
  at work counts as its chunk at the size expected from the recent blocks (a
  moving average), decoded (`DECODED` times its size), so with more peers, or
  a smaller share, the chunks get shorter. A peer says how large a block is
  before it sends it, and that block then counts at its own size. If it does
  not fit the share, the peer keeps its connection and waits, before the block
  is read, until the indexer has taken blocks and it fits (it looks again at
  least every second, `ROOM_WAIT`, `fa37078`). Before `fa37078` the peer was
  dropped (`FetchError::NoRoom`) and asked again half a second later: 1,923
  requests for 192 blocks, with 100 peers and a share of 500 MB, in a test.
  The time waited counts neither against the peer's speed nor against the
  slowness of the chunk, and a wait counts as a full queue for the rule that
  steers the number of peers (see "Peer speed"). The connection is closed only
  if the download is closed or another worker has the chunk. The chunk the
  indexer needs next always fits, or the download could stop, and the share is
  also checked for an abandoned chunk. So memory stays bounded, though a peer
  can send 4 MB for any header, the merkle root being unchecked. The source
  returns the blocks in order, so the indexer does not change. Of the 100 peers,
  the window, the counting by recent sizes and the wait for room, the minimum
  of 100 peers was decided on 2026-12-23, and the rest was approved on
  2026-12-29 (see section 9).
- **A peer is replaced when:**
  - it fails in any way: it does not connect, the handshake or a read
    fails, or it sends something wrong. Connecting gives up after 5 seconds
    (`CONNECT_TIMEOUT` in `handshake.rs`, for every connection, single peer
    included), since many public peers are unreachable;
  - it lacks old blocks: right after the handshake, a peer that does not
    announce `NODE_NETWORK` (a pruned peer) is dropped;
  - it is the slow one in a race: see "Slow chunks" below;
  - it is far under the speed of the other peers: see "Peer speed" below.

  A peer that was connected and is replaced for failing or being slow is
  reported, with the reason (see section 7). A peer that never connected,
  or is dropped as pruned, is skipped without a report. A replaced peer
  goes to the back of the list and is tried again once all the others were. A worker waits half a second between peers.
- **Slow chunks.** A chunk can still take a long time even from a good peer,
  so slow has to be measured against what is usual. Since `3e09660`
  (approved on 2026-12-29, see "Peer speed"):
  - The chunk the indexer is waiting for is late once it has taken twice what
    the median peer needs for it, going by the recent block sizes and the
    median speed, and never under 3 seconds (`MIN_SLOW_AFTER`). While no peer
    has a speed, it is twice the moving average of the time recent finished
    chunks took (new average = 7/8 of the old one plus 1/8 of the new time),
    because the blocks grow a lot along the chain.
  - Then a fast peer downloads it as well, the helper. Only a peer at or above
    the median speed may help, and when no peer has a speed any may. One copy
    runs at a time: another helper starts only once the helper failed or was
    late too, and a chunk has at most three workers in all, the first
    included.
  - The first to finish wins. If the helper wins, the first worker's peer is
    replaced. If the first worker wins, the helper keeps its peer and connects
    to it again, since the rest of the chunk is still on its way on the old
    connection, then takes another chunk.
- **Peer speed.** The requirement was each peer at 0.5 MB/s or more
  (2026-12-22, first set at 1 MB/s and lowered the same day), and on
  2026-12-22 at most 50 peers, which became at least 100 on 2026-12-23. How
  the number of peers is steered is the code's design, in `multi_fetch.rs`. On
  2026-12-23 it was decided to fix the slow peers after the merge: a peer is
  judged after its first blocks, and very slow ones are replaced much sooner
  than before. That ends the fixed 0.5 MB/s rule (`MIN_SPEED`, gone in
  `3e09660`). The finer mechanics below were not part of that decision, and
  were approved on 2026-12-29 (see section 9). One part of that decision
  was left out on purpose: the next blocks the indexer needs do not go only to
  fast peers. Any peer may take them, and a late one gets a fast helper,
  because the strict rule could stall the download in the simulation:
  - The download starts with the number of peers asked for, 100 by default
    (`DEFAULT_PEERS`, `--peers` of `satoscope sync`), never goes below it, and adds at most as many again, so at most
    200 with the default. It never uses more than the known peers or chunks to
    fetch. At least 100 was requested on 2026-12-23. The cap of twice that
    number, and the option, were approved on 2026-12-29.
  - **A peer's speed** comes from its chunks of at least 100 kB
    (`RANKED_CHUNK`, smaller ones take mostly the round trip), taken from the
    request to the last byte with the time it waited for room left out. It is
    a moving average (7/8 of the old speed plus 1/8 of the new), and starts
    again when the peer connects again. A peer is fast at or above the median
    speed of the peers that have one, so when all are slow the best still
    count as fast. While no peer has a speed, every peer counts as fast.
  - **A slow peer is replaced, but only while the reader waits.** A peer under
    a quarter of the median speed (`TOO_SLOW`) leaves once it has sent 2
    ranked chunks or been connected 10 seconds (`JUDGED_CHUNKS`,
    `JUDGED_TIME`), whichever comes first, as long as an address that is not
    resting is ready to take its place. It leaves only if the reader (the
    indexer) had to wait for a block since that peer connected. While the
    indexer sets the pace, the download buffer is full and the peers wait.
    They then share the connection in bursts whenever the indexer takes
    blocks, so their speed says nothing about them, and good peers would be
    replaced. The rule "only while the reader waits" was approved on
    2026-12-22. The line says `<x> MB/s, under a quarter of the median <y>
    MB/s`. When all the peers are slow the median is slow too, so none is
    replaced for being slow among equals.
  - **When the number of peers is cut,** any peer that is not fast may leave
    after its chunk, in no order. The 0.5 MB/s rule used to do that
    shedding.
  - **Resting addresses.** An address that failed, closed the connection or
    was replaced rests 30 seconds (`FIRST_REST`), twice as long each time it
    does so again, up to 10 minutes (`LONGEST_REST`), until one of its chunks
    arrives. A worker never takes a resting address: it takes the next one
    that is ready, or waits until the first rest ends, and a worker without an
    address is not counted as slow. The first connection to each address is
    made at once, and the later ones at most one every 100 ms over all
    workers, so 10 a second (`RECONNECT_GAP`).
  - **What is measured.** With the same fake peers, 60% at 10 to 50 kB/s, a
    few fast and some that stop sending, the commit reports that 150 peers
    went from 0.5 MB/s to 24 to 29 MB/s once settled (16 to 18 over the whole
    run, with a start of 10 to 16 seconds), 200 from 1.4 to 23 MB/s, and slow
    peers alone from 1.1 to 2.1 of their 2.7 MB/s. At 1 GB the budget sets the
    pace, 0.99 to 1.2 MB/s. The copies take under 1% more bytes, and
    reconnections run at 0.8 to 1.6 a second once settled. These are the
    commit's figures on fake peers, not reproduced here, and not a measure on
    real peers. The tests are in `crates/ingest/tests/multi_fetch_mixed.rs`
    (three long ones, ignored, run with `--include-ignored`, and one normal),
    which check rules and only print the speeds, and unit tests in
    `multi_fetch.rs`.
  - **When the number of peers is judged:** each time the peers have sent 8 MB in
    chunks of at least 0.5 MB (`JUDGE_AFTER`, `MEASURED_CHUNK`), see below.
  - **The number of peers** is steered by the bytes received from all peers
    together over the last 10 seconds (`RATE_WINDOW`). Each judgment of any
    peer is also a chance to change the number, once the last change has
    had time to show in that rate: 20 seconds (`SETTLE_TIME`) after peers
    were added, 1 minute (`HOLD_TIME`) after they were taken back.
    - With room, a quarter more peers are added (at least one, up to the
      cap), and the rate and the number of connected peers are noted.
    - After 20 seconds, the added peers are tested once. The rate should
      have grown by half of what the connected new peers should bring
      (the noted rate per connected peer times their number), and by at
      least 10% (`MIN_GROWTH`), which is more than the rate varies by
      itself. If so, there is room again, and a quarter more are added. This
      goes on up to the cap.
    - If not, the connection is full. The count goes back to what it was
      before the addition: the next peers that leave are not replaced. It
      then stays there for a minute before more are tried. It never goes
      under the number asked for.
    - If most of the added peers have not connected (about half of them
      should have), the test waits, up to 40 seconds (twice `SETTLE_TIME`).
      After that it counts as room, since dead addresses say nothing about
      the connection.
    - If a worker had nothing to fetch because the queue of downloaded
      blocks was full, or a block waited for room (`fa37078`), the indexer
      sets the pace and the connection is not the limit, so the number is
      held: no more peers are added and none are taken away, and its measure
      starts again, as after a change that added none. This holds only while
      the reader has not had to wait for a block since the last change. If it did wait, the peers were slow
      too: a full queue then counts as room, and the number may grow, up
      to the cap. Nothing left to fetch at all counts as room as well.
    - With no change yet, or after the hold, there is room.
- **No peer works:** if no block at all arrives from any peer for 2
  minutes (`STALL_LIMIT`, counted from the last block of any peer, or from
  when the reader began to wait if none came since), the download fails.
  Until `ba311a4` the 2 minutes ran from when the reader began to wait for
  its next chunk, and with 100 peers on a slow line a chunk of large blocks
  could take longer than that while blocks kept arriving, so a resumed sync
  failed and started over. `follow_engine` treats the failure as a lost connection,
  waits a second and catches up again.
- **Headers and announcements** come from one peer at a time. If it fails
  to connect, drops, or sends unusable headers, the next peer in the list
  takes over after the usual second. A fork is handled (see "Reorgs and
  rollback"). `NotOnChain` is the one error that is not retried: it stops
  following.
- **Slow header peer.** Some public peers answer `getheaders` at a few
  hundred headers per second, which would make the header sync take most
  of an hour, while a good one sends 2,000 headers in well under a second.
  With several peers, a reply that takes more than 2 seconds
  (`HEADERS_REPLY_LIMIT` in `follow.rs`) ends the connection with
  `HeaderSyncError::TooSlow`, which is a connection error: the next peer
  continues from the headers already received, since each reply is added
  to the list before the check. While headers are synced, the read timeout
  of the stream is that limit, and it goes back to 30 seconds afterwards.
  With a single peer nothing changes. The headers are kept in memory only,
  but a start does not download them all again. `follow_engine` first fills
  its list with the hashes of the indexed blocks, read from the engine
  (`indexed_chain` in `crates/ingest/src/engine_store.rs`), so the locator
  asks the peer only for the headers after the last indexed block. With nothing indexed, the list
  starts with the genesis hash. The `bits` of the indexed blocks are not
  kept and stay 0, since only those above a fork are weighed, and they come
  from the peer's headers and the logs. A reorg while the follower
  was stopped still shows up as headers that leave the list, and is rolled
  back as usual (see "Reorgs and rollback"). The index needs no change.
- **Stopping:** Ctrl+C, or `SIGTERM` on Linux (what `kill` sends), cuts every
  connection and commits what is indexed. `satoscope sync` first prints
  `Stopping: saving what is indexed before exiting...`. Windows has no
  `SIGTERM`. Once a run has indexed its last block, neither one stops the
  writing of the days and the grouping that follow.
- **`window`** is used only with a single peer. With several, chunks are
  sized by block size (see "Chunks"), and the argument is ignored.

### Additions beyond issue #16

Issue #16 asked for following the tip. The five items below go beyond its
text. They were kept on purpose (decision of 2026-12-21), because a
follower that runs for days on mainnet needs them. They are approved
exceptions to "no extra mechanics" (section 9), and nothing more of the
kind is approved.

- **Reconnect retry, every second.**
  - What: when the listening connection or a catch-up fails in a way that
    connecting again can fix, `follow_engine` reports `Event::Retrying`, drops the
    listener, waits one second and connects again. Only the first
    connection has to succeed, with a single peer. With several peers, the
    next one is used. Errors from the engine's folder, from resuming and
    from indexing a bad block are never retried.
  - Why: a peer restarts, or a socket dies, and the follower must carry on
    without a person.
  - Where: `RETRY_DELAY` and the loop of `follow_in`, and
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
    that stream. A timeout is an I/O error. In `follow_engine` it is retried like
    any lost connection. It is the same 30 seconds of silence that section 5
    mentions. Making the connection gives up after 5 seconds.
  - Why: a peer that accepts the connection and then says nothing would
    block a blocking read for ever, including the one that must be cut on
    Ctrl+C.
  - Where: `READ_TIMEOUT`, `CONNECT_TIMEOUT` and `connect` in
    `crates/ingest/src/handshake.rs`.
    The listener switches to non-blocking reads after the handshake, so
    only the 5 minute limit applies to it from then on.
- **Header chain validation.**
  - What: `sync_headers` checks that each header's `prev_blockhash` is the
    hash of the header before it, starting from the block it asked after.
    If they do not link to each other, or start from a block we do not
    know, it returns `HeaderSyncError::NotOnChain`. A reply that starts from
    an older block of ours is a reorg, `HeaderSyncError::Fork` (see "Reorgs
    and rollback"). Proof of work is not checked, an accepted gap (see
    "Peers and verification").
  - Why: without it, a bad peer would be read as a chain, and blocks that
    do not continue the index would be indexed on top of it.
  - Where: `sync_headers` and `HeaderSyncError::NotOnChain`, in
    `crates/ingest/src/header_sync.rs`.
- **`--network` of `satoscope sync`.**
  - What: the option that names the network: `bitcoin`, `regtest` and so on.
    It is `bitcoin` unless another is given (section 7). It sets the magic and
    the genesis hash passed to `follow_engine`.
  - Why: the same command runs the mainnet sync (#17) and the dev tests
    against the regtest fixture.
  - Where: `crates/satoscope/src/sync.rs`. The command is in `README.md`.

## 7. Dev tools

**The program (#66).** `satoscope` (`crates/satoscope`) is the one program,
installed with `cargo install`. It has three commands, `sync`, `regroup` and
`query` (`docs/Phase 3.md`, section 9). `--help` describes each, `--version`
prints the version, and `satoscope` alone lists them. The other tools here are
developer tools, run with `cargo run`.

`satoscope sync` indexes a chain from public peers (`seeds`) into an engine
folder, up to its last height, or follows the tip. A single address is for
debugging only. Ctrl+C, or `kill` on Linux, saves and exits, and running it
again resumes. When a run reaches its last height it also groups the addresses
(section 4, "Clusters"). The commands, and how to run a test sync on mainnet,
are in `README.md`.

**Checking two indexes (#30).** `crates/ingest/examples/hash_store.rs` prints
a SHA-256 of each table of an engine folder, or compares two folders and names
each table that differs, with the first key that does. It was approved on
2026-12-29 (see section 9). The folders are opened for reading only. Run it with
the `profiling` profile, on folders that no sync is writing to:

```
cargo run --profile profiling -p ingest --example hash_store -- engine <engine-dir> <GB>
cargo run --profile profiling -p ingest --example hash_store -- compare <engine-a> <engine-b> <GB>
```

`<GB>` is the memory limit given to the engine's reader, in units of 10^9
bytes. The details, which tables are compared and how, are in
`docs/engine-file-formats.md`, section 9.1.

**The `profiling` profile** in the workspace `Cargo.toml` (release with debug
info, built into `target/profiling`, so `target/release` is never rebuilt next
to a running sync) is approved, on 2026-12-23. See section 9.

**Save size.** `satoscope sync` asks for a save every 200,000 transactions by
default (`SAVE_TXS` in `crates/ingest/src/memory.rs`, fewer when the memory is
small). It is `--batch-txs`, or `batch_txs` in the config
file, so that save sizes can be compared without a rebuild. It prints `Saving
every <n> transactions.` at the start, and 0 is refused. A crash loses at most
what was appended since the last finished save.

**The command and the config file (#64, #59).** `satoscope sync` indexes into
an engine folder (see `docs/engine-file-formats.md`). The config file was decided
on 2026-12-24 and was built in M4. Which of its mechanics are approved is in
section 9.

```
satoscope sync [--folder <dir>] [--memory <GB>] [--last-height <n|tip>] [--network <name>]
               [--addr <ip:port>] [--window <n>] [--peers <n>] [--batch-txs <n>]
satoscope regroup [--folder <dir>] [--memory <GB>]
satoscope query <address|id> [--folder <dir>] [--memory <GB>] [--all] [--details]
```

- **The file** is `~/.config/satoscope/satoscope.toml`
  (`ingest::config`, one function names the path). `sync`, `regroup` and
  `query` make it when there is none, with the defaults, and print
  `Made <path> with the defaults`. `folder`, `memory_gb`, `last_height`,
  `network`, `batch_txs` and `coinjoin_min` are written behind a `#`, so they
  set nothing. If it cannot be made, the run says so and goes on with the
  defaults. A file that is there is only ever read. Its settings are `addr`, `window`, `folder`, `network`,
  `last_height` (a height or `"tip"`), `memory_gb`, `batch_txs`, `peers` and
  `coinjoin_min`. `folder` is a full path or starts with `~/`, since a
  relative one would name another folder in each place a run starts from.
  `query` also reads its limits from it, the `query_*` settings
  (`docs/Phase 3.md`, section 3), which cannot be typed.
- **What wins.** What is typed, then the file, then the default: `seeds`,
  `bitcoin`, window 16, 100 peers, a save size that suits the memory, and a
  CoinJoin limit of 5. `folder`, the last height and the memory have no
  default: a run without one stops and names it, its option and the file. A
  run that takes settings from the file prints `From <path>: <names>`.
- **A wrong file** (unknown setting, wrong type, a value no run could take, a
  file that cannot be read) is refused before anything is made or connected
  to, with the file and the line, even for a value that is also typed.
- **The folder** is a new one, one an earlier run made, which is continued, or
  refused and left as it is (`docs/engine-file-formats.md`, section 9.1). An
  index made by the LMDB version of satoscope is such a folder.
- **The CoinJoin limit.** A folder with no groups takes the file's. A folder
  with groups keeps its own, and the run says so at the start and after the
  grouping when the file asks for another. `regroup` makes the groups of what
  is saved again, with the file's limit or else their own, with no peer and no
  new block. It makes no folder.
- **The engine** needs an open file limit of 2048 or more on Linux. It raises
  a lower one to 2048 where the hard limit allows, and else stops and says to
  check `ulimit -Hn`. Windows has no such limit.

**Linux and Windows.** What the two do differently is in `crates/os`: reads and
writes at an offset, the sync of a folder, the free disk space, the machine's
memory, the open file limit and `SIGTERM`. The formats are the same. On Windows the home
folder is `USERPROFILE`, and a typed folder that starts with `~/` is taken as
in the home folder, since no Windows shell does that for a program. While the
writer deletes or replaces a file, Windows may deny it or not find it for a
moment (12 ms at most in a test), so a reader tries again for up to 200 ms.
The crash and full disk tests (`crates/faults`) and the memory measurements
only run on Linux: what a power cut leaves on Windows is not tested.

The file is read by `crates/ingest/src/config.rs`, with `toml` and `serde`,
and `crates/ingest/src/command.rs` puts it together with what is typed. The
options are read, and the help written, by `clap`
(`crates/satoscope/src/main.rs`).

**The version (#65),** approved on 2026-12-24. The number is written once, in
`[workspace.package]` of the root `Cargo.toml`, and every crate takes it. It
follows the milestones: `0.<milestone>.0` for a finished one, and `-dev` after
it while one is being built: M4 builds were `0.4.0-dev`, and the finished M4
is `0.4.0`. A fix to a finished milestone raises the last number, as `0.4.1`
did. When `1.0.0` comes is not decided. `CHANGELOG.md` has a section for each finished milestone, with
its data format versions.

`satoscope --version` prints one line and
exits, touching nothing: `satoscope <number> (<commit>)`, the commit being the
first 12 characters of its hash, or more if `git` needs them. A build script
(`crates/ingest/build.rs`) asks `git` for it when `ingest` is built. It ends
in `-dirty` if the tracked files under `crates/`, `Cargo.toml` or
`Cargo.lock` differ from that commit (a new file that `git` does not track
yet is not seen). It reads `unknown commit` without `git`, or in a copy of the
source that is not the top of a repository of its own. The script runs again
when those files or the refs change, so the line does not go stale. The line
is `ingest::version::LINE` (`crates/ingest/src/version.rs`).

Peers are told `/satoscope:<number>/`, without the commit
(`crates/ingest/src/handshake.rs`). Data folders do not record the program's
version: their format versions decide whether they open, and two builds of one
chain stay the same bytes (#30).

**Progress** comes from `follow_engine` as events, and `satoscope sync` shows
it on stderr. On a terminal (stdout is one and stderr can draw) it draws
`indicatif` bars. Anywhere else, such as `| tee run.log`, it prints plain
lines, so that a log stays readable: at most one line every 5 seconds for
the headers and one for the blocks, and one more when a stage ends. The
other lines are the same in both modes, and are printed above the bar.

The event and the line are not the same thing. The follower sends `Fetched`
about every 200 milliseconds while blocks arrive (`PROGRESS_INTERVAL` in
`follow.rs`), and `Headers` after each reply of the peer, so a bar moves
smoothly. It also sends `Indexing`, with what the writer is doing, at the
same interval while blocks are being indexed, even when nothing arrives,
for instance during a save. `satoscope sync` keeps one line in 5 seconds when
it prints lines (`LINE_INTERVAL` in `crates/satoscope/src/progress/mod.rs`),
and always prints the last one of a stage.

- `Connecting, <n> known peer(s)...`, once at the start.
- `Connected to <user agent>, its tip is at height <n>`, after each
  handshake that starts a catch-up. With several peers it names the one
  serving the headers. The height is what that peer says.
- **Headers**, until the target is reached. On mainnet this phase took
  about 75 seconds in the first run, and nothing is stored yet, so stopping
  with Ctrl+C then is safe.
- **Blocks**, from the first block to fetch up to the target. The speed is
  what arrived from all peers in the last 5 seconds (`SPEED_WINDOW`), in
  megabytes per second, and the blocks a second and the time left go by the
  last minute (`PACE_WINDOW`, as the headers a second does), so they follow
  the run and not its whole average (`1795e00`, approved
  on 2026-12-29, see section 9). The peers are shown as
  `<connected>/<wanted> peers`. Wanted is the number of workers, between the
  number of peers asked for and twice that as the connection allows (see "Peer
  speed"), and fewer if there are fewer known peers or fewer chunks left.
  Connected is how many of them have a connection now, so it drops while peers
  are being replaced. A single address shows `1/1 peers`.
- `Peer <address> replaced: <reason>`, one line for each peer that was
  connected and gave up its place. The reason is `too slow`, which is the
  slow chunk rule (section 6), or the error that made it fail, such as
  `the peer closed the connection` or `the peer stopped sending`. A peer
  that leaves for being under a quarter of the median speed has the reason
  `<x> MB/s, under a quarter of the median <y> MB/s`, as of `3e09660`. The
  lines come with the
  progress events and are printed above the bar.
- What the writer is doing, under the blocks bar, as a second line. The bar
  only counts the blocks received, and they are only taken when the writer
  is ready for them, so without this line it stands still during a save.
  - `Indexing block <h>/<target> (<p>%): <done>/<txs> txs`, while a block is
    being indexed. `<h>` is the block the writer is on, `<target>` is the
    last height of the run (the tip, or the last height argument), `<p>` is
    `<h>` as a share of `<target>` with two decimals, `<txs>` is the number
    of transactions in the block and `<done>` how many are indexed. Numbers
    have commas between groups of three digits.
  - `Saving the blocks up to <h>/<target> (<p>%)...`, during the save that
    ends a catch-up or the run. The saves made while blocks come run on their
    own thread and show no such line.

  Nothing is shown until the writer has a first block. Without a terminal,
  there is no second line: the same text is printed as a plain line, at most
  one every 5 seconds (`LINE_INTERVAL`).
- `Indexed up to height <h>, saved in <s> s (history and addresses <a>,
  coins <b>, commit <c>), UTXO cache hit rate <r>% (<hits> hits, <misses>
  misses)`, after each save. `<s>` is how long the save took, the sum of its
  three parts. The hits are spent coins found in memory, and the misses those
  read from the engine's files.
- `Memory: the limit holds <fit> downloads of large blocks at once, fewer than
  the <n> peers asked for. The others wait when blocks are large.`
- `Waiting at block <h>: <why>`, once, when the appends start to wait
  (`docs/engine-file-formats.md`, section 5.1).
- `Reorg: rolled back <n> block(s), now at height <h>`, when the peer's chain
  has more work and the blocks that left it are rolled back (section 6).
  Approved on 2026-12-22 and on the closed list in section 9.
- `Up to date at height <h>`, when the catch-up is done. With a last
  height, `<h>` is that limit or the tip if lower.
- `<error>, retrying`, when a connection is lost (section 6). A slow header
  peer prints `could not sync headers: the peer is too slow, retrying`, and
  the sync goes on with the next peer.

Both modes count from where this run began, so a resumed sync does not
count the blocks it already had. The numbers below are only an example of
the format. On a terminal, the bar for the current stage is redrawn in
place and removed when the stage ends:

```
Headers [=========================>              ] 640,000/981,234 8,102/s 00:00:42 left
Blocks [=====>                                   ] 1,520/10,000 410/s 0.9 MB/s, 16/16 peers, 00:00:20 left
Indexing block 1,498/10,000 (14.98%): 1,240/2,105 txs
```

In a log, the same stages are plain lines:

```
Connecting, 140 known peer(s)...
Connected to /Satoshi:30.0.0/, its tip is at height 981234
Headers: 52000 of 981234, 8100/s 00:01:54 left
Headers: 981234 of 981234, 8102/s 00:00:00 left
Blocks: 1520 of 10000, 410/s 0.9 MB/s, 16/16 peers, 00:00:20 left
Peer 203.0.113.7:8333 replaced: too slow
Indexing block 1,800/10,000 (18.00%): 1,240/2,105 txs
Saving the blocks up to 1,800/10,000 (18.00%)...
Indexed up to height 1800, saved in 0.6 s (history and addresses 0.3, coins 0.2, commit 0.1), UTXO cache hit rate 84% (1200 hits, 230 misses)
Up to date at height 10000
```

**The time left is optimistic.** It applies the pace of the last minute
(`PACE_WINDOW`) to the blocks that remain. Early blocks are nearly empty and
later ones are full, so blocks per second falls as the chain grows, and the
real time left is longer than shown. Use it as a lower bound. The same
holds, less strongly, for headers.

The line printed at the end, `Engine folder at <path>, done in <s> s`, goes
to stdout. That is why a log needs `2>&1 | tee run.log`. The memory line at
the start says how the engine shares the limit: `Memory: <n> GB in all, as a
limit the engine shares out. address cache <x>, blocks in flight up to <y>,
coins and balances up to <z>, history and addresses up to <w>. What a part
does not use is left to the system's file cache.`

**Test plan for the mainnet sync (#17).** The syncs are run by hand, with
`seeds`. The target is height 100000 (decided on 2026-12-22: 100,000 blocks
are enough, a full sync is not the goal). First a run limited to height
10000, which must end with `Up to date at height 10000`. Running it again with
the same folder resumes. Peers that are slow, pruned or gone are replaced by
the run itself, so a different address is not needed. Only after that does the
run to height 100000 start.

## 8. Testing

Expected answers judge the engine. `testkit::chain::Expected` works out from
the blocks alone, with none of the code it checks, what an index of a chain
should answer: blocks and transactions, address ids, histories and balances,
coins with where each was made and spent, and the miners, counts and links of
the days that have closed.
`crates/ingest/tests/common/engine.rs` reads a folder and compares it with
these. `testkit` also makes random chains with reorgs, and
`crates/testkit/tests/generator.rs` checks that they hold the hard cases:
repeated coinbases, coins spent in the block that made them, `OP_RETURN`
outputs, coins of 0, reorgs in a row and reorgs too deep. The engine's own
tests run on them (`docs/engine-file-formats.md`).

`crates/ingest/tests/engine.rs` serves raw blocks from fake peers to the whole
program: a run that stops part way with two peers and the smallest RAM limit,
goes on across a reorg and then reaches its last height, after which nothing
of the branch left may be found. It also checks that a run stopped part way is
finished by the same command, and that a run from the config file gives what
the same settings typed in full give.

`crates/ingest/tests/engine_rows.rs` compares the engine with rows worked out
by hand on small chains: amounts and balances, an address paid twice and on
both sides, a coin of 0, a repeated coinbase (and a reorg across it, which
keeps the earlier coin), a transaction with only `OP_RETURN` outputs, a coin
spent twice, which is an error, and the fixture chain.

`crates/ingest/tests/engine_sync.rs` compares every table of two folders, and
checks that what a sync leaves does not depend on how it got there: different
save sizes and the smallest limit with stops at several heights, a child
process killed with `kill -9` again and again (with one thread for the
parallel work), a reorg against a folder that only saw the new branch, and a
reorg too deep, which is refused and changes nothing.

`crates/ingest/tests/engine_groups.rs` compares the address groups and their
daily counts with a plain search of the chain, with likely CoinJoins left out,
and checks that the CoinJoin limit is kept with the groups until `regroup`
(#27, #28, #29).

`crates/ingest/tests/hash_store.rs` checks the tool that compares two folders
(#30): a folder that followed a reorg and one that took the chain at once hold
the same data in every table, and a change of one block, another branch or
another CoinJoin limit is found in the table it is in.

Unit tests in `crates/ingest/src/memory.rs` check the refusals of section 3:
a limit under the smallest or over the machine, and a save size that does not
fit, which names the largest that does. `crates/ingest/tests/memory_use.rs` is
run on request: it measures the memory of a block against the prices the
engine counts, and checks that a sync of blocks of about 1 MB under the
smallest limit stays under it as the process's own memory. The test serves
the blocks from one fake peer.

Unit tests in `crates/ingest/src/engine_store.rs` check that queues of one
block give the same tables as large ones, and that a run ends with any queue
budget, also when a stage fails. One in `crates/engine/src/grouping.rs` checks
that a grouping made by another CoinJoin rule is made again.

On mainnet, the kill test (#18) was run on the LMDB index of that time: a
sync to last height 100000, killed several times, matched an uninterrupted
run exactly (100,001 `blocks` rows and 216,577 `links` rows). It has not been
repeated on the engine.

`crates/ingest/tests/header_sync.rs` also checks that a chain that leaves
ours is reported as a fork.

`crates/ingest/tests/follow.rs` follows a small fake peer: new blocks must
be indexed within a second, a dropped connection is made again, and a last
height ends the run at that height, or at the tip if it is lower. Several
peers are followed past the bad ones. A reorg rolls back and indexes the new
branch, also after a restart, a branch without more work is ignored and a
reorg too deep stops the follower. A folder the engine did not make is refused
before anything.

`a_regtest_reorg_is_rolled_back`, in the same file, does a reorg on the
regtest fixture, compares every table with a fresh folder, and compares the
sum of all balances with `gettxoutsetinfo` (the 50 BTC of the genesis coin
added, since Bitcoin's set leaves it out). It needs the fixture and is ignored
by default. It was not run for this document.
A unit test in `crates/ingest/src/follow.rs` checks the block counts and
heights in the `Fetched` progress events.

`crates/ingest/tests/multi_fetch.rs` downloads from several fake peers, some
of them bad: blocks come out in order and every peer helps, bad peers are
replaced and reported once each, a mute peer does not hold up the others,
closing wakes up the reader, and an empty list of blocks is the end. Unit
tests in `crates/ingest/src/multi_fetch.rs` run the real judging code
against a model of a connection shared by the peers (chunks of 1 MB, noise
in the speeds, late connections, half to 70% of the addresses dead, an
indexer that pauses or is slow, a full connection, and one that frees up),
each with five random seeds, and with periodic saves of the indexer. The model
has a cap of 100 peers, a start of 16 and a floor of 4, except where a test
asks for a number of peers. They check that with room the count climbs to
the cap and stays, that a full connection keeps fewer peers without collapsing
to the minimum, that a connection that frees up gets more peers, that
fast peers on a full connection keep at least the minimum, and that peers
are not replaced while a slow indexer saves. One of them
(`a_fast_indexer_with_regular_saves_still_gets_more_peers`) guards the
reader rule above: a fast indexer that saves for 20 to 60 seconds every 40
to 90 fills the queue during every save, and in all 48 runs (four patterns of
saves, twelve seeds each) the count still reaches 40 peers or more. Other tests
check that a chunk holds about a megabyte and the slow chunk rule.
The test `a_hundred_peers_all_have_work_within_the_budget` in
`crates/ingest/tests/multi_fetch.rs` serves 1,200 blocks from fake peers that
each send 70 to 200 kB/s and share no connection, once to 25 and once to 100
peers, with a share of bytes of 100 MB. It checks that every peer was asked
for blocks and that the download never held more than the share. It prints the
times and checks none. No normal test checks how fast a download is or
compares the speed of one run with another's: a machine that is small or busy
must not fail one (a test of that kind failed the first CI run on a small
machine, and was changed). A few tests keep a time limit that only ends a
hang: 25 seconds for a mute peer, 5 for closing, 60 for a replaced peer to be
reported, and 120 for the ignored far-resume test. The long tests of
`crates/ingest/tests/multi_fetch_mixed.rs` are ignored and run by hand with
`--include-ignored`. They only print the speeds they reach, and check rules:
every block arrives, each is sent whole at most three times, no peer is asked
for more than it sends in about 5 seconds, the memory held stays in the share,
reconnections stay at 10 a second or fewer, few bytes are copies when fast
peers are among them (at most 1.05 bytes sent for a byte read), and few peers
are replaced when all are slow. One normal test there, that peers that stop
sending hold nothing up, checks the same rules, the copies and the
reconnections included.

## 9. Approved mechanics

The rule is to do exactly what was asked (`CLAUDE.md`, "Working here"). This
is the closed list of what goes beyond the issue texts and is approved. It
stands with `CLAUDE.md`.

The entries marked approved on 2026-12-29 were approved together, as a set.
Any of them can be changed later. The choices of the queries that still wait
for a yes or no are in `docs/Phase 3.md`, section 8.

**LMDB is removed completely,** in M4 (decided on 2026-12-24, #68). The
entries that only concerned the LMDB index went with it: its command and its
read-ahead setting, `dump_blocks`, the sweep and its catch-up, the derived
version, its cluster tables and the save that ended early. Where the engine
does the same thing its own way, the entry is kept and names the engine.

Approved exceptions, kept by decision on 2026-12-21 (what each does and
why is in sections 6 and 7). From #16:
- a 1 second reconnect retry loop (`crates/ingest/src/follow.rs`),
- a 5 minute listener silence limit (`crates/ingest/src/follow.rs`),
- a 30 second read timeout on handshake streams
  (`crates/ingest/src/handshake.rs`),
- header chain validation, `NotOnChain` (`crates/ingest/src/header_sync.rs`),
- the network being named, now `--network` of `satoscope sync`
  (`crates/satoscope/src/sync.rs`).

From #17, approved the same day:
- the optional last height that stops a run, `Config::last_height`
  (`crates/ingest/src/follow.rs`), now `--last-height`,
- the progress events and the lines `satoscope sync` prints for them
  (`crates/ingest/src/follow.rs`, `crates/satoscope/src/progress/mod.rs`),
- downloading blocks from several peers at once, with its peer rules and
  the 5 second connection limit (`crates/ingest/src/multi_fetch.rs`,
  `peers.rs`, `follow.rs` and `handshake.rs`),
- a 2 second limit on header replies when there are several peers, so a
  slow header peer is left for the next one (`crates/ingest/src/follow.rs`
  and `header_sync.rs`),
- the connected and wanted peer count in the block progress, and the
  `Peer <address> replaced: <reason>` lines (`crates/ingest/src/follow.rs`,
  `multi_fetch.rs` and `crates/satoscope/src/progress/mod.rs`),
- `indicatif` progress bars, which fall back to plain lines when the
  output is not a terminal (`crates/satoscope/src/progress/mod.rs`).

From the faster sync, approved on 2026-12-22, with the requirement that the
RAM be easy to configure:
- a stage that looks up addresses and coins ahead of the writer
  (`crates/ingest/src/engine_store.rs`),
- the memory in GB, now `--memory`
  (`crates/ingest/src/memory.rs` and
  `crates/satoscope/src/sync.rs`).

From the progress display, requested on 2026-12-22 (the block being indexed,
its share of the chain and its transactions, because the bar only moved at
each save):
- the `Indexing` event, and the line under the bar or every 5 seconds in a
  log: `Indexing block <h>/<target> (<p>%): <done>/<txs> txs`, or `Saving
  the blocks up to <h>/<target> (<p>%)...` (`crates/ingest/src/follow.rs`,
  `engine_store.rs` and `crates/satoscope/src/progress/mod.rs`),
- the time of each save on the commit line, split into its parts.

From the save size, after a request on 2026-12-22 to try more than 200,000
transactions per save (making it an argument was not part of the request,
and it passed review):
- the transactions per save as an argument, now `--batch-txs`,
  default 200,000 (`crates/satoscope/src/sync.rs`).

From #23 (the day rollups), approved on 2026-12-22 after the plan was
posted:
- `day_rollups`, written for a day once no reorg can reach it, and a reorg
  into a counted day is refused (`crates/engine/src/days.rs`,
  `crates/logs`).

From #24 (weeks, months and years), where building it now was approved on
2026-12-22:
- the levels are summed from the days on request and nothing is stored, and a
  sum that does not fit in a u32 is an error (`crates/engine/src/days.rs`,
  `crates/codec/src/records/rollups.rs`).

From #26 (miner tags), where starting on it was approved on 2026-12-22:
- the miner tags, written with the day counts (`crates/engine/src/days.rs`,
  `crates/codec/src/records/flags.rs`).

From #25 (edges between addresses), approved on 2026-12-23:
- `day_edges` and `big_edge_txs`, with a transaction of more than 10,000
  links (`MAX_EDGE_PAIRS`) kept as a big one whose links are worked out on
  request (`crates/engine/src/days.rs`,
  `crates/codec/src/records/edges.rs`).

Also from #25, approved on 2026-12-29:
- the edges of a day written in slices of input addresses, each slice up
  to about a fiftieth of the entered RAM limit (`crates/engine/src/ram.rs`,
  `days.rs`),
- what a self link is: an address to itself is not counted, and change to
  another address is a link like any other.

From #27 (clusters), approved on 2026-12-23:
- the list of the addresses of each group (`cluster_members`,
  `crates/engine/src/grouping.rs`),
- a grouping stops 101 blocks below the tip (`UNDO_BLOCKS` + 1), so a
  reorg, which can undo up to 100 blocks, never breaks a group.

Also from #27 (clusters), #28 (the CoinJoin rule) and #29 (cluster
rollups), approved on 2026-12-29:
- the grouping run once at the end of a `satoscope sync` run that reached
  its last height, with the line `Clusters: grouped up to block <h>, <n>
  likely CoinJoins left out` (or `Clusters: already grouped up to block
  <h>` when nothing changed) and a memory check against the address cache's
  share of the entered RAM limit (`crates/engine/src/grouping.rs`,
  `crates/ingest/src/engine_store.rs`,
  `crates/satoscope/src/progress/mod.rs`),
- the likely CoinJoin rule, `FILTER_VERSION` = 1: a transaction with at
  least N distinct input addresses and at least N outputs of the same
  amount joins no addresses into a group, and is still indexed and counted
  like any other (`crates/codec/src/coinjoin.rs`,
  `crates/engine/src/grouping.rs`). N is configurable, 5 by default
  (`DEFAULT_COINJOIN_MIN`), refused under 2 (`LEAST_COINJOIN_MIN`) and
  stored with the grouping: decided on 2026-12-23 (#22). A different N
  regroups from the existing data, never a new sync, and a run keeps the
  stored N,
- what each group of two or more did each day (#29), with a transaction
  counted once per group and side, CoinJoins included, and the covered day
  (`crates/engine/src/grouping.rs`).

From #60 (the sync follows the entered RAM limit), approved on
2026-12-23:
- the smallest limit is 1 GB (`MIN_GB`, `crates/ingest/src/memory.rs`),
  where it was 10 GB, and a target under it is refused with
  `MemoryError::TooSmall`,
- a number of transactions per save entered that does not fit the limit
  is refused at the start, naming the largest that does
  (`MemoryError::SaveTooLarge`),
- the memory line of `satoscope sync` naming how the limit is split
  (`crates/ingest/src/memory.rs`, printed by
  `crates/satoscope/src/progress/mod.rs`).

From #30 (the index is the same bytes however it is built), approved on
2026-12-23:
- the `profiling` profile in the workspace `Cargo.toml` (release with
  debug info, built into `target/profiling`), which the `hash_store` example
  is run with, so that nothing rebuilds `target/release` next to a running
  sync.

From the restart speed-up, approved on 2026-12-22:
- asking peers only for the headers after the last indexed block when a run
  starts, instead of from the genesis (`crates/ingest/src/follow.rs`).

From the peer count rule, approved on 2026-12-22 and changed on
2026-12-23:
- the peer count is steered by the speed of the peers
  (`crates/ingest/src/multi_fetch.rs`). A slow peer is replaced only while
  the reader has to wait for blocks (approved on 2026-12-22). Each peer was
  expected to send at least 0.5 MB/s (first set at 1 MB/s, lowered on
  2026-12-22). That rule is replaced: it was decided on 2026-12-23 to fix
  the slow peers after the merge, so that a peer is judged after its first
  blocks and very slow ones are replaced much sooner (its finer mechanics
  are listed below),
- at least 100 peers download at once, where the limit was at most 50.
  Decided on 2026-12-23 (`crates/ingest/src/multi_fetch.rs`).

From the slow peer fix (`3e09660`). The fix was decided on 2026-12-23 (see
above), and these mechanics were approved on 2026-12-29:
- a peer's speed taken from its chunks of 100 kB or more, and fast meaning
  at or above the median of the measured peers, so that when all are slow
  the best still count as fast,
- a chunk of the length a peer sends in about 5 seconds (1 to 16 blocks),
  and one block or just enough to measure a peer with no speed yet,
- a slow peer, under a quarter of the median, replaced after 2 ranked
  chunks or 10 seconds, only if the reader waited since it connected and an
  address is ready, and any peer that is not fast leaving after its chunk
  when the peer count is cut,
- a late next chunk (twice what the median peer needs, at least 3 seconds)
  given to one fast helper at a time, three workers on a chunk at most. One
  part of that decision was left out on purpose: the next blocks do not go
  only to fast peers. Any peer may take them, because the strict rule could
  stall the download in the simulation,
- an address that failed, closed or was replaced resting 30 seconds,
  doubled each time up to 10 minutes, until a good chunk, and the first
  connection to each address made at once, the others at most 10 a second
  (`crates/ingest/src/multi_fetch.rs`).

From the 100 peers, approved on 2026-12-29:
- the number of peers as an argument, now `--peers`, 100 by
  default, and a download that adds at most as many peers again as that
  number (`crates/ingest/src/follow.rs`, `multi_fetch.rs` and
  `crates/satoscope/src/sync.rs`),
- the blocks handed out ahead following the number of peers (250 or two
  chunks a peer, whichever is more), a block on its way counted at the
  size of the recent ones and at its own size once the peer says it,
  before it is read, and a peer whose block does not fit the memory
  keeping its connection and waiting until it does (`FetchError::NoRoom`,
  `fa37078`), and a helper for a slow next chunk while there is still new
  work (`crates/ingest/src/multi_fetch.rs` and `fetch.rs`),
- the `FewerPeers` event and the `Memory:` line that says the limit holds
  fewer downloads of large blocks than the peers asked for
  (`crates/ingest/src/follow.rs`, `crates/satoscope/src/progress/mod.rs`).

From the engine (#59), approved on 2026-12-29:
- the speed shown in the block progress: the MB/s received from all peers
  in the last 5 seconds, and the blocks and headers a second and the time
  left over the last minute, where they were taken over the whole run, and
  chunks of one block until a block has said how large they are
  (`crates/satoscope/src/progress/mod.rs`, `crates/ingest/src/follow.rs`
  and `multi_fetch.rs`),
- the `hash_store` example, which prints a SHA-256 of each table of an
  engine folder, or compares two folders and names each table that differs,
  with the first key that does (`crates/ingest/examples/hash_store.rs` and
  `crates/ingest/src/store_digest.rs`), run with the `profiling` profile on
  folders that no sync is writing to.

From #15, approved on 2026-12-22:
- the `Reorg: rolled back N block(s), now at height H` line that
  `satoscope sync` prints (`crates/satoscope/src/progress/mod.rs`).

From #64 (the config file), decided on 2026-12-24:
- one TOML file, `~/.config/satoscope/satoscope.toml`, holds every setting
  and is the one source for them. It was only ever read. Since #66 a missing
  one is made with the defaults (`crates/ingest/src/config.rs`),
- the engine is the default, with no word typed (since #68 it is the only
  index, and the `lmdb` word went with it),
- the address defaults to `seeds` and the window to 16,
- `satoscope regroup` makes the groups again with the
  file's `coinjoin_min` and syncs nothing. A run keeps the limit the groups
  were made with and says so when the file asks for another
  (`crates/ingest/src/follow.rs`, `engine_store.rs`),
- `folder` in the file is a full path or starts with `~/`.

Also from #64, approved on 2026-12-29:
- what is typed wins over the file, and the file over the defaults,
- a wrong file, unknown setting or bad value is refused with its line, and
  a run that takes settings from the file prints which,
- the `toml` and `serde` dependencies of `ingest`.

From #64 and the queries, decided on 2026-12-29:
- the word `engine` in front of the arguments is gone
  (`crates/ingest/src/command.rs`),
- the limits of `query` and the rows it prints are settings in the config
  file, `query_hops`, `query_fan_out`, `query_txs`, `query_nodes`,
  `query_dust` and `query_rows`, with the built-in values as their defaults
  (`crates/ingest/src/config.rs`, `crates/query/src/report.rs`),
- those defaults: `hops` 3, `fan_out` 50, `txs` 100, `nodes` 1,000 and `dust`
  546 sats, and 1,000 addresses as the most for a group's lifeline, which is
  no setting since the command asks about no group.

From the walks by coin, decided on 2026-12-29:
- `sources` and `spends`, and each unspent coin keeping the transaction that
  made it, which makes the schema version 5 (`crates/codec`, `crates/logs`,
  `crates/engine`, `crates/ingest`),
- each coin's amount stored with its source,
- in a walk, change that goes back to the same address is no step
  (`crates/query`),
- the limits count coins and transactions: `fan_out` the coins followed from
  one transaction, `nodes` the transactions of a walk,
- the coins of one address between the same two transactions count as one,
- a dust payment begins no walk back,
- unspent coins have places of their own, as many as `fan_out` (50 by
  default), so they cannot push out the spent ones,
- built before the next large sync.

From #66 (one program), decided on 2026-12-29:
- one program, `satoscope`, with `sync`, `regroup` and `query`, in place of the
  `index_chain` example and the `query` program (`crates/satoscope`),
- the form with arguments given by position is dropped,
- the network is `bitcoin` unless another is given. The last height stays
  needed, so that no full sync starts by accident,
- `hash_store` stays a developer tool, not a command,
- the `clap` library reads the options and writes the help,
- on Linux, `kill` or a service stop saves and exits, as Ctrl+C does
  (`crates/os`),
- a sync that is asked to stop prints that it is saving
  (`crates/satoscope/src/sync.rs`),
- on Linux, an open file limit under 2048 is raised to it where the hard limit
  allows, so that no `ulimit` command is needed (`crates/os`,
  `crates/engine/src/lib.rs`),
- a config file that is not there is made with the defaults, and one that is
  there is never written (`crates/ingest/src/config.rs`).

This list is closed. Anything else beyond the issue text needs a decision.

Part of the approved schema v4 plan (2026-12-22): the reading ahead of the
writer also touches what the engine holds about each address it finds, which
includes the balance the writer starts from
(`crates/ingest/src/engine_store.rs`).
