# Queries

## 1. Purpose

Phase 3 answers questions about an address from the index: what it ever did,
who fed it and whom it fed. It is milestone M4, issues #31 to #35, and lives in
the `query` crate, a library, and the command `satoscope query` (section 9). Its speed
target, #36 (section 6), moved to Mx.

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

A walk follows coins, from transaction to transaction (decided on
2026-12-29). `walk(reader, addr_id, direction, limits)` goes breadth first:

- `Ancestors` starts from the transactions that paid the address. From a
  transaction it takes the coins it spent, and goes to the transaction that
  made each.
- `Inheritors` starts from the transactions the address spent in. From a
  transaction it takes the coins it made, and goes to the transaction that
  spent each. A coin that is not spent leads nowhere: its address is listed.

It reads `sources` to go back and `spends` to go forward
(`docs/database-schema.md`), so the order in time is right by itself. A
transaction with several inputs does not say which of them paid which output.
Coins go into it and coins come out, and no input is linked to an output. A
coinbase spends no coin, so a walk back ends there.

**A hop is money changing hands.** A coin that goes back to an address its own
transaction spent from is change, and following it is no hop. Change sent to a
new address is a hop, since the chain does not say whose it is.

`walk_group` starts from the transactions of all addresses of a group. The
result (`WalkResult`) has:

- `nodes`: the addresses whose coins it met, each once at its nearest hop,
  the starts at hop 0,
- `txs`: the transactions, each with its hop,
- `coins`: what it followed between them, with the transaction that made the
  coin, the one that spent it, the address and the amount.

**Limits** (`WalkLimits`):

| Limit | Default | What it bounds |
|---|---|---|
| `hops` | 3 | the distance from the start |
| `fan_out` | 50 | coins followed from one transaction, and as many unspent ones |
| `txs` | 100 | transactions read of the history it starts from, from the first |
| `nodes` | 1,000 | transactions of the whole walk |
| `dust` | 546 sats | the least a coin must be worth to be followed |

The coins of one address between the same two transactions count as one. A
coin under `dust` takes no place of `fan_out`, so dust cannot push the other
coins out. Nor does a coin that is not spent take the place of one that is:
walking forward, those have `fan_out` places of their own. There, `dust` is
judged on what the transaction paid the address. A dust payment to a start
begins no walk back, and what a start spent counts however small.

What comes first is kept: the first transactions of a history, and the first
coins of a transaction. So the same walk of the same index gives the same
answer, and for a busy address it means its oldest transactions. The
transactions a walk starts from get at most half of `nodes`, and so do the
addresses of a group, which are 1,000 at most.

The command takes the limits from the config file
(`~/.config/satoscope/satoscope.toml`): `query_hops`, `query_fan_out`,
`query_txs`, `query_nodes` and `query_dust`, each with the default above. All
but `query_hops` and `query_dust` must be at least 1. `query_rows` (10) is how
many rows of a list it prints. None can be typed.

**Truncation.** `WalkResult::truncation` lists every cut: which limit, where
(at an address of the start, or among the coins of a transaction), and how
many it left out. `FanOut` and `Dust` count coins, `Txs` transactions, `Nodes`
transactions or addresses of a group. Counting of what was not read stops at
10,000, and `more` then says that there are others. `unexplored` is how many
transactions are in the walk and were not followed once `nodes` was full.
Ending at `hops` is no cut: the coins of a transaction at the last hop are not
followed, change included.

## 4. Details on demand (#34)

The index has no txids and no scripts, and `links` only has sums for each
address. `BlockCache::tx_details` gives those of one transaction from its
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

`Highlight::new(&walk)` packs a walk as flat arrays. Each transaction gets a
slot, its place in the array, and each coin followed is an edge. The table from
slot to transaction stays on the CPU. All fields are `u32`, in the machine's
byte order, with no padding.

| Bytes | `HighlightNode` | `HighlightEdge` |
|---|---|---|
| 0 to 3 | `slot` | `source`, the slot of the transaction that made the coin |
| 4 to 7 | `hop` | `target`, the slot of the transaction that spent it |
| 8 to 11 | `flags`: 1 (`CUT`) if a limit cut a coin here | `hop`, from 1 |

