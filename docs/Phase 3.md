# Queries

## 1. Purpose

Phase 3 answers questions about an address from the index: what it ever did,
who fed it and whom it fed. It is milestone M4, issues #31 to #36, and lives in
the `query` crate, a library and the command `query` (section 9).

Every question reads through `engine::Reader` (`docs/engine-file-formats.md`,
section 6.1). It takes no lock, never makes a sync wait, and answers as of the
save the reader is on. After a reorg it gives an error until
`Reader::refresh`.

`query::find` gives the id of a scriptPubKey. An address that was paid to its
bare public key, as the first miners were, has another script than the address
made of the hash of that key, so the index has them as two.

`OP_RETURN` outputs are in no answer.

## 2. Lifeline (#31)

`lifeline(reader, addr_id)` gives every transaction of an address, oldest
first: the block, the place in it, what the address sent, what it was paid and
its balance after. An address can be on both sides.

It is an iterator that holds 64 transactions at a time, so a long history
takes no more memory than a short one. After an error it ends.

`group_lifeline` does the same for the group an address is in. It reads the
histories of all members side by side and gives a transaction once however many
of them are in it, with the sums of the group. A group of more than 1,000
addresses is refused (`LargeGroup`), since each history read takes memory.
`group_counts` answers for those from the day counts: in how many transactions
the group spent and was paid, by day, week, month or year.

## 3. Walks (#32, #33)

`walk(reader, addr_id, direction, limits)` goes from address to address,
breadth first:

- `Ancestors`: to the inputs of each transaction that paid the address,
- `Inheritors`: to the outputs of each transaction it spent in.

`walk_group` starts from all addresses of a group. The result has the
addresses, each once at its nearest hop, and the links, each once with the
first transaction that made it. An address's own change is no link.

Two things a walk does not know:

- It does not compare the order of transactions. An ancestor of an ancestor may
  have paid it only after it had paid on.
- A transaction does not say which input paid which output. Each input is
  linked to each output.

**Limits** (`WalkLimits`):

| Limit | Default | What it bounds |
|---|---|---|
| `hops` | 3 | the distance from the start |
| `fan_out` | 50 | neighbours taken of one address |
| `txs` | 100 | transactions read of one address, from its first |
| `nodes` | 1,000 | addresses of the whole walk |
| `dust` | 546 sats | the least a neighbour had in a transaction |

What comes first in the chain is kept, so the same walk of the same index
gives the same answer. For a busy address this means its oldest transactions.
The starts take at most half of `nodes`, or a large group would leave no room
for anyone else. The dust limit is asked last, of what the others kept.

**Truncation.** `WalkResult::truncation` lists every cut: which limit, at which
address, and how many it left out. `FanOut` counts neighbours, and one that is
in several transactions can count more than once. `Txs` counts transactions,
`Nodes` and `Dust` addresses. Counting stops at 10,000 where it would mean
more reading, and `more` then says that there are others. `unexplored` is how
many addresses were reached but not looked at when `nodes` was full. Ending at
`hops` is no cut.

## 4. Details on demand (#34)

The index has no txids in its histories, no scripts and no values of single
outputs. `BlockCache::tx_details` gives those of one transaction from its
block, which is fetched. Nothing goes to disk.

- `BlockCache` keeps the blocks used last, up to a number of bytes that counts
  what a decoded block takes in memory. It is asked by any number of threads
  and is not locked during a fetch, so two threads may fetch the same block.
  Blocks are kept by hash, so a reorg never gives an old one.
  `hits_and_misses` counts what it saved.
- `ingest::block_source::BlockAccess` is the trait for one block by hash. Each
  thread has its own source.
- `ingest::single_fetch::PeerBlocks` is that source over public peers. It keeps
  one connection, goes on to the next peer when one fails, leaves pruned peers
  out, and gives a peer 60 seconds for a block.

The block is checked against the hash in the index, which covers its header.
As in the sync, merkle roots are not checked (`docs/Phase 2.md`, section 6), so
the peer is trusted for the transactions.

`BlockCache::script_of` gives the script of an address, of which the index only
has the hash. It reads it in the block that paid the address first.

