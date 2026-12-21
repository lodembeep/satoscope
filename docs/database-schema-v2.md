# Satoscope Database Schema

Version: 2
Status: What the code writes today. Replaced by version 3
(`database-schema.md`) when issue #58 lands, last in M2. Delete this file then.

## General rules

- Six logical databases share one LMDB environment.
- One writer, multiple readers.
- All integers use big-endian encoding.
- Fixed-size fields have no additional framing.
- Rust memory layout is never used as a serialization format.

## Hash conventions

All hashes are stored as raw 32-byte digest output.

- Block hashes: raw double-SHA256 digest.
- Transaction IDs: raw double-SHA256 digest.
- Script identity: SHA256(scriptPubKey).

No byte reversal is performed during storage.

## Primitive types

| Type | Representation |
|---|---|
| Height | u32 BE |
| TxIndex | u32 BE |
| AddrId | u64 BE |

## Address ID allocation

- ID 0 is the genesis address, the first script interned.
- IDs increase monotonically.
- IDs are never reused.
- Maximum ID: u64::MAX.
- Exhaustion must return an error.

## Database schemas

### blocks

| Field | Size |
|---|---:|
| Key: height | 4 B |
| Value: block hash | 32 B |
| Value: header time | 4 B |

Value size: 36 bytes.

### tx

| Field | Size |
|---|---:|
| Key: txid | 32 B |
| Value: height | 4 B |
| Value: tx_index | 4 B |

Value size: 8 bytes.

### addr_dict

| Field | Size |
|---|---:|
| Key: SHA256(scriptPubKey) | 32 B |
| Value: addr_id | 8 B |

### addr_rev

| Field | Size |
|---|---:|
| Key: addr_id | 8 B |
| Value: scriptPubKey | Variable |

### addr_out

| Field | Size |
|---|---:|
| Key: addr_id | 8 B |
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Key: vout | 4 B |
| Value: flags | 1 B |
| Value: spent height | 4 B |
| Value: spent tx_index | 4 B |
| Value: spent vin | 4 B |

Key size: 20 bytes.
Value size: 13 bytes.

Flags:
- Bit 0: the output belongs to a coinbase transaction.
- Bit 1: the output is spent.
- Other bits must be 0.

The spent fields locate the spending input. They are all 0 while the output is unspent.

### tx_edges

One row per transaction, holding both sides of it.

| Field | Size |
|---|---:|
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Value: input count (u32 BE) | 4 B |
| Value: inputs, in vin order | 20 B each |
| Value: outputs, in vout order | 8 B each |

Key size: 8 bytes.
Value size: 4 + 20 * inputs + 8 * outputs bytes.

Each input is the addr_out key of the output it spends:

| Field | Size |
|---|---:|
| addr_id | 8 B |
| prev_height | 4 B |
| prev_tx_index | 4 B |
| prev_vout | 4 B |

Each output is an addr_id.

- The output count is implied by the value size.
- `OP_RETURN` outputs are not addresses: they get no addr_id, no addr_out row
  and are not listed here. An output's position in the list is therefore not
  its vout, which is in the addr_out key.
- A coinbase transaction has an input count of 0.

## Scope

This specification defines the binary storage contract.

LMDB initialization, transactions, database access,
and address ID allocation implementation are out of scope.