Nothing uploads them yet. M5 does not use them: its money tree walks the
index's own spends (`docs/Phase 4.md`, section 5).

## 6. Speed (#36)

The targets are a lifeline of 1,000 transactions under 10 ms, and a walk with
the default limits under 100 ms.

`cargo bench -p query` measures both on the fixture and on a generated chain
of 400 blocks and 20,000 payments, with an address in 1,000 transactions and a
busy one paid in about 12,700. Measured on 2026-12-25 on a Windows 11 machine,
with the files in the system's memory:

| Question | Reader open | With opening the reader |
|---|---|---|
| lifeline of 1,000 transactions | 9.0 ms | about 200 ms |
| walks from a normal address | 12 to 14 ms | about 205 ms |
| walks from the busy address | 34 to 37 ms | about 225 ms |
| walks from a group of 50,000 | 24 ms | not measured |

The walks were timed before they followed coins, and have not been timed
since.

Nearly all of the second column is opening the reader, which reads the newest
101 blocks, so a program should keep its reader open.

To reach the target, `Snapshot::links_each` looks for a reorg once for many
transactions, and a row of `links` now takes two or three reads instead of
five.

Not measured: the mainnet index, and a first read from the disk. The example
below does both, on an index a maintainer has synced:

```
cargo run --release -p query --example time_queries -- <folder> <memory-gb> <address>...
```

CI runs each benchmark once, as a test, and judges no time.

Checking the targets on real blocks, the walks that follow coins included, is
left of #36. It moved to Mx on 2026-12-29 and comes with the full sync.

## 7. Testing

`crates/query/tests/` builds folders with the engine and compares the answers
with a plain search of the blocks (`testkit::chain::Expected`): every address
of random chains, the groups of the CoinJoin chain, walks both ways, a chain
drawn by hand, the committed regtest chain (which has only coinbases, so no
links), a group past the limits, a reorg in the middle, eight threads that must
all be fetching at once, and what the printed report says. The command itself,
with what it refuses, is tested in `crates/satoscope/tests/` (`query.rs`,
`cli.rs`). `crates/ingest/tests/single_fetch.rs` fetches from
fake peers. No test contacts a real peer.

## 8. Choices waiting for a yes or no

The guide or the issues do not settle these. They are built, not approved:

- half of `nodes` for the starts,
- counting what was left out up to 10,000,
- 60 seconds for a peer to send a block,
- `block(hash)` in `BlockAccess`, where the guide has `block_at(height)`: only
  the index knows which hash is at a height,
- the dependencies `lru`, `bytemuck`, on Windows `fs4` and `sysinfo`, and,
  for the benchmarks, `criterion`,
- what the command prints (10 rows unless `query_rows` says otherwise), its
  two options, and a quarter of the memory for fetched blocks. The command
  itself and its name are approved (2026-12-25). Since #66
  it is `satoscope query`.

The default limits and what the walk counts as one coin, as dust and as a
place are approved (2026-12-29, `docs/Phase 2.md`, section 9).

## 9. The command

```
satoscope query <address|id> [--folder <dir>] [--memory <GB>] [--all] [--details]
```

It prints the balance, the transactions, and the addresses of the ancestors
and inheritors by hop, within the limits of section 3, with what the limits
left out. It takes one address,
not a group. The folder and the memory come from the config file if they are
not typed. If the file names a network, the address must be of that one.

- The index has no address as text, so addresses are printed as their ids. An
  id can be asked about in place of an address.
- `--details` prints the text of the addresses and the txids. It fetches the
  blocks they are in from the peers of the DNS seeds, on `bitcoin` only, and
  ends with how many were fetched and how many were found in memory. The peers
  see which blocks are asked for.
- A list prints 10 rows (`query_rows`), and the lifeline also as many at its
  end. `--all` prints every row, and with `--details` it fetches the blocks of
  all of them.

`--details` was tested with blocks from the test itself, not with real peers.
