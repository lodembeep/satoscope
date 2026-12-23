# Satoscope Database Schema

Version: 4
Status: Approved by the person on 2026-12-22. Built on branch `m3`, where the
code writes it, and reviewed. Frozen once it is merged.

v4 adds amounts and balances to v3. A v3 index or UTXO map is not migrated:
it is refused (see "Layout version"). `docs/Phase 2.md` describes the v4
code.

## What is stored

The index holds the map: which addresses exist, when each first appeared,
which addresses each transaction links, how much each address sent and
received in it, and each address's balance after it. It stores no txids,
scripts or coin-level data. Other transaction details are fetched from a
peer on demand, by the block at the transaction's height and the
transaction at its index.

Not stored: fees (a fee is the inputs minus the outputs of a transaction,
and the sum per address makes it derivable), and the amounts of `OP_RETURN`
outputs, which are not indexed at all.

On top of these, `day_rollups` (see its section) holds counts of
transactions per address per day. It is derived from `blocks` and `links`
and can be rebuilt from them. `addr_flags` (see its section) holds a flags
byte for the addresses that coinbases pay, written together with the daily
counts.

## General rules

- Four databases share one LMDB environment.
- One writer, multiple readers.
- All integers use big-endian encoding.
- Fixed-size fields have no additional framing.
- Rust memory layout is never used as a serialization format.
- Nothing is rewritten: every row is written once and never updated.

## Hash conventions

All hashes are stored as raw 32-byte digest output, never truncated.

- Block hashes: raw double-SHA256 digest.
- Script identity: SHA256(scriptPubKey).

No byte reversal is performed during storage.

## Primitive types

| Type | Representation |
|---|---|
| Height | u32 BE |
| TxIndex | u32 BE |
| AddrId | u32 BE |
| Amount | u64 BE, in satoshis |
| Balance | u64 BE, in satoshis |

## Addresses

An address is a distinct scriptPubKey. Outputs whose scriptPubKey starts
with `OP_RETURN` are not addresses: they get no id and appear nowhere in the
index.

## Address ID allocation

- ID 0 is the genesis address (the scriptPubKey of the genesis coinbase
  output), inserted by hand.
