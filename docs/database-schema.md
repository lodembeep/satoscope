# Satoscope Database Schema

Version: 1
Status: Frozen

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

- Initial ID: 1.
- ID 0 is reserved.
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
| Value: coinbase | 1 B |

Total key size: 20 bytes.

Boolean encoding:
- 0 = false
- 1 = true

### addr_in

| Field | Size |
|---|---:|
| Key: addr_id | 8 B |
| Key: height | 4 B |
| Key: tx_index | 4 B |
| Key: vin | 4 B |
| Value: prev_txid | 32 B |
| Value: prev_vout | 4 B |

Key size: 20 bytes.
Value size: 36 bytes.

## Scope

This specification defines the binary storage contract.

LMDB initialization, transactions, database access,
and address ID allocation implementation are out of scope.