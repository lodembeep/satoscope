# Satoscope Database Schema

Version: 3
Status: Frozen

## What is stored

The index holds the map and nothing else: which addresses exist, when each
first appeared, and which addresses each transaction links. It stores no
txids, amounts, scripts or coin-level data. Transaction details are fetched
from a peer on demand, by the block at the transaction's height and the
transaction at its index.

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
- Maximum ID: u32::MAX. Exhaustion must return an error.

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

One row per transaction: the addresses on each side of it.

| Field | Size |
|---|---:|
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Value: input count (u32 BE) | 4 B |
| Value: input addr_ids | 4 B each |
| Value: output addr_ids | 4 B each |

Key size: 8 bytes.
Value size: 4 + 4 * inputs + 4 * outputs bytes.

- Input addr_ids are the addresses of the coins spent by the inputs.
- Output addr_ids are the addresses of the outputs, `OP_RETURN` excluded.
- Each side lists each address once, in order of first appearance (vin
  order for inputs, vout order for outputs).
- The output count is implied by the value size.
- A coinbase transaction has an input count of 0.
- A transaction whose outputs are all `OP_RETURN` still has a row, with no
  outputs.

### threads

One row per address per transaction it appears in, on either side. The
side is read from the `links` row.

| Field | Size |
|---|---:|
| Key: addr_id | 4 B |
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Value | Empty |

Key size: 12 bytes.

All rows of an address are contiguous and in chain order, so an address's
whole thread is one range scan.

## Write order

- `blocks` and `links` are written in key order (append).
- `threads` rows are sorted by key within each commit batch before writing,
  so pages fill instead of splitting half empty.

## Storage estimate

Mainnet at the end of 2026: about 1.45B transactions, 1.56B addresses,
952k blocks. Estimate, assuming about 4 distinct addresses per transaction.

| Database | Raw |
|---|---:|
| blocks | 0.04 GB |
| addr_dict | 56 GB |
| links | 40 GB |
| threads | 70 GB |
| Total | about 166 GB |

Expect 150 to 200 GB on disk with LMDB overhead. Measure on a real sync
before shrinking anything.

## Sync state (not part of the index)

Inputs name the coin they spend (txid, vout), not its address. During sync
a separate LMDB environment maps each unspent coin to its address:

| Field | Size |
|---|---:|
| Key: txid | 32 B |
| Key: vout (u32 BE) | 4 B |
| Value: addr_id | 4 B |

- An entry is deleted when its coin is spent.
- `OP_RETURN` outputs are never inserted.
- For the two duplicated coinbase txids (heights 91722/91880 and
  91812/91842), the later one overwrites, as in Bitcoin Core.

The same environment also stores the height of the last block applied to it,
so that a crash between the two environments' commits can be repaired.
The index commits first, so after such a crash this height is lower than
the last `blocks` row. On start the two are compared:

- **Equal:** nothing to repair.
- **Lower, or missing:** the blocks in between are replayed into this map
  only. The index is not touched.
- **Higher:** no crash can cause this, so it is an error.

About 164M entries at the end of 2026 (peak 188M in late 2024), 12 to 16 GB
on disk.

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

## Scope

This specification defines the binary storage contract.

LMDB initialization, transactions, database access and the sync state's
caching are out of scope.
