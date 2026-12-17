# Satoscope Database Schema

Version: 3
Status: Frozen

## General rules

- Three logical databases share one LMDB environment.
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

## What is stored

The index maps who sent to whom, and when. It does not store amounts,
scripts or full addresses. To read them, fetch the block at the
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

## Scope

This specification defines the binary storage contract.

LMDB initialization, transactions and database access are out of scope.
So is the UTXO map, which is working state for ingestion.
