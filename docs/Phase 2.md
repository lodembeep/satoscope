# Indexing Blocks

## 1. Purpose

Phase 2 turns fetched blocks into the index described in
`docs/database-schema.md` (schema v4): `blocks`, `addr_dict`, `links` and
`threads`, the `undo` records kept next to them, and the day rollups
(`day_rollups`, section 4). It covers issues #11, #12, #13, #14, #15, #16 and
#58, the day rollups of #23, and the dev tools for the mainnet sync (#17).

Two rules apply everywhere:

- `OP_RETURN` outputs are not addresses. They get no `addr_id` and appear
  in no table.
- Amounts and balances are stored (schema v4, approved on 2026-12-22): the
  amount of each address per transaction in `links`, its balance after the
  transaction in `threads`, and the value of each coin in the UTXO map and in
  the undo records. Fees and the amounts of `OP_RETURN` outputs are not
  stored. Schema v4 is built on branch `m3` and reviewed.

## 2. The UTXO map

An input names the coin it spends (txid, vout), not its address. The UTXO
map bridges that gap: `outpoint -> addr_id and value` (12 bytes), written
when an output is created and removed when it is spent. The value is what
the input then brings to its address.

It is sync state, not part of the index, so `index::utxo` gives it its own
LMDB environment. It carries the same layout version as the index (4), and
a map with another version, or with coins but no version, is rejected.
So is an index with another version. A layout 3 index or map is refused,
not migrated, with the message `this database has layout version 3, but
this satoscope needs layout 4; it was left unchanged. There is no
migration: sync again from block 0, with new index and UTXO map
directories`, and not a byte of it changes. `UtxoDb::coins` lists every
unspent coin, which the tests use.

Both environments (the index and the UTXO map) are opened with LMDB's
`NO_READ_AHEAD` flag (`open_env` in `crates/index/src/lib.rs` and
`utxo.rs`). Reads are random keys, so the kernel's read-ahead would only
load pages that nobody asked for.

`index::utxo_cache::UtxoCache` sits in front of it. New coins stay in
memory until the next flush, so a coin spent before that never touches
the disk. Spending a coin that is on disk leaves a marker in memory, and
the flush deletes it. The cache counts hits (spent coins found in memory)
and misses (spent coins read from disk).

## 3. Interning scripts

`ingest::indexer::Interner` turns a `scriptPubKey` into its `addr_id`:
hash it with SHA256, look the hash up in `addr_dict`, and if it is new,
store it with the next id. A cache of recently used scripts saves repeated
lookups. It keeps two generations of scripts and drops the older one when
the newer is full, so the ones unused for longest go first. Both are
reserved up front. Without a memory target (section 7) the cache holds the
last 15 to 29 million scripts, about 1.2 GB. With one, it is sized from the
target:

