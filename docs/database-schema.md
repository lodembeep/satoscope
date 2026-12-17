# Satoscope Database Schema

Version: 3
Status: Frozen

## General rules

- All databases share one LMDB environment: three that are always on, and
  five optional ones.
- One writer, multiple readers.
- All integers use big-endian encoding.
- Fixed-size fields have no additional framing.
- Rust memory layout is never used as a serialization format.

## Hash conventions

Hashes are stored as raw digest output: 32 bytes, except for addresses.

- Block hashes: raw double-SHA256 digest.
- Transaction IDs: raw double-SHA256 digest.
- Address identity: the first 10 bytes of SHA256(scriptPubKey).

No byte reversal is performed during storage.

## Primitive types

| Type | Representation |
|---|---|
| Height | u32 BE |
| TxIndex | u32 BE |
| TxPos | Height, then TxIndex (8 B) |
| AddrHash | 10 raw bytes |
| AddrId | u64 BE (optional tables only) |

## What is stored

The index maps who sent to whom, and when. It does not store amounts,
scripts or full addresses, unless the optional tables are on. To read them, fetch the block at the
transaction's height from a peer and take the transaction at its index.

## Database schemas

### blocks

| Field | Size |
|---|---:|
| Key: height | 4 B |
| Value: block hash | 32 B |
| Value: header time | 4 B |

Value size: 36 bytes.

### tx

One row per transaction, holding both sides of it.

| Field | Size |
|---|---:|
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Value: transaction hash | 32 B |
| Value: input count (u32 BE) | 4 B |
| Value: inputs | 18 B each |
| Value: outputs | 10 B each |

Value size: 36 + 18 * inputs + 10 * outputs bytes.

Each input is the address that spent a coin, and the transaction that
coin came from:

| Field | Size |
|---|---:|
| Address hash | 10 B |
| Origin height | 4 B |
| Origin tx_index | 4 B |

Each output is the address hash that received a coin.

- The output count is implied by the value size.
- `OP_RETURN` outputs are left out, so an output's position is not its vout.
- A coinbase transaction has an input count of 0.

### addr

One row per transaction an address appears in.

| Field | Size |
|---|---:|
| Key: address hash | 10 B |
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Key: side | 1 B |
| Value | Empty |

Key size: 19 bytes.

Side:
- 0: the address received coins.
- 1: the address spent coins.

An address on both sides of a transaction has two rows. All rows of an
address are contiguous and in chain order.

## Optional tables

Each can be turned off when opening the environment (`index::Tables`),
which saves its space and its share of the sync. `addr_dict` and `addr_rev`
share one switch. A table that was off has missing rows, so turning it back
on means rebuilding.

`addr_out` and `tx_edges` refer to addresses by `addr_id`. Without
`addr_dict` and `addr_rev` those ids cannot be resolved to a script.

### txid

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
- Every output is listed, so an output's position in the list is its vout.
- A coinbase transaction has an input count of 0.

### Address ID allocation

- Initial ID: 1.
- ID 0 is reserved.
- IDs increase monotonically.
- IDs are never reused.
- Maximum ID: u64::MAX.
- Exhaustion must return an error.

## Scope

This specification defines the binary storage contract.

LMDB initialization, transactions and database access are out of scope.
So is the UTXO map, which is working state for ingestion.