- IDs are allocated in chain order: by height, then tx_index, then vout.
- IDs increase monotonically along the chain. They are not reused, with one
  exception: rolling back a block (#15) gives back
  the ids it created. Its `addr_dict` rows, from its `first addr_id` up, are
  deleted, so IDs keep following chain order and the next id is again the
  number of `addr_dict` rows. The UTXO map must then hold no entry that
  points at an id given back: the coins the block created are removed from
  it.
- Maximum ID: u32::MAX. Exhaustion must return an error. This is what the
  LMDB index here allows. The storage engine (#59, on the local branch
  `engine`) can hold ids only up to `u32::MAX - 1`, since it marks a deleted
  row with all bits set, so `u32::MAX` is never an id there
  (`docs/engine-file-formats.md` on that branch).

Because IDs follow chain order, an address's first-seen block is found from
`blocks` alone (see below); nothing is stored per address for it.

## Database schemas

### blocks

| Field | Size |
|---|---:|
| Key: height | 4 B |
| Value: block hash | 32 B |
| Value: header time | 4 B |
| Value: first addr_id | 4 B |

Value size: 40 bytes.

`first addr_id` is the next unallocated addr_id at the start of this block.
An address was first seen in the last block whose `first addr_id` is less
than or equal to its id.

### addr_dict

| Field | Size |
|---|---:|
| Key: SHA256(scriptPubKey) | 32 B |
| Value: addr_id | 4 B |

Value size: 4 bytes.

### links

One row per transaction: the addresses on each side of it, with their
amounts.

| Field | Size |
|---|---:|
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Value: input count (u32 BE) | 4 B |
| Value: input entries (addr_id, amount) | 12 B each |
| Value: output entries (addr_id, amount) | 12 B each |

Key size: 8 bytes.
Value size: 4 + 12 * inputs + 12 * outputs bytes, where inputs and outputs
are the numbers of entries.

- Input addr_ids are the addresses of the coins spent by the inputs. The
  amount of an entry is the sum of the values of the coins that address
  spent in this transaction.
- Output addr_ids are the addresses of the outputs, `OP_RETURN` excluded.
  The amount of an entry is the sum of the outputs that pay that address in
  this transaction.
- Each side lists each address once, in order of first appearance (vin
  order for inputs, vout order for outputs), with its amounts summed.
- The output entry count is implied by the value size.
- A coinbase transaction has an input count of 0, except one that repeats
  an earlier coinbase: the coin it replaces is listed as its input (see
  "Sync state").
- A transaction whose outputs are all `OP_RETURN` still has a row, with no
  outputs.
- No number in this row is variable-length: the counts are `u32` and every
  entry is 12 bytes. The storage engine's files (#59, branch `engine`) do
  use variable-length integers, for the length of each row in `links.log`
  and in the blocks of its history files, and say so in their own document.

### threads

One row per address per transaction it appears in, on either side. The
side is read from the `links` row.

| Field | Size |
|---|---:|
| Key: addr_id | 4 B |
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Value: the address's balance after this transaction | 8 B |

Key size: 12 bytes.
Value size: 8 bytes.

All rows of an address are contiguous and in chain order, so an address's
whole thread is one range scan, and its balance at any point of it is the
value of the row at that point.

- The balance after a transaction is the balance after the address's
  previous row, plus the amount it received in this transaction, minus the
  amount it sent. An address on both sides gets the net. Its first row
  starts from 0.
- There is no separate balance table: the last row of an address is its
  current balance.
- The two coinbase transactions that repeat an earlier one (see "Sync
  state") subtract their lost coin, so a balance is what can still be spent.
  The genesis coin is counted in the balance of the genesis address, though
  it cannot be spent.

## Write order

- `blocks` and `links` are written in key order (append).
- `threads` rows are sorted by key within each commit batch before writing,
  so pages fill instead of splitting half empty. Balances are worked out
  in chain order first, since each one depends on the address's previous
  row.

## Storage estimate

Mainnet at the end of 2026: about 1.45B transactions, 1.56B addresses,
952k blocks. Estimate, assuming about 4 distinct addresses per transaction.
The v3 figures were 166 GB in all (links 40 GB, threads 70 GB). The v4
figures below are scaled from them for the bigger rows (12 B instead of 4 B
per `links` entry, 20 B instead of 12 B per `threads` row). They are not
measured.

| Database | Raw |
|---|---:|
| blocks | 0.04 GB |
| addr_dict | 56 GB |
| links | about 108 GB |
| threads | about 117 GB |
| Total | about 281 GB |

Expect more than that on disk with LMDB overhead. Measure on a real sync
before shrinking anything.

## Sync state (not part of the index)

Inputs name the coin they spend (txid, vout), not its address. During sync
a separate LMDB environment maps each unspent coin to its address:

| Field | Size |
|---|---:|
| Key: txid | 32 B |
| Key: vout (u32 BE) | 4 B |
| Value: addr_id | 4 B |
| Value: amount of the coin, in satoshis (u64 BE) | 8 B |

Value size: 12 bytes.

- An entry is deleted when its coin is spent.
- `OP_RETURN` outputs are never inserted.
- A coinbase can repeat the txid of an earlier one (two cases, heights
  91722/91880 and 91812/91842). It is recognised because its coin already
  exists in the map, not by its height. As in Bitcoin Core, the later one
  overwrites. The transaction is the same, so the overwritten coin has the
  same address and amount as the new one, and it can never be spent: its
  50 BTC is lost. The map and the undo records are unchanged by this. The
  lost amount is subtracted from the balance, and it is listed as an input
  of the repeating transaction in `links`, with its address and amount. So
  the balance after that coinbase is unchanged by the block. This is the
  case at blocks 91,842 and 91,880.
- The genesis coin is in this map, since the genesis block is indexed like
  any other. Bitcoin Core's own coin set does not have it, because it can
  never be spent. It is the one known difference between this map and
  Bitcoin's, besides one more that is possible: Core leaves out any output
  script over 10,000 bytes, and this map keeps it. Nobody has scanned real
  blocks for such a script, so whether any exists is not known.

The same environment also stores the height of the last block applied to it,
so that a crash between the two environments' commits can be repaired.
The index commits first, so after such a crash this height is lower than
the last `blocks` row. On start the two are compared:

- **Equal:** nothing to repair.
- **Lower, or missing:** the blocks in between are replayed into this map
  only. The index is not touched.
- **Higher:** no crash can cause this, so it is an error.

About 164M entries at the end of 2026 (peak 188M in late 2024). In v3 the
map took 12 to 16 GB on disk. With 8 B more per entry, scaled and not
measured, about 14 to 19 GB.

## Layout version

The layout version of both environments is 4. An index or a UTXO map at
version 3 is refused with a message that says so, and left untouched: there
is no migration. A sync from block 0 is needed, in new directories.

## Undo records

The `undo` database (see `docs/Phase 2.md`, section 6) is not part of this
schema. In v4 its records keep the value with each spent coin, next to its
address id, so that a rollback can give the coin back. They still hold no
txids beyond what the coin map keys need.

## Rollup buckets (issue #20)

The rollups of milestone M3 (#23 and the ones after it) add up activity per
bucket. The base bucket is one day. The person chose it in the plan for M3
("issue 20: day is the choice"). The rest of this section (UTC, the rule for
the day, the u32 width, the key order) was recommended in the plan for #20
and accepted on 2026-12-22. The person has not confirmed it word by word.

Why one day and not one block: `threads` and `links` already hold the detail
of every block. `threads` keys carry the height, so the blocks of one
address are a range scan, and `links` is keyed by height, so everything in a
block is one scan. A rollup per block would mostly repeat `threads` in time
order. The tip has about 6,560 days, which suits a time slider. A per-block
rollup would have almost one row per `threads` row, very roughly 150 GB on
the full chain, a guess and not a measurement. Zoomed in further than a day,
the map reads the blocks directly.

- **The day of a block** is `max(day of the previous block, header_time /
  86400)`, in UTC, with integer division. Block times can go back by up to
  about two hours, so a block never lands on an earlier day than the block
  before it, and days never go back. The first block is on the day of its
  own time.
- **The day number** is a u32 counting days from 1970-01-01 UTC, big-endian
  like every other number in this schema.
- **Nothing new is stored for it.** The day of a block is derived from the
  `blocks` table alone, by one pass over its rows in height order. A
  rollback or a crash needs nothing special: the day of a removed block goes
  away with it, and the days of the blocks that remain are the same as
  before.
- **Rollup keys** start with the day, then the id: `(day, id)`, both
  big-endian, so a window of time is one range scan.
- **The rollups stay activity counts.** They hold no amounts, even though the
  index stores them from v4. This is the rule of #23 and #25.

This changes nothing in the tables above, so the version stays 4. It needs
no new sync.

## day_rollups (issue #23)

Status: built on branch `m3` and reviewed. Counts only, no amounts. The version stays 4: the table is
derived, and it is rebuilt when an index that lacks it is opened.

One row per address per day on which it appears in a transaction, in a
database of its own in the main environment. With `addr_flags`, `day_edges`,
`big_edge_txs`, `addr_clusters`, `cluster_members` and `cluster_day_rollups`
(below) the environment
holds thirteen named databases (`MAX_DBS` is 13 in `crates/index/src/lib.rs`).

| Field | Size |
|---|---:|
| Key: day (u32 BE, see "Rollup buckets") | 4 B |
| Key: addr_id (u32 BE) | 4 B |
| Value: transactions with the address among their inputs (u32 BE) | 4 B |
| Value: transactions with the address among their outputs (u32 BE) | 4 B |

Key size: 8 bytes. Value size: 8 bytes.

- **Counting.** A transaction counts once for an address on each side it is
  on, however many inputs or outputs of that address it has (the `links`
  entries already list each address once per side). An address on both
  sides of a transaction counts on both. The input side of `tx_index` 0 is
  skipped: a coinbase has no input of its own, and one that repeats an
  earlier coinbase lists its lost coin as an input (see "Sync state"), which
  is not a spend. Its output side counts like any other. A count that does
  not fit in a u32 is an error.
- **The mark.** The key `rollups_through` in `metadata` holds two u32 BE: the
  last day written, and the last block of that day. It is written in the
  same transaction as the rows, so rows and mark never disagree. Without a
  mark nothing is written yet. Rows are appended in key order: days in
  order, and by `addr_id` within a day.
- **Which days are written.** A day is written once a later block exists
  and its last block is at least `UNDO_BLOCKS` + 1 (101) below the tip of
  the index. `UNDO_BLOCKS` is 100, the depth a rollback can reach. So no
  rollback can remove a block of a day that is already written, and the
  daily counts always end about 100 blocks, and up to a day, behind the
  newest block. A run that stops at a chosen last height leaves the same
  gap below that height. The newest stretch is for the map to read from
  `links` directly.
- **When.** After each save, the sweep counts the days that qualify, from
  `blocks` and `links`, in transactions of its own, and moves the mark.
  Nothing is held in memory between saves. Since #25 it no longer runs
  inside the save's transaction (see "day_edges and big_edge_txs").
- **Rollback.** A rollback to the block of the mark, or below it, is refused
  with an error, and nothing changes. The block after the mark ended its day,
  and removing it would let a new block fall into a day that is already
  written. With the delay above this cannot
  happen while the undo window and the delay match. Rows are never removed
  by a rollback. After a rollback the rows stay as they were at the higher
  tip, which are still right since they only cover blocks that cannot leave.
  So two indexes of the same chain can differ in `day_rollups` and in the
  mark in `metadata`, depending on how high each tip has been, until the
  chain grows past the days one of them is missing.
- **Crash.** A day's rows and the mark commit together, in the last
  transaction of the sweep for that day. A crash leaves the index at a save,
  with the mark behind, and the next sweep catches up: a late sweep is
  always safe, because a day is written only when its last block is more
  than `UNDO_BLOCKS` below the committed tip.
- **An older index.** An index made before the rollups has no mark. When it
  is opened, the days that qualify are written, about 1,000,000
  transactions per commit (it stops after the day that reaches that number),
  until none is left. It needs no new sync.

Sizes are estimates, not measurements: a few MB at 100,000 blocks, and by a
rough guess about 100 GB on the full chain.

## Weeks, months and years (issue #24)

Status: built on branch `m3` and reviewed. Counts only, no amounts. The
version stays 4.

The coarser levels are not stored. They are summed from `day_rollups` when
they are asked for (`RollupsDb::bucket` in `crates/index/src/rollups.rs`),
so there is no new table, no new key, and nothing to rebuild or roll back.

- **Buckets.** A bucket is named by its first day, so every level is keyed
  like the days, `(day, addr_id)`. Weeks run Monday to Sunday. Months and
  years follow the Gregorian calendar, in UTC. A week that began before
  1970-01-01 (a Thursday) starts on day 0. The calendar is computed from
  day numbers, with no new dependency.
- **The sum.** The rows of every day of the bucket are read in one range
  scan, and the counts of each address are added up, checked, and returned
  sorted by `addr_id`, with the bucket's first day and the first day of the
  next one. A sum that does not fit in a u32 is
  `IndexError::RollupOverflow` (`addr_id N has more than 2^32 transactions
  in one bucket`).
- **A complete bucket.** The result says whether every day of the bucket is
  in the rollups. It is complete when the bucket's last day is at or before
  the day of the mark, or before the day of the block that follows the mark
  (that block ended the mark's day, so no day before its own can get a row
  any more, and the days in between have no block). Without a mark, no
  bucket is complete. A bucket that reaches past that point is partial,
  usually the latest one: the daily counts end about 100 blocks behind the
  newest block, and the map reads that stretch directly.
- **The limit.** This is meant for the goal of 100,000 blocks, where a
  bucket is a small scan. A full chain would need the levels stored. By a
  rough estimate, not a measurement, a month near the tip of the full chain
  would take seconds to sum and a year minutes. Storing the levels is not
  designed and not part of #24.

## addr_flags (issue #26)

Status: built on branch `m3` and reviewed. The version stays 4.

One byte of flags per tagged address, in a database of its own in the main
environment, keyed by `addr_id`.

| Field | Size |
|---|---:|
| Key: addr_id (u32 BE) | 4 B |
| Value: flags | 1 B |

- **Only tagged addresses have a row.** An address with no row has no flags.
- **The one bit** is `MINER` = 1: the address received an output of a
  coinbase. Every output address of the transaction at `tx_index` 0 of a
  block is tagged. The genesis address is tagged too.
- **Written with the daily counts,** by the same sweep, in the same commit,
  with the same delay and the same mark. So a block's tags are written only
  once the block is out of reach of a rollback (see "day_rollups"), no
  rollback touches them, and a crash leaves nothing to repair. A rollback
  leaves the tags that were written, like the daily counts.
- **A write replaces the byte.** With one bit that is enough. Once a second
  bit exists, a write must read the old byte first and add its bit to it.
- **Derived.** The tags can be rebuilt from `blocks` and `links`. An index
  that has no daily counts yet gets both, the counts and the tags, when it
  is opened. An index whose derived tables are from another version, which
  includes one made before the tags existed, is refused before anything is
  changed (see "The derived version" in the next section). `follow` checks
  this first of all, before it finishes a pending rollback and before it
  connects to any peer.

## day_edges and big_edge_txs (issue #25)

Status: built on branch `m3` and reviewed. Counts only, no amounts. The
layout version stays 4.

The links between addresses, per day. In every transaction each input
address links to each output address, once. Two databases of their own in
the main environment (`MAX_DBS` was 10 with them, 12 with the cluster tables of #27 and is 13 since #29), written by the same sweep as the
daily counts, with the same delay and the same mark.

| Table | Key | Value |
|---|---|---|
| `day_edges` | day (u32 BE), from (addr_id of an input), to (addr_id of an output): 12 B | the number of the day's transactions that made the link (u32 BE): 4 B |
| `big_edge_txs` | day (u32 BE), height (u32 BE), tx_index (u32 BE): 12 B | empty |

A row of `day_edges` is 16 B raw, and about 26 B in the database with its
own overhead (an estimate, not a measurement).

- **What counts as a link.** `from` is an address among the transaction's
  inputs and `to` an address among its outputs. An address to itself
  (`from` equal to `to`) is not a link: that is a self link, and only that
  is skipped. Change that goes to another address than the inputs is a link
  like any other. The transaction at `tx_index` 0 makes none. This reading
  of "self link" is how it is built, and the person has not confirmed it yet.
- **Big transactions.** A transaction with more than `MAX_EDGE_PAIRS`
  (10,000) links has no `day_edges` rows. It gets a `big_edge_txs` row, and
  its links are worked out from its `links` row when they are read, one at a
  time, never held as a list. The 10,000 is how it is built, and the person
  has not confirmed it yet either.
- **Reading.** `EdgesDb::bucket` is the one reader. For a day, week, month
  or year it adds the `day_edges` rows and the links of the big
  transactions, up to the mark's day, and says whether the bucket is
  complete (as for the daily counts). A sum over 2^32 is an error, and so
  is a `big_edge_txs` row whose `links` row is missing.
- **Slices.** A day's links are counted a slice at a time, so a busy day
  never has to fit in RAM. A slice holds the links whose input address is
  from a given address on. It ends before the first input address that
  would take it over its size, so each input address is in one slice,
  whole. The size is a fiftieth of the entered memory target, at 64 B a
  link (an estimate: 200 MB, about 3.1 million links, at 10 GB, which the
  sync assumes without a target; 20 MB at the smallest target, 1 GB). One
  input address alone is never cut, so a wallet that pays millions of
  different outputs in a day can make a slice larger than its share. Only
  the first slice, from address 0, keeps the big transactions.
- **The sweep.** It runs after each save, in transactions of its own, one
  slice per commit. The last slice of a day commits with the day's rollups,
  tags, the mark and the derived version. Rows of days after the mark are
  what a stopped sweep left. They are never read, because `bucket` stops at
  the mark's day, and the next sweep deletes them first. A reader never sees
  half a day.
- **Rollback.** A rollback leaves the edges, like the daily counts, and a
  rollback to the mark's block or below it is refused.
- **The derived version.** `derived_version` in `metadata`, `DERIVED_VERSION`
  = 1 in `crates/index/src/rollups.rs`, covers the tables that the sweep writes:
  `day_rollups`, `addr_flags`, `day_edges` and `big_edge_txs`. It is written
  with the mark. An index whose mark has another version, or none, was made
  by an older program: it is refused with `ResumeError::Outdated` (`the day
  rollups, miner tags and edges of this index are from another version: sync
  it again from block 0 into new directories`), by `Syncer::open` and by
  `follow` before they change anything. This includes every index made on
  `m3` before #25. An index with no mark gets the sweep when it is opened.
  The next derived table that the sweep writes must raise `DERIVED_VERSION`.
  The layout version of the main tables stays 4.

## addr_clusters, cluster_members and cluster_day_rollups (issues #27, #28 and #29)

Status: built on branch `m3` and reviewed. No amounts are stored. The layout
version stays 4.

Groups of addresses that were spent together: the input addresses of one
transaction likely belong to one owner. Three databases of their own in the
main environment (`MAX_DBS` is 13), and one key in `metadata`.

| Table | Key | Value |
|---|---|---|
| `addr_clusters` | generation (u8), `addr_id` (u32 BE): 5 B | the cluster id (u32 BE): 4 B |
| `cluster_members` | generation (u8), cluster id (u32 BE), `addr_id` (u32 BE): 9 B | empty |
| `cluster_day_rollups` (#29) | generation (u8), day (u32 BE), cluster id (u32 BE): 9 B | the group's transactions as input (u32 BE) and as output (u32 BE): 8 B |

- **Rows only for groups of two or more.** An address that is in a group of
  two or more has a row in `addr_clusters` and one in `cluster_members`,
  the smallest address of the group included. An address with no row is a
  group of its own, and its cluster is its own `addr_id`. Rows of single
  addresses are never written.
- **The cluster id** is the smallest `addr_id` in the group. It does not
  depend on the order in which transactions are read.
- **What joins addresses.** Every input address of a transaction is joined
  to the others of that transaction, except in the transaction at
  `tx_index` 0: a coinbase has no input of its own, and the input that a
  repeated coinbase lists is the coin it made unspendable, not a spend. A
  likely CoinJoin joins nothing either, since its inputs belong to
  strangers (#28, the rule of #22): a transaction with at least N distinct
  input addresses and at least N outputs of the same amount, whatever the
  amount (`crates/ingest/src/coinjoin.rs`). It is still indexed and counted
  like any other transaction: `links`, `threads`, the daily counts and the
  day edges are unchanged. #22 is decided, on 2026-12-23: N is configurable,
  5 by default (`DEFAULT_COINJOIN_MIN`) and refused under 2
  (`LEAST_COINJOIN_MIN`). It is stored in the state, and a different N
  makes the next grouping replace the old one, from `links` and
  `day_rollups`, with no new sync.
  The rule has one known limit: `links` keeps one amount per address and
  side, so several equal outputs to one address read as one output, and
  count once. No CoinJoin tool pays one address twice, and where it happens
  the transaction is missed and not skipped wrongly.
- **The state.** The key `clusters_state` in `metadata` holds 17 bytes: the
  current generation (u8), `through` (u32 BE), the last block whose
  transactions are grouped, the filter version (u32 BE) (0 was no filter, 1 is
  the likely CoinJoin rule, `FILTER_VERSION`, raised with any change to the
  rule), the covered day (u32 BE, below), `u32::MAX` for none, and the
  CoinJoin limit N (u32 BE, #22) the grouping was made with. A state of 13
  bytes, from before the limit was stored, reads as no grouping: the next
  grouping starts over and deletes the rows of both generations first. There
  is no state until a grouping has finished, and then `ClustersDb::cluster_of`
  returns nothing: the cluster of an address is not known, as against known to
  be its own. Before #29 the key was `clusters` and held 9 bytes, without the
  covered day. A grouping that only has the old key has no state: it is never
  read, and the next grouping deletes the rows of both generations first and
  removes the old key when it writes its own state.
- **Generations.** A grouping writes its rows under a generation byte, 0 for
  the first and the other one of 0 and 1 for each one after. The old
  grouping stays readable while the new one is written and after a crash.
  The order is: delete the rows a stopped grouping left under the new
  generation, write the new rows in commits of at most 1,000,000 rows, write
  the state (the last write, which makes the new grouping current), then
  delete the old generation, in commits of at most 1,000,000 rows of each of
  the two tables. A crash
  leaves either the old grouping current or the new one, and rows of the
  other generation that the next grouping deletes first. The rollups of #29
  are written after the member rows and before the state, under the same
  generation, and deleted with it. The rows of two
  groupings of the same chain are the same but for the generation byte, so a
  check that two builds agree (#30) compares them without that byte.
- **Height.** A grouping covers the blocks up to the tip of the index less
  `UNDO_BLOCKS` (100) less one, so no rollback reaches it. If the tip is
  lower than that, there is no block to group. A grouping that already
  covers that height, made with the current filter version and the same
  CoinJoin limit, is left as it is, and only the rows of the other
  generation that a stopped grouping left are deleted. A grouping made with
  another filter version or limit, or with another covered day (the day
  rollups moved on), is made again.
- **Memory.** The grouping of the addresses needs 13 bytes for each address
  up to that height (the parent of each address in the union-find, the pairs
  to sort and a bit for each group's root, rounded up). Since #29 the check
  also counts the pass that writes `cluster_day_rollups`, whose formula is
  left out here until it settles. It is checked against the entered RAM limit
  before anything on disk is changed. These are estimates from the code, not
  measurements. They leave out LMDB's own pages, about 20 to 40 MB per table
  during a write.
- **Cluster rollups (#29).** `cluster_day_rollups` holds what each group of
  two or more did on each day: how many transactions had the group among
  their inputs, and how many among their outputs, as `day_rollups` does for an
  address. The same function counts both (`count_tx`, which takes the
  mapping from an address to what it is counted for: itself for the sweep,
  its group for the clusters). A transaction counts once for a group on each
  side, however many of its addresses are in the group. A transaction with
  an input address and an output address in the same group counts once on
  each side. The input side of `tx_index` 0 is skipped, as for an address. A
  likely CoinJoin is counted like any other transaction: the rule only keeps
  it from joining addresses. A lone address has no row here: its counts are
  its own `day_rollups` rows, and a reader takes them from there.
- **The covered day.** The rollups of the clusters and the daily counts of
  the addresses must stop at the same day, so the groups and the lone
  addresses add up. The covered day is the last day whose blocks are all at
  or below both the height the grouping reaches (`through`) and the block of
  the mark of `day_rollups`: it is the day of the block after the lower of
  the two, minus one. There is none if no day is finished yet. A day is the
  day of its block's header time, but never before the day of the block
  before it, so the days only grow with the height, and the covered day is a
  day whose blocks are all counted, also when time runs backwards between
  blocks.
- **Rollback.** A rollback does not touch the clusters. One to a block below
  `through` is refused (`RollbackError::BelowGrouping`) before anything is
  written. It cannot be reached today: the undo records reach back 100 blocks
  from the tip, and a grouping stops 101 blocks below it. See `docs/Phase 2.md`,
  section 6, "Reorgs and rollback".
- **Reading.** `ClustersDb::cluster_of` and `ClustersDb::bucket` are the
  readers. `bucket(level, day)` gives the bucket of that level that holds
  the day, as the sums for the addresses do (a week, month or year is summed
  from days on request, nothing more is stored): a group's counts come from
  its own `cluster_day_rollups` rows, and an address with a `day_rollups` row
  and no row in `addr_clusters` is a group of its own and counts from that
  row. Both are cut at the covered day, and the bucket is complete only if
  its last day is at or before it. It gives nothing if there is no grouping,
  and an empty partial bucket if no day is covered. A sum that does not fit
  in a u32 is `IndexError::RollupOverflow`, with the cluster id in the field
  that is called `addr_id`. A reader that reads the `clusters_state` and the
  rows itself must do both in one read transaction, or the state may name a
  generation that is deleted by the time the rows are read. `bucket` does, and
  a reader that opened its transaction before a new grouping went current
  keeps reading the old grouping unchanged. The tables are not part of the
  derived version that the sweep writes: an index without a state is not
  refused, it has no grouping.

## Changes since the freeze

- 2026-12-21: the sync state stores the height of its last applied block,
  for crash resume (#13). The index tables are unchanged, so the version
  stays 3.
- 2026-12-22: ids are no longer "never reused". A rollback gives back the
  ids of the blocks it removes, so ids keep following chain order (decided
  by the person, matching the plan in #15). Rollback is built. The index
  tables are unchanged, so the version stays 3. The undo records it needs
  live in their own `undo` database in the same environment. They are not
  part of this schema and are described in `docs/Phase 2.md`, section 6.

- 2026-12-22: schema v4. The person approved storing amounts and balances,
  lifting the rule that nothing of the kind is stored. `links` entries gain
  an amount, `threads` rows gain the balance after the transaction, and the
  coin map gains the coin's value. A v3 index is refused, not migrated.
  Approved, built on branch `m3` and reviewed.
- 2026-12-22: issue #20 is decided, the base bucket of the rollups is one
  day. See "Rollup buckets". No table changes, so the version stays 4.
- 2026-12-22: `day_rollups` (#23), a derived table of daily activity counts
  per address, built on branch `m3` and reviewed. It adds a database and
  a key in `metadata`, and no change to the tables above, so the version
  stays 4. See "day_rollups".
- 2026-12-22: weeks, months and years (#24), summed from `day_rollups` on
  request and not stored, built on branch `m3` and reviewed. No change
  to the tables, so the version stays 4. See "Weeks, months and years".
- 2026-12-22: `addr_flags` (#26), a flags byte per address with the miner
  bit, written with the daily counts, built on branch `m3` and reviewed.
  It adds a database, and no change to the other tables, so the version
  stays 4. An index with daily counts but no tags is refused. See
  "addr_flags".
- 2026-12-22: `day_edges` and `big_edge_txs` (#25), the links between
  addresses per day, and a derived version in `metadata` for the tables the
  sweep writes. Built on branch `m3` and reviewed. It adds two databases and
  a key, and no change to the other tables, so the layout version stays 4.
  The sweep now runs after each save, in transactions of its own, and an
  index with another derived version is refused. See "day_edges and
  big_edge_txs".
- 2026-12-22: `addr_clusters` and `cluster_members` (#27), the groups of
  addresses spent together, and the `clusters` state in `metadata`. Built on
  branch `m3` and reviewed. It adds two databases and a key, and no change to
  the other tables, so the layout version stays 4. See "addr_clusters,
  cluster_members and cluster_day_rollups".
- 2026-12-23: `cluster_day_rollups` (#29), what each group did each day.
  Built on branch `m3` and reviewed. It adds a database
  (`MAX_DBS` 13) and moves the state to the key `clusters_state` with a
  covered day (13 bytes, was 9). The other tables are unchanged, so the
  layout version stays 4, and a grouping made before #29 is never read and is
  deleted by the next one.
- 2026-12-23: the CoinJoin limit of #22 is stored with the groups. The state
  grows from 13 to 17 bytes (the limit N, u32 BE, at the end), and a state of
  13 bytes reads as no grouping. The other tables are unchanged, so the
  layout version stays 4. Built on branch `m3` and in review.

## Scope

This specification defines the binary storage contract.

LMDB initialization, transactions, database access and the sync state's
caching are out of scope.