- The target is in GB, for satoscope as a whole. It is not a hard limit: it
  is what `memory::split` divides (#60), and the sync follows it as far as
  the list at the end of this section says. 42 is only an example value for
  the command, not a limit of the program: the target is whatever is
  entered. The parts, in the order they are taken (every name is a constant
  or function in `crates/ingest/src/memory.rs`, and the figures are the
  measured ones of 2026-12-23, which may change):
  1. **Base.** The process itself, `BASE`, 64 MB (35 MB measured).
  2. **The least for blocks in flight,** `SYNC_FLOOR`: one largest block
     (`MAX_BLOCK`, 4 MB) in each place of the line, decoded (`DECODED`
     bytes of memory per serialized byte) or prepared for the writer
     (`PREPARED`), and the bytes two peers are receiving.
  3. **Headers.** `HEADERS`, a ceiling of a million, at `HEADER_BYTES`
     each: the header and its hash three times, 176 bytes.
  4. **The smallest address cache.**
  5. **A save,** priced as below, at least one heaviest block
     (`BLOCK_SAVE`).

  Those five are `needed`. What is left is shared like this:
  - **Queues.** Half of it goes to the queues of the sync, up to today's
    lengths (`CEILING`, reached from 23 GB up with the default save size,
    measured before `489b486` raised it for 100 blocks being received, so
    the figure was not worked out again; a larger save needs more). Each
    queue has a share of bytes besides its length (section 5).
  - **Address cache.** What it got before the split, a third of what a fixed
    `BUFFERS_GB` of 6 GB left, wherever the rest still fits `needed` and the
    queues, so the usual runs do not change: at 42 GB it takes about 9.9 GB.
    Where that does not fit, a third of what is left after the queues. A hash
    map has a power of two of slots, so the cache takes the largest size that
    fits.
  - **The save, which gets everything that is left.** `save + system`: what
    the split reserved for a save, and all the rest, which the system would
    otherwise use to cache the database files and where the slices of a day's
    edges sit (a fiftieth of the limit). The count of transactions entered
    decides when a save starts, and these bytes only when memory runs out.

  The parts add up to the limit, and a test checks it from 0 to 64 GB.
- **When a save starts.** At the transactions per save entered (the eighth
  argument of `index_chain`, 200,000 by default, `SAVE_TXS`, or fewer when the
  limit is small: a tenth of what the limit leaves after the first four parts,
  over `TYPICAL_TX`), or earlier, before a block whose priced bytes would take
  the save past its share of bytes. A save always holds at least one block.
  Prices are per transaction, input and output: `save_price` is `SAVE_TX` +
  inputs \* `SAVE_INPUT` + outputs \* `SAVE_OUTPUT`, 200, 300 and 500 bytes
  (about 436 bytes an output and 258 an input were measured, each figure in a
  process of its own by `tests/memory_use.rs`, which runs on request and was
  not reproduced here, so the prices keep a margin of 15 to 45 %). A count
  entered is judged at `TYPICAL_TX`, two inputs and three outputs. Without a
  target there is no limit on bytes, and a count entered is used as it is. The
  day rollups' catch-up in `Syncer::open` commits a tenth of what the limit
  leaves after the first four parts, over `TYPICAL_TX`, between 1 and a
  million transactions.
- **Refusals,** approved on 2026-12-23, like the early save above and the
  memory line of section 7: the smallest limit is `smallest_limit()`, the
  first four parts and a save of one heaviest block, under 0.7 GB (the message
  prints the exact bytes), so `MIN_GB` is 1. A target below it is refused with
  `<n> GB of memory is too little: the sync needs at least <m> MB, so 1 GB or
  more` (`MemoryError::TooSmall`). A count of transactions per save that does
  not fit the target is refused at the start, before any work, with `<t>
  transactions per save do not fit in <n> GB of memory: the largest that fits
  is <k>` (`MemoryError::SaveTooLarge`). A target over the machine's memory,
  read from `/proc/meminfo`, is refused with `<n> GB of memory is more than
  this machine's <m> GB`. Without a target, the sync assumes `DEFAULT_GB`, 10
  GB, for the jobs sized from it.
- **What does not follow the limit yet,** all small by height 100,000
  (sizes by reading the code, not measured on a real day): the maps of
  `write_day` (the counts and the miner set of a day, one entry per address
  active in it), the peak at the `threads` flush, and the key lists of
  `Clusters::delete_generation` (up to the rows of one commit, freed after
  each database).
- **One known gap for a much larger index.** LMDB can hold up to 4 KB of
  changed page per row written (a review measured 4,160 bytes a put for
  spread updates of a table of a million rows), capped by the size of the
  table. The save price was measured on fresh, dense tables, where a put took
  56 bytes, and does not cover that: on a much larger index a save of a
  million transactions could hold far more than it is priced at.

Ids start at 0 (the genesis address) and have no gaps, so the next id is
the number of `addr_dict` rows. No counter is stored. Nothing removes an
id except a rollback (#15), which gives back the ids of the blocks it
removes, see `docs/database-schema.md` and "Reorgs and rollback" in
section 6.

## 4. Indexing a block

The work is split in two. `ingest::prepare::PreparedBlock::new` does
everything that only needs the CPU: it hashes the block, its txids and its
scripts, takes the value of each output, and drops `OP_RETURN` outputs. `ingest::indexer::Indexer` then
does everything that needs the databases.

The indexer takes prepared blocks in chain order, genesis first. For each
block it appends the `blocks` row, with the next free id as its
`first addr_id`. Then, for each transaction, inputs first:

- **Inputs** (coinbase excluded): take the coin out of the UTXO map to get
  its address and value. A coin that is not in the map is an error, never
  skipped. The values of the coins of one address are summed.
- **Outputs**: intern the script and add the coin, with its value, to the
  UTXO map. The values of the outputs of one address are summed.
- Append the `links` row, listing each address once per side, each with its
  summed amount.
- Queue one `threads` row per address, even if it is on both sides, with the
  address's balance after the transaction: its balance before, plus what it
  received, minus what it sent. The addition comes first, so that spending
  what the same transaction pays back never looks negative. Both are
  checked. A balance that would go below zero stops the run with
  `IndexerError::NegativeBalance`, and an amount or balance that does not fit
  in a u64 with `IndexerError::AmountOverflow`. Each names the block and the
  `addr_id`.

Going one transaction at a time lets a transaction spend the outputs of an
earlier one in the same block.

The balance before is found in memory first: the indexer keeps the balance
of each address after its last queued row until the next flush, since those
rows are not on disk yet. Otherwise it is the value of the address's last
`threads` row (`ThreadsDb::balance`), read in the writer's own transaction.
An address whose id was handed out since the last flush has no row, so its
balance is 0 and nothing is read. There is no separate balance table.

**A repeated coinbase.** A coinbase can repeat the txid of an earlier one
whose coins are still unspent, which happened twice in Bitcoin's history.
It is told by its coin already being in the UTXO map, not by its height. The
coin has the same address and value, so the map and the undo record stay as
they are. The earlier coin can never be spent now, so it counts as spent by
this transaction: it is the transaction's input in `links`, with its
address and amount, and it is taken from the balance. The balance after the
block comes out unchanged. These two are the only coinbases with input
entries in `links`, so an empty input side is not the test for a coinbase.

**The genesis coin.** The genesis block is indexed like any other, so its
coin is in the UTXO map and counts in its address's balance, though it can
never be spent. Bitcoin Core's own coin set leaves it out. That is the one
known difference between ours and Bitcoin's, besides one more that is
possible: Core also leaves out any output script over 10,000 bytes, and our
map keeps it. Nobody has scanned real blocks for such a script.

`Indexer::flush` sorts the queued `threads` rows (key and balance), reads the
pages they go to on every core, writes the rows, forgets the balances kept in
memory, and flushes the UTXO cache. The rows go to
random places, so the reads bring those pages into memory first and the
writer then waits less for the disk. They are read in short read
transactions of 256 keys (`READ_KEYS` in `indexer.rs`), because pages that a
reader still sees cannot be reused, which makes the file grow, and the
results are thrown away (`ThreadsDb::touch` reads the pages where a key is
or would go, and nothing else). Nothing writes to `threads` between two
commits, so these are the pages the writes then change. No row changes. A
failed read only means that the write reads from the disk.

**Day rollups (#23).** `day_rollups` counts, per address and UTC day, the
transactions it was an input of and an output of (counts only, no amounts).
The layout, the mark (`rollups_through` in `metadata`) and the rules are in
`docs/database-schema.md`, section "day_rollups". They are built on `m3`
and reviewed. Nothing is kept in memory for them. `Indexer::sweep` runs
after each save, once both commits are done, in transactions of its own (one
slice of a day's edges per commit, see "Edges (#25)" below):

- It reads the `blocks` rows after the mark, up to the block `UNDO_BLOCKS`
  (100) below the tip of the index, and gives each its day: the UTC day of
  its header time, never before the day of the block before it
  (`Day::of_block` in `crates/codec/src/records/rollups.rs`).
- Each day that a later block ends is counted from the `links` rows of its
  blocks and appended, and the mark moves to that day and its last block. So
  a day is written once a later block exists and its last block is at least
  101 below the tip. A run stopped at a chosen last height leaves the same
  gap, and the daily counts always end about 100 blocks, and up to a day,
  behind the newest block.
- An address on both sides of a transaction counts on both. The input side
  of `tx_index` 0 is skipped, since a repeated coinbase lists its lost coin
  there. A count over 2^32 is `IndexerError::RollupOverflow`.
- The time it takes is part of the `threads` time on the save line (section
  7).

The same sweep is how an index made before the rollups gets them, when
`Syncer::open` runs it (section 5). Because of the 100 block delay, a
rollback never reaches a day that is written.

**Weeks, months and years (#24).** They are not stored. `RollupsDb::bucket`
sums the days of a bucket when asked, and says whether the bucket is
complete (`bucket_is_complete`). Weeks start on Monday and a bucket is named
by its first day. The rules, the overflow error and the limit are in
`docs/database-schema.md`, section "Weeks, months and years". Built, and reviewed.

**Miner tags (#26).** The same sweep that counts a finished day also tags
every output address of the transaction at `tx_index` 0 of its blocks with
`AddrFlags::MINER`, in the `addr_flags` database (`crates/index/src/flags.rs`,
`crates/codec/src/records/flags.rs`). The tags share the rollups' mark, delay
and commit, so no rollback reaches them and a crash leaves nothing to repair.
An index without rollups gets both when `Syncer::open` runs the sweep. An
index with another derived version is refused (see "Edges (#25)" below). The
layout and the rules are in `docs/database-schema.md`, section "addr_flags".
Built, and reviewed.

**Edges (#25).** The same sweep also counts the links between addresses of
each day, in `day_edges` and `big_edge_txs`
(`crates/index/src/edges.rs`, `crates/codec/src/records/edges.rs`). The
layout and the rules (what a self link is, `MAX_EDGE_PAIRS` = 10,000, the
big transactions) are in `docs/database-schema.md`, section "day_edges and
big_edge_txs". Built, and reviewed. What changes in how the sweep runs:

- **After the save, in its own commits.** It no longer runs inside the save.
  Once both commits are done, `Syncer::run` calls `Indexer::sweep`. Its time
  still counts in the `threads` part of the save line. A crash between the
  save and the sweep leaves the index at the save with the old mark, and the
  next sweep catches up: it is always safe, since a day is written only when
  its last block is more than `UNDO_BLOCKS` below the committed tip.
- **One slice per commit.** A day's edges go a slice of input addresses at a
  time, each slice up to a fiftieth of the entered memory target at 64 B a
  link (`EDGE_SLICE_SHARE` and `EDGE_PAIR_BYTES` in `memory.rs`). The last
  slice commits with the day's rollups, tags and the mark. The sweep first
  deletes edge rows of days after the mark, which only a stopped sweep
  leaves. One input address is never cut, so a very busy wallet can make a
  slice larger than its share. Each slice reads the whole day again.
- **The derived version.** `Syncer::open` and `follow` refuse an index whose
  rollup mark has another derived version, or none, with
  `ResumeError::Outdated` (`the day rollups, miner tags and edges of this
  index are from another version: sync it again from block 0 into new
  directories`), before they change anything. It replaces the earlier
  `NoMinerTags`. `follow` checks it before it finishes a pending rollback
  and before it connects to any peer (`crates/ingest/src/follow.rs`).
- **Errors.** `IndexerError::EdgeOverflow` (a count of a link over 2^32 in
  a day), and `IndexError::EdgeOverflow` and `IndexError::MissingLinks` when
  reading.

**Clusters (#27).** `ingest::clusters::regroup` groups the addresses that
were spent together into `addr_clusters` and `cluster_members`
(`crates/ingest/src/clusters.rs`, `crates/index/src/clusters.rs`,
`crates/codec/src/records/clusters.rs`). The layout and the rules are in
`docs/database-schema.md`, section "addr_clusters and cluster_members". It
is built on `m3` and reviewed. It is a batch job, not part of the sync:

- **When it runs.** `index_chain` runs it once, at the end of a run that
  reached its last height, after the sync has freed its
  caches (`crates/ingest/examples/index_chain.rs`). A run stopped before
  that height, such as with Ctrl+C, does not run it and keeps the clusters it
  had. `follow` with no last height never runs it.
- **What it prints.** `Clusters: grouped up to block <h>, <n> likely CoinJoins
  left out (at least <m> input addresses and outputs of one value)` after a
  new grouping, `<m>` being the CoinJoin limit it used, `Clusters: already
  grouped up to block <h>` when the grouping was already current, or
  `Clusters: the chain is too short to group` when no block is 101 below the
  tip. An error ends the run with the message `grouping the clusters` and
  leaves the old clusters as they were. An error midway can also leave rows of
  a half-written generation, which are never read and which the next run
  deletes first.
- **How far it goes.** Up to the tip of the index less 101 (`UNDO_BLOCKS`
  and one), so no rollback reaches it. It reads `links` in read transactions
  of 1,000 blocks, so no read holds pages for long, joins the input
  addresses of each transaction except the one at `tx_index` 0 and the likely
  CoinJoins in a union-find rooted at the smallest id
  (`crates/codec/src/union_find.rs`), and writes the rows in commits of at
  most a million. The old generation is deleted only after the new one is
  current.
- **Memory.** The grouping of the addresses needs 13 bytes for each address
  up to that height (`BYTES_PER_ADDRESS`). Since #29 the check also counts the
  second pass below, and its formula is left out here until it settles. It is
  checked against the whole memory entered when the
  program starts (the memory argument of `index_chain`, `Memory::target_bytes`,
  or `DEFAULT_GB`, 10 GB, without one) before anything on disk changes. If it
  does not fit, `ClusterError::TooLittleMemory` says how many bytes are
  missing, and the clusters are left as they were. 13 bytes is an upper
  figure from the code, not a measurement, and it leaves out LMDB's own
  pages, about 20 to 40 MB per table during a write. For example, 100
  million addresses would need 1.3 GB.
- **While it runs.** It does not react to Ctrl+C and prints nothing until
  it is done. At 100,000 blocks that hardly matters.
- **The CoinJoin rule (#28).** A transaction joins no addresses if it is a
  likely CoinJoin: at least N distinct input addresses and at least N
  outputs of the same amount (`crates/codec/src/coinjoin.rs`,
  `is_likely_coinjoin`). It is still indexed and counted like any other
  transaction, and `regroup` counts the ones it leaves out, which is the
  number on the printed line. The state records the filter version
  (`FILTER_VERSION`, 1; 0 was none), so a grouping made with another version
  is made again, and it is raised with any change to the rule.
- **The CoinJoin limit N (#22).** Decided on 2026-12-23: it must be
  configurable, with 5 as the default. It is a parameter of `regroup(env,
  limit, coinjoin_min)`: `DEFAULT_COINJOIN_MIN` is 5, and a value under
  `LEAST_COINJOIN_MIN`, 2, is refused with `ClusterError::CoinJoinMinTooSmall`
  before anything changes, since every transaction would be a CoinJoin. The
  limit is stored in `clusters_state` (below). `index_chain` has no argument
  for it: it regroups with the stored limit (`current_coinjoin_min`), or 5
  when there is no grouping yet, so a run keeps the limit last chosen. Since
  #64 the engine also reads `coinjoin_min` from the config file, for a folder
  with no groups yet and for `index_chain regroup` (section 7). A
  grouping made with another N is replaced through the other generation, as
  any new grouping is, so readers keep the old groups until the new ones are
  complete and the two never mix. Nothing is synced again: it reads `links`
  and `day_rollups`, which do not depend on N. Built on `m3`. For the step
  that will let a UI change it: a regroup next to a running sync holds LMDB's
  writer lock for about 0.6 s for each million rows it writes when the pages
  are cached, and more on a cold or slow disk (measured by a review in a
  scratch LMDB on the development machine, not reproduced here), and its RAM
  limit comes on top of the sync's. Known limit: `links` merges several equal
  outputs to one address into one, so they count once, and such a transaction
  is missed and not skipped wrongly.
- **The second pass, what each group did each day (#29).** After the groups
  are written, `regroup` reads `links` again and counts what each group of two
  or more did on each day into `cluster_day_rollups` (`count_rollups` in
  `crates/ingest/src/clusters.rs`). The layout and the rules (the covered day,
  how a lone address is read) are in `docs/database-schema.md`, section
  "addr_clusters, cluster_members and cluster_day_rollups". It is built on `m3`
  and reviewed.
  - **The plan comes first.** Before anything is written, `regroup` reads the
    day of every block up to the one after `through` (a day never earlier than
    the day of the block before it), the covered day (the last day both the
    grouping and the day rollups reach), and the busiest counted day, as the
    number of addresses with a `day_rollups` row on it. If the memory the
    grouping would take is over the limit entered, it refuses with
    `ClusterError::TooLittleMemory` and changes nothing. The formula is left
    out here until it settles.
  - **Day by day.** Only the days up to the covered day are counted. A day is
    read in read transactions of at most 1,000 blocks (`BLOCKS_PER_READ`), and
    its counts are held in memory as a map until its blocks are all read. The
    sweep and this pass share one counting function (`count_tx`, with the sweep
    using the address itself as the thing counted): a transaction counts once
    per group and side. The addresses that are in no group count as one
    stand-in, which is dropped before anything is written, since their counts
    are their own `day_rollups` rows.
  - **A CoinJoin still counts.** The rule of #28 only keeps a transaction from
    joining addresses. Its inputs and outputs count for the groups they are in
    like those of any transaction.
  - **Writing.** The rows go out in day order, in commits of at least a million
    rows, after the rows of the groups and before the state is written, under
    the same generation. A count that does not fit in a u32 is
    `ClusterError::RollupOverflow`, with the day and the cluster.
  - **Unchanged.** A grouping that has the same `through`, filter version,
    CoinJoin limit and covered day as the new plan is left as it is. If the
    day rollups moved on, the covered day differs and the grouping is made
    again.
  - **The state.** It moved to the key `clusters_state` and gained the covered
    day (13 bytes), then the CoinJoin limit (#22), which makes it 17 bytes. A
    grouping from before #29 has no state under that key, is never read, and
    is deleted by the next one, with its old key. A state of 13 bytes, from
    before #22, reads as no grouping the same way: the next grouping starts
    over and clears both generations.
  - The printed line of a new grouping names the CoinJoin limit it used.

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

It also brings the day rollups up to date (section 4). An index made before
them has no mark, and gets its rollups here, about a million transactions
per commit (`CATCH_UP_TXS` in `sync.rs`), until none is left to write. A
failure is `ResumeError::Rollups`.

`Syncer::missing` returns the hashes still to fetch. It refuses to resume
if the last indexed block is not on the peer's chain, with the error
`indexed block N is not on the peer's chain` (`ResumeError::TipNotOnChain`).
`follow` never reaches it for an index of another chain: it asks the peer
for the headers after the last indexed block, and the peer cannot continue
from it, so the run stops first with `could not sync headers: the peer's
chain does not continue from block <hash>` (`HeaderSyncError::NotOnChain`,
not retried). When the peer's chain has more work, `follow` rolls the index
back first (section 6, "Reorgs and rollback").

A stop flag is checked between blocks. Once set, the blocks done so far
are committed and the sync returns. A source that is waiting for a peer
would delay that, so Ctrl+C also cuts the connection, and
the error this causes is ignored. Without Ctrl+C, 30 seconds of silence
from the peer is an error.

`Syncer::run` has four stages, joined by bounded queues (64 blocks, and
24 for the third). Each of the three also has a budget of bytes from the
split (`budget::channel`, #60): a block enters while it fits, and always when
nothing is held, so one block of any size still moves. Its bytes come back
when the block is passed on or, for the writer's, indexed, so a batch of
prepare or of the lookups stays counted until it is let go:

1. One thread reads blocks from the source.
2. One thread prepares them on every core with rayon, which keeps their
   order.
3. One thread looks up, ahead of the writer, the scripts in `addr_dict`
   and the spent coins in the UTXO map, then the last `threads` row of each
   address it found (the row that holds the balance the writer starts
   from), for up to 24 blocks ahead
   (`LOOKUP_LEAD`). It takes up to 8 blocks together (`LOOKUP_BATCH`) and
   reads on every core, in short read transactions of 256 keys
   (`LOOKUP_KEYS`), since pages that a reader still sees cannot be
   reused, which makes the files grow. The results are thrown away: the
   writer looks everything up again, in its own transaction. The point is
   only that the pages are in memory by then, so that the writer waits
   less for the disk. A failed lookup only means that the writer reads
   from the disk. No row changes.
4. The calling thread is the only writer, and applies them in height order.

The writer keeps what it is doing in a few atomic counters (`Writing`,
read through `Syncer::writing()` as `WritingNow`): the height of its block,
the block's number of transactions, how many are indexed, whether a batch is
being saved, and how long the last save took. They cost nothing to update.
`follow` reads them for the `Indexing` progress event (section 7).

If a stage fails, it drops its end of the queue and the others stop.

## 6. Following the tip

`ingest::follow::follow` catches up with its peer, then waits for its block
announcements, on tokio. One connection only listens: it answers pings, and
an `inv` holding a block is a wake-up. Each wake-up starts another
catch-up, over its own connection, which asks for the headers after the
last known block. A missed announcement is therefore harmless. A start does
the same, from the last indexed block (see "Slow header peer").

Everything that touches LMDB is blocking code, run by `spawn_blocking`.

`Config::last_height` limits a run (issue #17). With `Some(n)`, the first
catch-up stops at height `n`, or at the peer's tip if that is lower, and
`follow` returns without listening for announcements. With `None` it
follows the tip. Height 0 is the genesis block, so `Some(n)` leaves `n + 1`
rows in `blocks`. A later run with a higher limit, or none, resumes.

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
  returns `HeaderSyncError::Fork` and `follow` swaps the peer's branch into
  its list of hashes. `rollback::fork` then finds the last indexed block that
  is on that chain.
- **Does the index follow?** Only if the peer's branch has more work. The
  work of each header comes from its `bits`. The work of the indexed blocks
  that left the chain is the sum of the `bits` kept in their undo records
  (below), counted down from the last block for as long as records exist.
  The fork is found at any depth, so a peer that is on our chain but far
  behind (more than 100 blocks, say) is weighed like any other. With less or
  equal work, at any depth, `follow` fails with `LessWork`, which
  counts as a connection error: it prints
  `the peer is on a chain with less work than ours, retrying` and the next
  peer is tried, with the index untouched. With more work, the blocks that
  left the chain are rolled back, `follow` reports `Event::RolledBack`, and
  the new blocks are indexed as usual.
- **Undo records.** Each of the last 100 blocks (`UNDO_BLOCKS` in
  `crates/index/src/undo.rs`) has a record in the `undo` database of the main
  env, committed with the block's index rows: the `bits` of its header, the
  coins it created, the coins it spent with their `addr_id` and value (so
  that a rollback gives the coin back whole), and the `addr_dict` keys of the
  addresses first seen in it. A repeated coinbase adds nothing to it.
  When a block is indexed, the record of the block 100 below is deleted in
  the same commit. A block indexed before undo records existed has none.
  The record format is `codec::records::undo`.
- **Rolling back,** newest block first (`crates/ingest/src/rollback.rs`):
  1. In one transaction the UTXO map gets back the coins the blocks spent,
     loses the coins they created, lowers its height and marks the rollback
     as started (`rollback_to`).
  2. In one transaction the index loses the blocks' `blocks`, `links` and
     `threads` rows, their new `addr_dict` rows and their undo records.
  3. The mark is removed.

  A crash after step 1 leaves the mark, and `rollback::finish` does steps 2
  and 3 when the databases are opened again.

  Balances need nothing more: an address's balance is its last `threads`
  row, so once the rows of the removed blocks are gone, every balance is the
  one it had at the new tip.

  The day rollups are not touched by a rollback, and they never cover a
  block that can be rolled back (section 4). A rollback to the block of the
  rollup mark, or below it, is refused with `RollbackError::BelowRollups`,
  and nothing changes: the block after the mark ended its day, and removing
  it would let a new block fall into a day that is already written. The rollups written when the tip was higher stay
  after a rollback, so two indexes of the same chain can differ in
  `day_rollups` and in the mark until the chain grows past them again.

  The clusters (#27) are not touched by a rollback either. A rollback to a
  block below the last block they group (`through` in the `clusters_state`) is
  refused with `RollbackError::BelowGrouping { to, through }`: `cannot roll
  back to block <to>: the groups of addresses cover the blocks up to
  <through>`. `rollback::start` reads the state in the same read transaction
  as the rollups mark and refuses before anything is written, so nothing
  changes. Today this cannot happen: the undo records reach back 100 blocks
  from the tip and a grouping stops 101 blocks below it, so a rollback never
  gets to a grouped block. The check is there for the day those two limits
  stop matching.
- **Ids are given back.** The address ids of the removed blocks are handed
  out again by the next blocks, so ids keep following chain order and the
  next id is again the number of `addr_dict` rows (see
  `docs/database-schema.md`).
- **Too deep.** Only a branch with more work than ours whose fork is further
  back than the last 100 blocks, or goes over a block with no undo record,
  fails with `RollbackError::TooDeep`: `could not roll back: block N cannot
  be rolled back: only the last 100 blocks can` (`FollowError::Rollback`). It
  is not a connection error, so `follow` returns it and `index_chain` exits
  with nothing changed. A branch with no more work is skipped at any depth.
  One limit: our side of the work comparison counts only the blocks that
  still have an undo record, the last 100. So a competing branch that forks
  more than 100 blocks back can stop the follower with `TooDeep` even if its
  work is less than that of our whole branch above the fork.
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
  of its chain could make `follow` replace up to the last 100 indexed
  blocks with blocks that are not real. This is accepted for now.
- **Multi-peer download** and **`indicatif` progress bars** (plain lines
  when the output is not a terminal) are approved. Both are on the closed
  list of exceptions (section 9), and are described below and in
  section 7.

### Several peers

`Config::peers` holds the addresses to use. With one, the sync is as
before: one connection, with `Config::window` block requests in flight.
With several, `follow` downloads blocks from many at once. The code is in
`crates/ingest/src/peers.rs`, `multi_fetch.rs` and `follow.rs`.

- **Finding peers.** `peers::from_dns_seeds` asks the seven mainnet DNS
  seeds of Bitcoin Core v32.1 (`src/kernel/chainparams.cpp`, listed in
  `peers.rs`) for addresses, port 8333. It takes them in turn from each
  seed, so that no seed supplies all the first peers, and drops duplicates.
  A seed that does not answer is skipped. If none answers, `index_chain`
  stops with an error. There is no other source. `index_chain` uses it when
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
  never a minute of them (`3e09660`, built on `engine` and reviewed, and the
  finer mechanics wait for maintainer approval). Until a block has arrived and
  said how large blocks are (`1795e00`), a chunk is one block. Each worker has
  one peer and one chunk at a time. Blocks are handed out ahead of the next
  block the indexer needs up to a window of 250, or two chunks of 16 for each
  peer if that is more (`BLOCKS_AHEAD`), so that every peer has work, and
  `follow` also gives the download a share of bytes from the split. A worker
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
  returns the blocks in order, so the indexer does not change. The 100 peers,
  the window, the counting by recent sizes and the wait for room are built on
  `engine` and reviewed. Only the minimum of 100 peers is a decision
  (2026-12-23). The rest waits for maintainer approval (see section 9).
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
  so slow has to be measured against what is usual. Since `3e09660` (built on
  `engine`, reviewed, and waiting for maintainer approval, see "Peer speed"):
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
  wait for maintainer approval (see section 9). One part of that decision
  was left out on purpose: the next blocks the indexer needs do not go only to
  fast peers. Any peer may take them, and a late one gets a fast helper,
  because the strict rule could stall the download in the simulation:
  - The download starts with the number of peers asked for, 100 by default
    (`DEFAULT_PEERS`, an optional argument of `index_chain`, in both of its
    forms), never goes below it, and adds at most as many again, so at most
    200 with the default. It never uses more than the known peers or chunks to
    fetch. At least 100 was requested on 2026-12-23. The cap of twice that
    number, and the argument, wait for maintainer approval.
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
  failed and started over. `follow` treats the failure as a lost connection,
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
  but a start does not download them all again. `follow` first fills its
  list with the hashes of the indexed blocks, read from the `blocks` table
  after any interrupted rollback is finished (`indexed_chain` in
  `crates/ingest/src/follow.rs`), so the locator asks the peer only for the
  headers after the last indexed block. With nothing indexed, the list
  starts with the genesis hash. The `bits` of the indexed blocks are not
  kept and stay 0, since only those above a fork are weighed, and they come
  from the peer's headers and the undo records. A reorg while the follower
  was stopped still shows up as headers that leave the list, and is rolled
  back as usual (see "Reorgs and rollback"). The index needs no change.
- **Stopping:** Ctrl+C cuts every connection and commits what is indexed.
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
    connecting again can fix, `follow` reports `Event::Retrying`, drops the
    listener, waits one second and connects again. Only the first
    connection has to succeed, with a single peer. With several peers, the
    next one is used. Errors from the databases, from resuming and
    from indexing a bad block are never retried.
  - Why: a peer restarts, or a socket dies, and the follower must carry on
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
- **`network` argument of `index_chain`.**
  - What: the argument that names the network: `bitcoin`, `regtest` and so
    on. It is the fourth, with no default, and after `lmdb` the fifth,
    with `bitcoin` as its default (section 7). It sets the magic and the genesis hash
    passed to `follow`.
  - Why: the same example runs the mainnet sync (#17) and the dev tests
    against the regtest fixture.
  - Where: `crates/ingest/examples/index_chain.rs`. The command is in
    `README.md`.

## 7. Dev tools

`crates/ingest/examples/index_chain.rs` indexes a chain from public peers
(`seeds`), then follows the tip. A single address is for debugging only. Ctrl+C commits and exits, and running it
again resumes. When a run reaches its last height it also groups the clusters
(section 4, "Clusters (#27)"). `crates/index/examples/dump_blocks.rs` and `dump_links.rs`
print the `blocks` and `links` rows. `dump_links` prints each address with
its amount, as `<addr_id>: <n> sat`. The commands, and how to run a test
sync on mainnet, are in `README.md`.

**Checking and timing (#30).**
- `crates/index/examples/hash_index.rs` prints a SHA-256 of every table of
  both environments, and one over all of them, to tell whether two indexes
  hold the same bytes (`index::digest`). A table's hash covers its name and
  every row in key order, each key and value after its 8 byte length, so
  moving bytes between rows changes it. The tables are read from the
  environments themselves. It opens both with `index::open_env_read_only`:
  no writer lock, so a saving sync never waits for it, and a folder with no
  `data.mdb` is refused instead of getting an empty index. It changes none
  of the data files, but LMDB writes `lock.mdb` (the readers' table), so it
  fails on a read-only copy. A long hash next to a live sync keeps old
  pages from being reused and can make the sync's file grow, so it is for
  finished indexes of this version: it refuses one without all the tables
  (`index::TABLES` and `index::utxo::TABLES`). It is built with the
  `profiling` profile.
- `crates/ingest/examples/profile_rollups.rs` indexes a made-up chain into a
  folder of its own (a temporary one removed at the end, or a new or empty
  one it never removes), deletes what the sweep wrote (`day_rollups`,
  `addr_flags`, `day_edges`, `big_edge_txs`) and times the catch-up that
  writes it again, then the grouping and the cluster rollups
  (`ingest::clusters::regroup_timed`, `regroup` with the time of its two
  parts). It prints one line for each. It never opens an index of a real
  chain. The first run on 2026-12-23, next to a running sync, took 0.708 s,
  0.031 s and 0.019 s for 21,955 transactions (reported by the commit, so
  the numbers mean little).
- **The `profiling` profile** in the workspace `Cargo.toml` (release with
  debug info, built into `target/profiling`, so `target/release` is never
  rebuilt next to a running sync) is approved, on 2026-12-23. See
  section 9.

**Comparing the engine with the LMDB index (#59).**
`crates/ingest/examples/hash_store.rs` prints a SHA-256 of each table of an
LMDB index or of an engine folder, hashed alike, or compares the two and names
each table that differs, with the first key that does. It is built on `engine`
and waits for maintainer approval (see section 9). Both stores are opened
for reading only. Run it with the `profiling` profile, on two stores that end
at the same block and that no sync is writing to:

```
cargo run --profile profiling -p ingest --example hash_store -- lmdb <main-db-dir> <utxo-db-dir> <GB>
cargo run --profile profiling -p ingest --example hash_store -- engine <engine-dir> <GB>
cargo run --profile profiling -p ingest --example hash_store -- compare <main-db-dir> <utxo-db-dir> <engine-dir> <GB>
```

`<GB>` is the memory limit given to the engine's reader, in units of 10^9
bytes, and it reads a day of a table at a time within it. `compare` refuses
two stores that end at other blocks. It prints each store's last block, the
last day its counts cover and its grouping, a line for each table with its
number of rows and hash, and then `The stores hold the same data.` or a
`DIFFERS <table>` line with both stores' rows and hashes and the first key
that differs. The exit code is 0 if the stores are the same, 1 if they
differ and 2 if it was refused or a store could not be read. The details,
which tables are compared and how, are in `docs/engine-file-formats.md`,
section 9.1.

**Commit size.** `index_chain` commits every 200,000 transactions by default
(`SAVE_TXS` in `crates/ingest/src/memory.rs`, fewer when the memory is small),
or earlier when the priced bytes of a save would pass its share of the limit
(section 3), or when it stops. It is the optional seventh argument (the
eighth after `lmdb`), or `batch_txs` in the config file, so that save sizes
can be compared without a rebuild. It prints `Saving every <n>
transactions.` at the start, and 0 is refused. Indexing stops during a save,
so a bigger batch means fewer and longer pauses, and a crash loses at most one
batch of work. A smaller batch is not necessarily faster: in a trial on
mainnet at 50,000, each save still took 8 to 10 seconds, for only 21 to 28
blocks, so the saves cost more in all. No size above 200,000 has been measured
yet, so none is recommended. A fresh sync that is killed before its first
commit starts over from block 0. Every block has at least its coinbase
transaction, so with the default the first commit comes at most about 200,000
blocks in, and in practice much sooner since later blocks hold many
transactions.

**The command and the config file (#64, #59).** `index_chain` indexes into an
engine folder (the engine is #59, see `docs/engine-file-formats.md`). The
config file was decided on 2026-12-24 and is built on `m4`. Which of its
mechanics are approved is in section 9.

```
index_chain [addr] [window] [folder] [network] [last-height|tip] [memory-gb] [batch-txs] [peers]
index_chain regroup [folder] [memory-gb]
index_chain lmdb [the LMDB arguments]
```

- **The file** is `~/.config/satoscope/satoscope.toml`
  (`ingest::config`, one function names the path). It is only read. A missing
  file sets nothing. Its settings are `addr`, `window`, `folder`, `network`,
  `last_height` (a height or `"tip"`), `memory_gb`, `batch_txs`, `peers` and
  `coinjoin_min`. `folder` is a full path or starts with `~/`, since a
  relative one would name another folder in each place a run starts from.
- **What wins.** What is typed, then the file, then the default: `seeds`,
  window 16, 100 peers, a save size that suits the memory, and a CoinJoin
  limit of 5. `folder`, `network`, the last height and the memory have no
  default: a run without one stops and names it and the file. A run that
  takes settings from the file prints `From <path>: <names>`.
- **A wrong file** (unknown setting, wrong type, a value no run could take, a
  file that cannot be read) is refused before anything is made or connected
  to, with the file and the line, even for a value that is also typed.
- **Old commands.** The word `engine` in front is still accepted and means
  nothing. A command of the LMDB index without `lmdb` stops before anything is
  made when its fourth argument is not a network or its folder holds an LMDB
  index. A shorter one, `seeds <window> <folder>` with a folder that does not
  exist yet, cannot be told apart from an engine command.
- **The folder** is a new one, one an earlier run made, which is continued, or
  refused and left as it is (`docs/engine-file-formats.md`, section 9.1).
- **The CoinJoin limit.** A folder with no groups takes the file's. A folder
  with groups keeps its own, and the run says so at the start and after the
  grouping when the file asks for another. `regroup` makes the groups of what
  is saved again, with the file's limit or else their own, with no peer and no
  new block. It makes no folder.
- **The engine** needs an open file limit of 2048 or more and says which
  `ulimit -n` to use. With `seeds` it syncs from the peers of the DNS seeds,
  on `bitcoin` only. With one address, the window is how many blocks to ask it
  for at once. It shows the same progress display as the LMDB command, and
  Ctrl+C saves what is done and exits.

The file is read by `crates/ingest/src/config.rs`, and
`crates/ingest/src/command.rs` puts it together with what is typed, with
`toml` and `serde`.

**The LMDB command** is `index_chain lmdb` followed by its arguments, in
order, each optional: peer address
(`seeds`) or one address for debugging, window (`16`), main db directory
(`./satoscope-db`), UTXO db directory (`./satoscope-utxo-db`), network
(`bitcoin`), last height (none), memory in GB (none), transactions per save
(`200000`, or fewer when the memory is small) and peers (`100`, the fewest to
download from at once, see section 6, "Peer speed"; the argument waits for
maintainer approval, see section 9). A later argument needs the ones before
it. The last height maps to `Config::last_height` (section 6). The memory maps
to `Config::memory` and sizes the address cache (section 3). It prints one
line at the start: `Memory: <n> GB in all, as a target, not a hard limit.
address cache <x> GB, blocks in flight up to <y> GB, a save up to <z> GB (a
size under 1 GB is shown in MB). What a save does not use is left to the
system's file cache.`, or `Memory: no target given, address cache <x> GB.`
without it. A target or a save size that does not fit is refused with the
messages of section 3. With no argument at all it starts a full mainnet sync
in the current folder, and follows the tip. The regtest fixture needs its
address and `regtest` spelled out. It reads no config file.

`seeds` as the address finds public peers through the DNS seeds and
downloads from many of them (section 6, "Several peers"). It works on
`bitcoin` only. The window is ignored then, but it still has to be there to
give the later arguments their position: `lmdb seeds 128 ./db ./utxo
bitcoin 10000`.

**The version (#65),** approved on 2026-12-24. The number is written once, in
`[workspace.package]` of the root `Cargo.toml`, and every crate takes it. It
follows the milestones: `0.<milestone>.0` for a finished one, and `-dev` after
it while one is being built, so M4 builds are `0.4.0-dev`. When `1.0.0` comes
is not decided. `CHANGELOG.md` has a section for each finished milestone, with
its data format versions.

With `--version` as the first argument, `index_chain` prints one line and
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

**Progress** comes from `follow` as events, and `index_chain` shows it on
stderr. On a terminal (stdout is one and stderr can draw) it draws
`indicatif` bars. Anywhere else, such as `| tee run.log`, it prints plain
lines, so that a log stays readable: at most one line every 5 seconds for
the headers and one for the blocks, and one more when a stage ends. The
other lines are the same in both modes, and are printed above the bar.

The event and the line are not the same thing. `follow` sends `Fetched`
about every 200 milliseconds while blocks arrive (`PROGRESS_INTERVAL` in
`follow.rs`), and `Headers` after each reply of the peer, so a bar moves
smoothly. It also sends `Indexing`, with what the writer is doing, at the
same interval while blocks are being indexed, even when nothing arrives,
for instance during a save. `index_chain` keeps one line in 5 seconds when it prints lines
(`LINE_INTERVAL` in `index_chain.rs`), and always prints the last one of a
stage.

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
  the run and not its whole average (`1795e00`, built on `engine`, waiting for
  maintainer approval, see section 9). The peers are shown as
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
  - `Saving the blocks up to <h>/<target> (<p>%)...`, while a batch is being
    saved (the flush and the two commits).

  Nothing is shown until the writer has a first block. Without a terminal,
  there is no second line: the same text is printed as a plain line, at most
  one every 5 seconds (`LINE_INTERVAL`).
- `Indexed up to height <h>, saved in <s> s (threads <a>, coins <b>, index
  commit <c>, coin commit <d>), UTXO cache hit rate <r>% (<hits> hits,
  <misses> misses)`, after each commit. `<s>` is how long the save took,
  with one decimal. It is the sum of four parts, in seconds, timed apart to
  show which one makes a save slow:
  - `threads`: the `threads` rows, sorted, with the read of their pages on
    every core before they are written, and then the day rollups sweep
    (section 4). Since #23 this time includes the sweep, so it cannot be
    compared with the `threads` times of earlier runs;
  - `coins`: writing the coin changes of the UTXO map and its height;
  - `index commit`: committing the index;
  - `coin commit`: committing the UTXO map.

  Pages that the write transactions write to disk while blocks are being
  indexed, before the save starts, are not in these four times.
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
Indexed up to height 1800, saved in 4.2 s (threads 0.4, coins 0.6, index commit 2.9, coin commit 0.3), UTXO cache hit rate 61% (1200 hits, 760 misses)
Up to date at height 10000
```

**The time left is optimistic.** It extends the average speed since the
start of the stage to the blocks that remain. Early blocks are nearly
empty and later ones are full, so blocks per second falls as the chain
grows, and the real time left is longer than shown. Use it as a lower
bound. The same holds, less strongly, for headers.

`dump_blocks` prints each block hash in explorer order, so it can be pasted
into an explorer. The database keeps the raw digest, as the schema says,
which is the same bytes reversed: a stored hash that ends in zeros is the
explorer's hash that starts with them.

The two paths printed at the end, `Main env at` and `UTXO env at`, go to
stdout. That is why a log needs `2>&1 | tee run.log`.

**Test plan for the mainnet sync (#17).** The syncs are run by hand, with
`seeds`. The target is height 100000 (decided on 2026-12-22: 100,000 blocks
are enough, a full sync is not the goal). First a run limited to height
10000, then `dump_blocks | wc -l` must print 10001. Running it again with
the same directories resumes. Peers that are slow, pruned or gone are
replaced by the run itself, so a different address is not needed. Only
after that does the run to height 100000 start, and `dump_blocks | wc -l`
must then print 100001.

## 8. Testing

`crates/ingest/tests/indexer.rs` compares every table, row by row, against
small hand-built blocks, since the fixture chain only holds coinbase
transactions, and checks the amounts and balances in them: a normal spend, a spend inside the same block, an address
paid twice, an address on both sides, `OP_RETURN` outputs, a coin spent
after it was flushed, a restart, and unknown or already spent coins. The
fixture chain is indexed as well.

For schema v4 it also covers: balances worked out by hand on a small chain,
in one batch, one block per batch and with a new indexer for each block (as
after a restart), a coin of 0, a repeated coinbase in several batchings
(and a rollback across it, which keeps the earlier coin), and a balance that
would go below zero, which is an error. The unspent coins must add up to the
balances (the last row of each address) at every save and rollback, in
`indexer.rs`, `sync.rs` and `follow.rs`. A test in
`crates/index/tests/layout_version.rs` checks that a layout 3 index and a
layout 3 UTXO map are refused with the message above and not changed by a
byte. Round trips of the new records are in `crates/codec/tests/records.rs`.

`a_regtest_reorg_is_rolled_back` in `crates/ingest/tests/follow.rs` also
compares the unspent coins with `gettxoutsetinfo` on the regtest fixture (the
genesis coin added, since Bitcoin's set leaves it out). It needs the fixture
and is ignored by default. It was reported to pass on 2026-12-22: after the
reorg, the sum of all balances equals the fixture's total plus the 50 BTC
genesis coin, and every row matches a fresh index. It was not run for this
document.

`crates/ingest/tests/sync.rs` compares every row of both environments with
an uninterrupted run (after a rollback, the comparison leaves out the day
rollups and their mark, which depend on how high the tip has been), after: different batch sizes, clean stops, a crash
between the two commits, and a child process killed with `kill -9` again
and again until it finishes. It also checks that a failing source or a bad
block stops every stage and keeps the earlier commits. For rollback, it
checks that undoing then redoing blocks gives the same rows, that a rolled
back branch is replaced by the new one, that a rollback deeper than the undo
records changes nothing, and that a crash during a rollback is finished when
the databases are opened. A test also checks that the lookups ahead of the
writer change no row, by comparing with the indexer run alone, and that the
writer tells which block it is on after each commit. A unit test in
`crates/index/src/threads.rs` checks that touching keys changes no row.

For the day rollups (#23), the test chain has block times over many days,
some going back, and a gap of days with no block. At every save the rollups
must equal a count of `links` up to the mark, and every finished day deep
enough must be counted. Other tests cover: days with no block, an index that
gets its rollups when it is opened, a second deep rollback that is refused
with every table unchanged, a reorg after the chain has grown again, a
rollback to the mark or below it that is refused (and one above it that
works), a rollback that leaves the rollup rows and the mark as they were,
and a repeated coinbase that counts no input. The regtest test checks the rollups too. For #24, the
buckets of every level on the test chain must sum to their days for every
address, with every day row in exactly one bucket, and a bucket that ends in
days with no block is complete once a block follows the gap. Unit tests in
`crates/codec/src/records/rollups.rs` check the calendar against known dates
and that every day is in the bucket it names.

For the miner tags (#26), at every save the tagged addresses must be exactly
the outputs of `tx_index` 0 in `links` up to the mark. A rollback leaves the
tags, a rebuild on open gives the same ones, and an index with rollups and
no tags is refused and left byte-identical. The regtest test checks the tags
too. A unit test in `crates/codec/src/records/flags.rs` checks the byte.

Unit tests in `crates/ingest/src/memory.rs` check that the default is the old
cache, that 42 GB with a million transactions per save gets today's queues,
save and cache, that every limit from 23 GB up gets today's lengths, that the
parts add up to the limit and never pass it, that one byte under the smallest
limit is refused, that the catch-up follows the limit, and that a save size
that does not fit names the largest that does. Two more tests (#60): the same
made-up chain is indexed and grouped with one block in each queue and saves of
3 transactions, and with every queue and save as large as any limit gives, and
every table of both environments is the same. A sync of blocks of about 1 MB
under the smallest limit, 1 GB, stays under it as the process's own memory:
about 680 MB at `DECODED` 5 (reported by a review on 2026-12-23, not
reproduced here). The test feeds the blocks from a slice, so it leaves out the
download stage and the headers. A run of the same sync through four fake peers
gave the same peak, and the headers of 100,000 blocks add about 18 MB (both
reported, the second an estimate from reading the code), so a real run to that
height is expected near 700 MB. It runs on request, with the measuring test.

`crates/ingest/tests/determinism.rs` checks that the index is the same bytes
however it is built (#30), by hashing every table of both environments
(`index::digest`) and comparing. A made-up chain of 600 blocks, with spends
of random coins, block times that go back every seventh block and a spread of
weeks, is indexed twice:
- once in this process, in one go, with the defaults on every core. The
  rollups are checked against the links and the coins against the balances,
  and the chain is grouped once. Every table must have rows, so none is left
  unchecked (transactions of more than 4 links are kept as big ones).
- once in pieces, in child processes with one thread for the parallel work
  (`RAYON_NUM_THREADS=1`), one block in each queue, saves of a few
  transactions and an address cache of 4 scripts. One child dies between the
  index and UTXO commits of the save that reaches block 150. Another stops at
  four heights, takes a branch of 40 blocks that spends coins from before the
  fork and pays new scripts, rolls it back, and indexes the real blocks.
  Then the rollups, tags and edges are deleted and caught up 5 transactions
  per commit, with the catch-up stopped after 1, 3 and 8 rounds and resumed
  each time (at least one stop must leave some days counted and not all),
  and the chain is grouped once at the same tip.

The two builds must give the same hash for every table, metadata included. The
hooks it needs are hidden from the docs: `Memory::with_cache_generation`,
`Memory::with_catch_up_txs`, `Memory::abort_after_catch_up` and
`Syncer::abort_after_index_commit`. Reported by a review, not reproduced here:
skipping, in a rollback, the removal of `addr_dict` rows, the removal of
`threads` rows or the putting back of spent coins makes it fail.

On mainnet, the kill test (#18) ran a sync to last height 100000, killed
several times and restarted each time. It matched an uninterrupted run
exactly: 100,001 `blocks` rows and 216,577 `links` rows. For that test the
commit size was lowered to 1,000 transactions, so that a kill could land
after a commit (see "Commit size" in section 7 for the usual size).

`crates/ingest/tests/header_sync.rs` also checks that a chain that leaves
ours is reported as a fork.

`crates/ingest/tests/follow.rs` follows a small fake peer: new blocks must
be indexed within a second, a dropped connection is made again, and a last
height ends the run at that height, or at the tip if it is lower. Several
peers are followed past the bad ones. A reorg rolls back and indexes the new
branch, and a branch without more work is ignored. A reorg on the regtest
fixture is rolled back too (it needs the fixture).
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

## 9. Approved mechanics, and the ones waiting

The rule is to do exactly what was asked (`CLAUDE.md`, "Working here"). This
is the closed list of what goes beyond the issue texts: what is approved, and
what is built and still waits for a yes or no. It stands with `CLAUDE.md`.

Approved exceptions, kept by decision on 2026-12-21 (what each does and
why is in sections 6 and 7). From #16:
- a 1 second reconnect retry loop (`crates/ingest/src/follow.rs`),
- a 5 minute listener silence limit (`crates/ingest/src/follow.rs`),
- a 30 second read timeout on handshake streams
  (`crates/ingest/src/handshake.rs`),
- header chain validation, `NotOnChain` (`crates/ingest/src/header_sync.rs`),
- the `network` argument of `index_chain`
  (`crates/ingest/examples/index_chain.rs`).

From #17, approved the same day:
- the optional last height that stops a run, `Config::last_height`
  (`crates/ingest/src/follow.rs`) and the sixth argument of `index_chain`,
- the progress events and the lines `index_chain` prints for them
  (`crates/ingest/src/follow.rs`, `crates/ingest/examples/index_chain.rs`),
- downloading blocks from several peers at once, with its peer rules and
  the 5 second connection limit (`crates/ingest/src/multi_fetch.rs`,
  `peers.rs`, `follow.rs` and `handshake.rs`),
- a 2 second limit on header replies when there are several peers, so a
  slow header peer is left for the next one (`crates/ingest/src/follow.rs`
  and `header_sync.rs`),
- the connected and wanted peer count in the block progress, and the
  `Peer <address> replaced: <reason>` lines (`crates/ingest/src/follow.rs`,
  `multi_fetch.rs` and `crates/ingest/examples/index_chain.rs`),
- `indicatif` progress bars, which fall back to plain lines when the
  output is not a terminal (`crates/ingest/examples/index_chain.rs`),
- `dump_blocks` printing block hashes in explorer order, the reverse of
  the stored bytes (`crates/index/examples/dump_blocks.rs`).

From the faster sync, approved on 2026-12-22, with the requirement that the
RAM be easy to configure:
- a stage that looks up addresses and coins ahead of the writer
  (`crates/ingest/src/sync.rs`),
- the memory target in GB, the seventh argument of `index_chain`, which
  sizes the address cache (`crates/ingest/src/memory.rs`,
  `script_cache.rs` and `crates/ingest/examples/index_chain.rs`),
- LMDB `NO_READ_AHEAD` on both environments (`crates/index/src/lib.rs`
  and `utxo.rs`),
- reading the pages of the sorted `threads` rows on every core at the start
  of a save, before they are written (`crates/ingest/src/indexer.rs` and
  `crates/index/src/threads.rs`). Approved on 2026-12-22.

From the progress display, requested on 2026-12-22 (the block being indexed,
its share of the chain and its transactions, because the bar only moved at
each save):
- the `Indexing` event, and the line under the bar or every 5 seconds in a
  log: `Indexing block <h>/<target> (<p>%): <done>/<txs> txs`, or `Saving
  the blocks up to <h>/<target> (<p>%)...` (`crates/ingest/src/follow.rs`,
  `sync.rs` and `crates/ingest/examples/index_chain.rs`),
- the time of each save on the commit line, split into its four parts
  (`threads`, coins, index commit, coin commit).

From the save size, after a request on 2026-12-22 to try more than 200,000
transactions per save (making it an argument was not part of the request,
and it passed review):
- the transactions per save as the eighth argument of `index_chain`,
  default 200,000 (`crates/ingest/examples/index_chain.rs`).

From #23 (the day rollups), approved on 2026-12-22 after the plan was
posted. The sweep and the catch-up are how #23 is built, not separate
approvals:
- `day_rollups`, its mark and the sweep that counts finished days before
  each save, whose time is part of the `threads` part of the save time
  (`crates/ingest/src/indexer.rs`, `sync.rs`, `crates/index/src/rollups.rs`),
- an index without rollups gets them when `Syncer::open` runs the same
  sweep, a million transactions per commit (`crates/ingest/src/sync.rs`),
- a rollback to the mark's block or below it is refused
  (`crates/ingest/src/rollback.rs`).

From #24 (weeks, months and years), where building it now was approved on
2026-12-22:
- the levels are summed from `day_rollups` on request and nothing is
  stored (`crates/index/src/rollups.rs`, `crates/codec/src/records/rollups.rs`),
- `IndexError::RollupOverflow` for a sum that does not fit in a u32
  (`crates/index/src/lib.rs`).

From #26 (miner tags), where starting on it was approved on 2026-12-22:
- the `addr_flags` database and its `MINER` bit, written with the day
  rollups by the same sweep (`crates/index/src/flags.rs`,
  `crates/codec/src/records/flags.rs`, `crates/ingest/src/indexer.rs`),
- an index with day rollups but no tags is refused with
  `ResumeError::NoMinerTags` (`crates/ingest/src/sync.rs`), and `follow`
  makes the same check first of all (`crates/ingest/src/follow.rs`). The
  "From #25" entry below replaced this check.

From #25 (edges between addresses), approved on 2026-12-23:
- `day_edges` and `big_edge_txs`, with a transaction of more than 10,000
  links (`MAX_EDGE_PAIRS`) kept as a `big_edge_txs` row whose links are
  worked out on request (`crates/index/src/edges.rs`,
  `crates/codec/src/records/edges.rs`).

From #25, still waiting for maintainer approval: the code is built on `m3`
and reviewed, but these mechanics are not confirmed yet, so they are not
approved. Do not treat them as settled until they are:
- the edges of a day written in slices of input addresses, each slice up
  to a fiftieth of the entered RAM limit (`crates/ingest/src/memory.rs`,
  `crates/ingest/src/indexer.rs`),
- the sweep running after the save, in its own commits, and no longer
  inside the save (`crates/ingest/src/sync.rs`),
- the derived version, `DERIVED_VERSION` in `metadata` (in
  `crates/index/src/rollups.rs`), which replaced #26's tag check: an
  index whose rollups, tags and edges are from another version of the
  program is refused with `ResumeError::Outdated`
  (`crates/ingest/src/sync.rs`), and `follow` makes the same check first
  of all (`crates/ingest/src/follow.rs`).

From #27 (clusters), approved on 2026-12-23:
- the `cluster_members` table, which lists the addresses of a group
  (`crates/index/src/clusters.rs`, `crates/codec/src/records/clusters.rs`),
- a grouping stops 101 blocks below the tip (`UNDO_BLOCKS` + 1), so a
  reorg, which can undo up to 100 blocks, never breaks a group
  (`crates/index/src/clusters.rs`, `crates/ingest/src/rollback.rs`).

From #27 (clusters), #28 (the CoinJoin rule) and #29 (cluster rollups),
still waiting for maintainer approval: the code is built on `m3` and
reviewed, but these mechanics are not confirmed yet, so they are not
approved. Do not treat them as settled until they are:
- `addr_clusters`, the generation byte in the keys of it and of
  `cluster_members`, and the `clusters_state` value in `metadata`
  (generation, through height, filter version, covered day, CoinJoin
  limit; 17 bytes) (`crates/index/src/clusters.rs`,
  `crates/codec/src/records/clusters.rs`),
- the grouping run once at the end of an `index_chain` run that reached
  its last height, with the line `Clusters: grouped up to block <h>, <n>
  likely CoinJoins left out` (or `Clusters: already grouped up to block
  <h>` when nothing changed) and a memory check of 13 bytes per address
  against the entered RAM limit (`crates/ingest/src/clusters.rs`,
  `crates/ingest/src/memory.rs`, `crates/ingest/examples/index_chain.rs`),
- the likely CoinJoin rule, `FILTER_VERSION` = 1: a transaction with at
  least N distinct input addresses and at least N outputs of the same
  amount joins no addresses into a group, and is still indexed and counted
  like any other (`crates/codec/src/coinjoin.rs`,
  `crates/ingest/src/clusters.rs`). N is configurable, 5 by default
  (`DEFAULT_COINJOIN_MIN`), refused under 2 (`LEAST_COINJOIN_MIN`) and
  stored in `clusters_state`: decided on 2026-12-23 (#22), and built on
  `m3`. A different N regroups from the existing data, never a new sync,
  and a run keeps the stored N,
- `cluster_day_rollups` (#29), a database of what each group of two or
  more did each day, counted in a second pass over `links` after the groups
  are written, with the covered day in the state and a transaction counted
  once per group and side, CoinJoins included. An address in no group is
  read from `day_rollups`, cut at the same covered day
  (`crates/index/src/clusters.rs`, `crates/ingest/src/clusters.rs`,
  `crates/codec/src/records/rollups.rs`).

From #60 (the sync follows the entered RAM limit), approved on
2026-12-23 (the code is built on `m3` and reviewed):
- the smallest limit is 1 GB (`MIN_GB`, from `smallest_limit()` in
  `crates/ingest/src/memory.rs`), where it was 10 GB, and a target under
  it is refused with `MemoryError::TooSmall`,
- a number of transactions per save entered that does not fit the limit
  is refused at the start, naming the largest that does
  (`MemoryError::SaveTooLarge`, `crates/ingest/src/memory.rs`),
- a save that ends early, before a block whose priced bytes would take it
  past its share of the limit, besides ending at the number of
  transactions entered (`save_price` in `crates/ingest/src/memory.rs`,
  `crates/ingest/src/sync.rs`),
- the memory line of `index_chain` naming the split: the address cache,
  the blocks in flight and the most a save may take
  (`impl Display for Memory` in `crates/ingest/src/memory.rs`, printed by
  `crates/ingest/examples/index_chain.rs`).

From #30 (the index is the same bytes however it is built), approved on
2026-12-23:
- the `profiling` profile in the workspace `Cargo.toml` (release with
  debug info, built into `target/profiling`), which the `hash_index` and
  `profile_rollups` examples are run with, so that nothing rebuilds
  `target/release` next to a running sync.

From the restart speed-up, approved on 2026-12-22:
- asking peers only for the headers after the last indexed block when
  `follow` starts, instead of from the genesis
  (`crates/ingest/src/follow.rs`).

From the peer count rule, approved on 2026-12-22 and changed on
2026-12-23:
- the peer count is steered by the speed of the peers
  (`crates/ingest/src/multi_fetch.rs`). A slow peer is replaced only while
  the reader has to wait for blocks (approved on 2026-12-22). Each peer was
  expected to send at least 0.5 MB/s (first set at 1 MB/s, lowered on
  2026-12-22). That rule is replaced: it was decided on 2026-12-23 to fix
  the slow peers after the merge, so that a peer is judged after its first
  blocks and very slow ones are replaced much sooner (its finer mechanics
  are listed below as waiting for maintainer approval),
- at least 100 peers download at once, where the limit was at most 50.
  Decided on 2026-12-23 (`crates/ingest/src/multi_fetch.rs`).

From the slow peer fix (`3e09660`), built on `engine`, reviewed, and waiting
for maintainer approval. The fix was decided on 2026-12-23 (see above), and
these mechanics were not. Do not treat them as settled until they are:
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

From the 100 peers, built on `engine` and reviewed, but these mechanics are
not confirmed yet, so they are not approved. Do not treat them as settled
until they are:
- the number of peers as an argument of `index_chain` (the ninth, and the
  eighth of its `engine` form), 100 by default, and a download that adds
  at most as many peers again as that number
  (`crates/ingest/src/follow.rs`, `multi_fetch.rs` and
  `crates/ingest/examples/index_chain.rs`),
- the blocks handed out ahead following the number of peers (250 or two
  chunks a peer, whichever is more), a block on its way counted at the
  size of the recent ones and at its own size once the peer says it,
  before it is read, and a peer whose block does not fit the memory
  keeping its connection and waiting until it does (`FetchError::NoRoom`,
  `fa37078`), and a helper for a slow next chunk while there is still new
  work (`crates/ingest/src/multi_fetch.rs` and `fetch.rs`),
- the `FewerPeers` event and the `Memory:` line that says the limit holds
  fewer downloads of large blocks than the peers asked for
  (`crates/ingest/src/follow.rs`, `crates/ingest/examples/progress/mod.rs`),
- the display that the LMDB index and the engine share, from one module
  (`crates/ingest/examples/progress/mod.rs`).

From the engine (#59), built on `engine` and reviewed, but these mechanics
are not confirmed yet, so they are not approved. Do not treat them as
settled until they are:
- `index_chain engine <addr> <window> <folder> <network> <last-height|tip>
  <memory-gb> [batch-txs] [peers]`, which indexes into an engine folder
  and replaced the `engine_sync` example. The LMDB command is unchanged
  and is any command that does not start with `engine` (replaced by #64,
  below: the engine needs no word, and the LMDB command comes after
  `lmdb`). A folder given for an LMDB index that holds other files, such as
  an engine folder, is refused and left as it is, and one with only a
  `lock.mdb` counts as empty (`crates/ingest/src/command.rs`,
  `crates/ingest/examples/index_chain.rs`),
- the speed shown in the block progress: the MB/s received from all peers
  in the last 5 seconds, and the blocks and headers a second and the time
  left over the last minute, where they were taken over the whole run, and
  chunks of one block until a block has said how large they are
  (`crates/ingest/examples/progress/mod.rs`, `crates/ingest/src/follow.rs`
  and `multi_fetch.rs`),
- the `hash_store` example, which prints a SHA-256 of each table of an LMDB
  index or an engine folder, or compares the two and names each table
  that differs, with the first key that does
  (`crates/ingest/examples/hash_store.rs` and
  `crates/ingest/src/store_digest.rs`), run with the `profiling` profile
  on two stores that end at the same block and that no sync is writing
  to.

From #15, approved on 2026-12-22:
- the `Reorg: rolled back N block(s), now at height H` line that
  `index_chain` prints (`crates/ingest/examples/index_chain.rs`).

From #64 (the config file), decided on 2026-12-24:
- one TOML file, `~/.config/satoscope/satoscope.toml`, holds every setting
  and is the one source for them. It is only ever read, never written or
  made (`crates/ingest/src/config.rs`),
- the engine is the default, with no word typed. The LMDB index gets no
  more work. Its removal is expected and not decided, so nothing of it is
  removed (`crates/ingest/src/command.rs`),
- the address defaults to `seeds` and the window to 16,
- the LMDB index comes after the word `lmdb` and reads no config file,
- `index_chain regroup [folder] [memory-gb]` makes the groups again with the
  file's `coinjoin_min` and syncs nothing. A run keeps the limit the groups
  were made with and says so when the file asks for another
  (`crates/ingest/src/follow.rs`, `engine_store.rs`),
- `folder` in the file is a full path or starts with `~/`.

The argument positions named above for `index_chain` are those of the LMDB
command, which since #64 comes after `lmdb`.

From #64, built on `m4`, but these mechanics are not confirmed yet, so they
are not approved. Do not treat them as settled until they are:
- what is typed wins over the file, and the file over the defaults,
- a wrong file, unknown setting or bad value is refused with its line, and
  a run that takes settings from the file prints which,
- an LMDB command from before, without `lmdb`, is stopped when its fourth
  argument is not a network or its folder holds an LMDB index, and the word
  `engine` in front is still accepted and means nothing,
- the `toml` and `serde` dependencies of `ingest`.

This list is closed. Anything else beyond the issue text needs a decision.

Part of the approved schema v4 plan (2026-12-22): the lookup stage also reads
the last `threads` row of each address it finds, which holds the balance the
writer starts from (`crates/ingest/src/sync.rs`).
