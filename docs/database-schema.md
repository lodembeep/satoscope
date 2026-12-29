# Satoscope Database Schema

Version: 5
Status: v4 was approved on 2026-12-22, and is on `main` since pull request
#61. v5 was decided on 2026-12-29, and is on `main` since pull request #67.

v4 added amounts and balances to v3. v5 adds what a walk needs to follow
coins from transaction to transaction: `sources`, `spends`, and with each
unspent coin the transaction that made it.

This document says what the index holds: the tables, their rows and the rules
they follow. The storage engine (#59) keeps them in its own files, described
in `docs/engine-file-formats.md`, and `docs/Phase 2.md` describes the code. A
table here is a list of rows in key order, which is how `hash_store` lays them
out to compare two indexes. The LMDB index, which held these tables first, was
removed in M4 (#68).

## What is stored

The index holds the map: which addresses exist, when each first appeared,
which addresses each transaction links, how much each address sent and
received in it, each address's balance after it, and for each coin which
transaction made it and which spent it. It stores no txids or scripts. Other transaction details are fetched from a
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

- One writer, multiple readers.
- All integers use big-endian encoding.
- Fixed-size fields have no additional framing.
- Rust memory layout is never used as a serialization format.
- A row of `blocks`, `addr_dict`, `links`, `sources`, `spends` and `threads`
  is written once and never updated. Only a rollback removes rows.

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
  number of `addr_dict` rows. No unspent coin may then point at an id given
  back: the coins the block created are removed.
- Maximum ID: `u32::MAX - 1`, since the engine marks a deleted row with all
  bits set. Exhaustion must return an error.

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
  entry is 12 bytes. The engine's files use variable-length integers, for the
  length of each row in `links.log` and in the blocks of its history files,
  and say so in their own document.

### sources

One row per transaction, keyed like `links`: the coins it spends, in `vin`
order. It is what a walk back reads.

| Field | Size |
|---|---:|
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Value, per coin: maker height | 4 B |
| Value, per coin: maker tx_index | 4 B |
| Value, per coin: addr_id | 4 B |
| Value, per coin: amount, in satoshis | 8 B |

Key size: 8 bytes.
Value size: 20 bytes for each coin spent.

- The maker is the transaction that made the coin.
- Coins are not summed by address, unlike in `links`.
- A coinbase spends none, so its row is empty. That holds for the two that
  repeat an earlier one as well: their `links` row lists the lost coin as an
  input, but no walk goes through it.

### spends

One row per spent coin. It is what a walk forward reads.

| Field | Size |
|---|---:|
| Key: addr_id | 4 B |
| Key: maker height | 4 B |
| Key: maker tx_index | 4 B |
| Key: vout | 4 B |
| Value: spender height | 4 B |
| Value: spender tx_index | 4 B |

Key size: 16 bytes.
Value size: 8 bytes.

- A coin with no row is not spent. `OP_RETURN` outputs are never coins, and
  the two coins a repeated coinbase made unspendable get no row.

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

## Order of work

Balances are worked out in chain order, since each one depends on the
address's previous row.

## Size

Mainnet at the end of 2026: about 1.45B transactions, 1.56B addresses,
952k blocks. The figures below are the size of the logical rows, assuming
about 4 distinct addresses per transaction. They are scaled estimates, not
measurements, and not what the engine takes on disk, which stores several of
these tables in another form. `sources` and `spends` assume about 3.7 billion
spent coins.

| Table | Raw |
|---|---:|
| blocks | 0.04 GB |
| addr_dict | 56 GB |
| links | about 108 GB |
| threads | about 117 GB |
| sources | about 74 GB |
| spends | about 89 GB |
| Total | about 444 GB |

## Sync state (not part of the index)

Inputs name the coin they spend (txid, vout), not its address. The engine
keeps the unspent coins, each with its address, amount and maker:

| Field | Size |
|---|---:|
| Key: txid | 32 B |
| Key: vout (u32 BE) | 4 B |
| Value: addr_id | 4 B |
| Value: amount of the coin, in satoshis (u64 BE) | 8 B |
| Value: maker height (u32 BE) | 4 B |
| Value: maker tx_index (u32 BE) | 4 B |

Value size: 20 bytes.

- An entry is deleted when its coin is spent.
- `OP_RETURN` outputs are never inserted.
- A coinbase can repeat the txid of an earlier one (two cases, heights
  91722/91880 and 91812/91842). It is recognised because its coin already
  exists in the map, not by its height. As in Bitcoin Core, the later one
  overwrites. The transaction is the same, so the overwritten coin has the
  same address and amount as the new one, and it can never be spent: its
  50 BTC is lost. The coin keeps its address and amount,
  and its maker is now the later transaction. The lost amount is subtracted
  from the balance, and it is listed as an input of the repeating
  transaction in `links`, with its address and amount. So the block leaves
  the balance unchanged. This is the case at blocks 91,842 and 91,880.
- The genesis coin is among these coins, since the genesis block is indexed like
  any other. Bitcoin Core's own coin set does not have it, because it can
  never be spent. It is the one known difference between these coins and
  Bitcoin's, besides one more that is possible: Core leaves out any output
  script over 10,000 bytes, and satoscope keeps it. Nobody has scanned real
  blocks for such a script, so whether any exists is not known.

About 164M unspent coins at the end of 2026 (peak 188M in late 2024).

## Format versions

This schema is version 5. The engine versions its files itself
(`docs/engine-file-formats.md`, section 2.1). A folder it cannot read is
refused and left unchanged, and there is no migration: a sync from block 0 is
needed, in a new folder.

## Undo records

No undo records are kept in the index. The engine's logs hold each block's
coins, those it created and those it spent with their address, value and
maker, and a
reorg of up to 100 blocks cuts the logs back (`docs/engine-file-formats.md`,
section 5.2).

## Rollup buckets (issue #20)

The rollups of milestone M3 (#23 and the ones after it) add up activity per
bucket. The base bucket is one day. It was chosen in the plan for M3 (issue
20). The rest of this section (UTC, the rule for the day, the u32 width, the
key order) was recommended in the plan for #20 and accepted on 2026-12-22. It
is not confirmed word by word.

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

This changed nothing in the tables above, so the version stayed 4. It needed
no new sync.

## day_rollups (issue #23)

Counts only, no amounts. The table is derived from `blocks` and `links`.

One row per address per day on which it appears in a transaction.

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
- **Which days are written.** A day is written once a later block exists
  and its last block is at least `UNDO_BLOCKS` + 1 (101) below the tip.
  `UNDO_BLOCKS` is 100, the depth a rollback can reach. So no rollback can
  remove a block of a day that is already written, and the daily counts
  always end about 100 blocks, and up to a day, behind the newest block. A run
  that stops at a chosen last height leaves the same gap below that height.
  The newest stretch is for the map to read from `links` directly.
- **How it is stored.** In `days.log`, a day at a time
  (`docs/engine-file-formats.md`, section 2.6). A day that was not committed
  is counted again from the blocks when the folder is opened.

Sizes are estimates, not measurements: a few MB at 100,000 blocks, and by a
rough guess about 100 GB on the full chain.

## Weeks, months and years (issue #24)

Counts only, no amounts.

The coarser levels are not stored. They are summed from `day_rollups` when
they are asked for (`engine::days::bucket`, and `engine::Reader::bucket` in
another program), so there is no new table, no new key, and nothing to rebuild
or roll back.

- **Buckets.** A bucket is named by its first day, so every level is keyed
  like the days, `(day, addr_id)`. Weeks run Monday to Sunday. Months and
  years follow the Gregorian calendar, in UTC. A week that began before
  1970-01-01 (a Thursday) starts on day 0. The calendar is computed from
  day numbers, with no new dependency.
- **The sum.** The rows of every day of the bucket are read, and the counts of each address are added up, checked, and returned
  sorted by `addr_id`, with the bucket's first day and the first day of the
  next one. A sum that does not fit in a u32 is an error.
- **A complete bucket.** The result says whether every day of the bucket is
  counted. It is complete when the bucket's last day is at or before the last
  day written, or before the day of the block that follows that day's last
  block (that block ended the day, so no day before its own can get a row any
  more, and the days in between have no block). With no day written, no bucket
  is complete. A bucket that reaches past that point is partial, usually the
  latest one: the daily counts end about 100 blocks behind the newest block,
  and the map reads that stretch directly.
- **The limit.** This is meant for the goal of 100,000 blocks, where a
  bucket is a small scan. A full chain would need the levels stored. By a
  rough estimate, not a measurement, a month near the tip of the full chain
  would take seconds to sum and a year minutes. Storing the levels is not
  designed and not part of #24.

## addr_flags (issue #26)

One byte of flags per tagged address, keyed by `addr_id`.

| Field | Size |
|---|---:|
| Key: addr_id (u32 BE) | 4 B |
| Value: flags | 1 B |

- **Only tagged addresses have a row.** An address with no row has no flags.
- **The one bit** is `MINER` = 1: the address received an output of a
  coinbase. Every output address of the transaction at `tx_index` 0 of a
  block is tagged. The genesis address is tagged too.
- **Written with the daily counts,** a day at a time, with the same delay. So
  a block's tags are written only once the block is out of reach of a
  rollback (see "day_rollups"), no rollback touches them, and a crash leaves
  nothing to repair.
- **How it is stored.** `days.log` holds, for each day, the addresses its
  coinbases paid (`docs/engine-file-formats.md`, section 2.6). An address is
  tagged if it is in any day.
- **Derived.** The tags can be rebuilt from `blocks` and `links`.

## day_edges and big_edge_txs (issue #25)

Counts only, no amounts.

The links between addresses, per day. In every transaction each input
address links to each output address, once. Two tables, written a day at a
time with the daily counts, with the same delay.

| Table | Key | Value |
|---|---|---|
| `day_edges` | day (u32 BE), from (addr_id of an input), to (addr_id of an output): 12 B | the number of the day's transactions that made the link (u32 BE): 4 B |
| `big_edge_txs` | day (u32 BE), height (u32 BE), tx_index (u32 BE): 12 B | empty |

- **What counts as a link.** `from` is an address among the transaction's
  inputs and `to` an address among its outputs. An address to itself (`from`
  equal to `to`) is not a link: that is a self link, and only that is skipped.
  Change that goes to another address than the inputs is a link like any
  other. The transaction at `tx_index` 0 makes none. This reading of "self
  link" is how it is built, and was approved on 2026-12-29.
- **Big transactions.** A transaction with more than `MAX_EDGE_PAIRS` (10,000)
  links has no `day_edges` rows. It gets a `big_edge_txs` row, and its links
  are worked out from its `links` row when they are read, one at a time, never
  held as a list. The 10,000 was approved on 2026-12-23.
- **Reading.** For a day, week, month or year, a reader adds the `day_edges`
  rows and the links of the big transactions, up to the last day written, and
  says whether the bucket is complete (as for the daily counts). A sum over
  2^32 is an error.
- **Slices.** A day's links are counted a slice of input addresses at a time,
  each within its share of the RAM limit, so a busy day never has to fit in
  RAM.
- **How it is stored.** In frames of `days.log`
  (`docs/engine-file-formats.md`, section 2.6).

## addr_clusters, cluster_members and cluster_day_rollups (issues #27, #28 and #29)

No amounts are stored.

Groups of addresses that were spent together: the input addresses of one
transaction likely belong to one owner. Three tables.

| Table | Key | Value |
|---|---|---|
| `addr_clusters` | `addr_id` (u32 BE): 4 B | the cluster id (u32 BE): 4 B |
| `cluster_members` | cluster id (u32 BE), `addr_id` (u32 BE): 8 B | empty |
| `cluster_day_rollups` (#29) | day (u32 BE), cluster id (u32 BE): 8 B | the group's transactions as input (u32 BE) and as output (u32 BE): 8 B |

- **Rows only for groups of two or more.** An address that is in a group of
  two or more has a row in `addr_clusters` and one in `cluster_members`,
  the smallest address of the group included. An address with no row is a
  group of its own, and its cluster is its own `addr_id`.
- **The cluster id** is the smallest `addr_id` in the group. It does not
  depend on the order in which transactions are read.
- **What joins addresses.** Every input address of a transaction is joined
  to the others of that transaction, except in the transaction at
  `tx_index` 0: a coinbase has no input of its own, and the input that a
  repeated coinbase lists is the coin it made unspendable, not a spend. A
  likely CoinJoin joins nothing either, since its inputs belong to
  strangers (#28, the rule of #22): a transaction with at least N distinct
  input addresses and at least N outputs of the same amount, whatever the
  amount (`crates/codec/src/coinjoin.rs`). It is still indexed and counted
  like any other transaction: `links`, `threads`, the daily counts and the
  day edges are unchanged. #22 is decided, on 2026-12-23: N is configurable,
  5 by default (`DEFAULT_COINJOIN_MIN`) and refused under 2
  (`LEAST_COINJOIN_MIN`). It is stored with the grouping, and a different N
  makes the next grouping replace the old one, from the saved blocks, with no
  new sync.
  The rule has one known limit: `links` keeps one amount per address and
  side, so several equal outputs to one address read as one output, and
  count once. No CoinJoin tool pays one address twice, and where it happens
  the transaction is missed and not skipped wrongly.
- **Height.** A grouping covers the blocks up to the tip less `UNDO_BLOCKS`
  (100) less one, so no rollback reaches it. If the tip is lower than that,
  there is no block to group.
- **Cluster rollups (#29).** `cluster_day_rollups` holds what each group of
  two or more did on each day: how many transactions had the group among
  their inputs, and how many among their outputs, as `day_rollups` does for an
  address. A transaction counts once for a group on each side, however many of
  its addresses are in the group. A transaction with an input address and an
  output address in the same group counts once on each side. The input side of
  `tx_index` 0 is skipped, as for an address. A likely CoinJoin is counted
  like any other transaction: the rule only keeps it from joining addresses. A
  lone address has no row here: its counts are its own `day_rollups` rows.
- **The covered day.** The rollups of the clusters and the daily counts of
  the addresses must stop at the same day, so the groups and the lone
  addresses add up. The covered day is the last day whose blocks are all at
  or below both the height the grouping reaches and the last block the daily
  counts reach: it is the day of the block after the lower of the two, minus
  one. There is none if no day is finished yet.
- **How it is stored, and when it is made again.** A grouping is a folder of
  its own, named by the engine's list, so the old one stays readable until a
  save names the new one (`docs/engine-file-formats.md`, section 4.1).

## Changes since the freeze

The entries below up to M3 describe the LMDB index of that time.

- 2026-12-21: the sync state stores the height of its last applied block,
  for crash resume (#13). The index tables are unchanged, so the version
  stays 3.
- 2026-12-22: ids are no longer "never reused". A rollback gives back the ids
  of the blocks it removes, so ids keep following chain order (a decision,
  matching the plan in #15). Rollback is built. The index tables are
  unchanged, so the version stays 3. The undo records it needs live in their
  own `undo` database in the same environment. They are not part of this
  schema and are described in `docs/Phase 2.md`, section 6.

- 2026-12-22: schema v4. Storing amounts and balances was approved, lifting
  the rule that nothing of the kind is stored. `links` entries gain an amount,
  `threads` rows gain the balance after the transaction, and the coin map
  gains the coin's value. A v3 index is refused, not migrated. Approved, built
  on branch `m3` and reviewed.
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
  layout version stays 4. Built on branch `m3`.
- 2026-12-24: the LMDB index is removed, in M4 (#68). The tables and their
  rules are unchanged. What was said here about LMDB, its environments, its
  layout version, the sweep's mark and the derived version went with it.
- 2026-12-29: schema v5, for walks that follow coins. New tables `sources`
  and `spends`, and the unspent coins and the coin log gain each coin's
  maker. A v4 index is refused, not migrated. Built on `m4`.

## Scope

This specification defines the binary storage contract.

How the rows are stored on disk is in `docs/engine-file-formats.md`.