## 5. Buffers for the GPU (#35)

`Highlight::new(&walk)` packs a walk as flat arrays. Each address gets a slot,
its place in the array. The table from slot to `addr_id` stays on the CPU. All
fields are `u32`, in the machine's byte order, with no padding.

| Bytes | `HighlightNode` | `HighlightEdge` |
|---|---|---|
| 0 to 3 | `slot` | `source`, the slot that spent |
| 4 to 7 | `hop` | `target`, the slot that was paid |
| 8 to 11 | `flags`: 1 (`CUT`) if a limit cut something here | `hop`, from 1 |

Nothing uploads them yet: that is M5 and later.

## 6. Speed (#36)

The targets are a lifeline of 1,000 transactions under 10 ms, and a walk with
the default limits under 100 ms.

`cargo bench -p query` measures both on the fixture and on a generated chain
of 400 blocks and 20,000 payments, with an address in 1,000 transactions and a
busy one paid in about 12,700. Measured on 2026-12-25 on a Windows 11 machine, with
the files in the system's memory:

| Question | Reader open | With opening the reader |
|---|---|---|
| lifeline of 1,000 transactions | 9.0 ms | about 200 ms |
| walks from a normal address | 12 to 14 ms | about 205 ms |
| walks from the busy address | 34 to 37 ms | about 225 ms |
| walks from a group of 50,000 | 24 ms | not measured |

Nearly all of the second column is opening the reader, which reads the newest
101 blocks, so a program should keep its reader open.

To reach the target, `Snapshot::links_each` looks for a reorg once for many
transactions, and a row of `links` now takes two or three reads instead of
five. A walk also holds the last 8 rows of 1,000 addresses or more: the
addresses of a large group are often in the same huge transaction, and reading
it again for each took 430 ms.

Not measured: the mainnet index, and a first read from the disk. The example
below does both, on an index a maintainer has synced:

```
cargo run --release -p query --example time_queries -- <folder> <memory-gb> <address>...
```

CI runs each benchmark once, as a test, and judges no time.

## 7. Testing

`crates/query/tests/` builds folders with the engine and compares the answers
with a plain search of the blocks (`testkit::chain::Expected`): every address
of random chains, the groups of the CoinJoin chain, walks both ways, a chain
drawn by hand, the committed regtest chain (which has only coinbases, so no
links), a group past the limits, a reorg in the middle, eight threads that must
all be fetching at once, and what the command prints and refuses. `crates/ingest/tests/single_fetch.rs` fetches from
fake peers. No test contacts a real peer.

## 8. Choices waiting for a yes or no

The guide or the issues do not settle these. They are built, not approved:

- the `txs` limit, half of `nodes` for the starts, and the default limits,
- 1,000 addresses as the most for a group's lifeline,
- counting what was left out up to 10,000,
- 60 seconds for a peer to send a block,
- `block(hash)` in `BlockAccess`, where the guide has `block_at(height)`: only
  the index knows which hash is at a height,
- holding 8 large rows during a walk,
- the dependencies `lru`, `bytemuck`, on Windows `fs4` and `sysinfo`, and,
  for the benchmarks, `criterion`.
- what the command prints (10 rows, the default limits), its two options, and
  a quarter of the memory for fetched blocks. The command itself and its name
  are approved (2026-12-25).

## 9. The command

```
cargo run --release -p query -- <address|id> [folder] [memory-gb] [--all] [--details]
```

It prints the balance, the transactions, and the ancestors and inheritors
within the default limits, with what the limits left out. It takes one address,
not a group. The folder and the memory come from the config file if they are
not typed. If the file names a network, the address must be of that one.

- The index has no address as text, so addresses are printed as their ids. An
  id can be asked about in place of an address.
- `--details` prints the text of the addresses and the txids. It fetches the
  blocks they are in from the peers of the DNS seeds, on `bitcoin` only, and
  ends with how many were fetched and how many were found in memory. The peers
  see which blocks are asked for.
- A list prints 10 rows, and the lifeline also its last 10. `--all` prints
  every row, and with `--details` it fetches the blocks of all of them.

`--details` was tested with blocks from the test itself, not with real peers.
