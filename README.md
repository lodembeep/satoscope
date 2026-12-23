# satoscope

Bitcoin indexer and map, in Rust. It reads blocks from public Bitcoin peers
and stores which addresses exist and which transactions link them.

**You do not need a Bitcoin node, and nothing here asks you to run one.**
Satoscope syncs from public peers, found through the DNS seeds of Bitcoin
Core.

Deps :

rustup component add clippy rustfmt

## Sync mainnet

With `seeds` as the address, `index_chain` finds public mainnet peers
through the DNS seeds of Bitcoin Core and downloads blocks from up to 50 of
them at once, each at 0.5 MB/s or more (not the 7 seeds themselves, which are
only asked for addresses), replacing the ones that fail, are pruned or are
slow. The block progress shows how many are connected, such as `16/16
peers`, a number that follows the peers' speed, and a
line `Peer <address> replaced: <reason>` tells when one is swapped. It only
works on `bitcoin`. Use `--release`.

Start with the first 10,000 blocks, so that a problem shows up in minutes
and not days. With a last height, the run stops there and does not follow
the tip:

```
cargo run --release -p ingest --example index_chain -- seeds 128 ./satoscope-db ./satoscope-utxo-db bitcoin 10000
```

The `128` is the window, which `seeds` ignores. To keep a log, pipe it:

```
cargo run --release -p ingest --example index_chain -- seeds 128 ./satoscope-db ./satoscope-utxo-db bitcoin 10000 2>&1 | tee run.log
```

The target is the first 100,000 blocks, which is enough (a full mainnet
sync is not the goal). That is the same command with last height 100000,
and `dump_blocks | wc -l` then prints 100001:

```
cargo run --release -p ingest --example index_chain -- seeds 128 ./satoscope-db ./satoscope-utxo-db bitcoin 100000
```

To give the sync more memory, add it in GB as the seventh argument. It is a
target for the whole sync, not a hard limit: the sync divides it between
its queues, the address cache and its saves, and what it does not use is
left to the system to cache the database files. Any value from 1 up to the
machine's memory works, and 42 is only an example:

```
cargo run --release -p ingest --example index_chain -- seeds 128 ./satoscope-db ./satoscope-utxo-db bitcoin 100000 42
```

Without it, the address cache takes about 1.2 GB. A target under 1 GB, or
over the machine's memory, is refused with a message.

The eighth argument is how many transactions are saved at once, `200000`
by default, or fewer when the memory is small. Indexing stops during a
save, so it sets how long the pauses are and how much a crash can lose. A
save also ends early when its memory would pass its share of the target. A
number that does not fit the target is refused, and the message names the
largest that does. To save every 400,000 transactions,
with 42 as the memory target (an example):

```
cargo run --release -p ingest --example index_chain -- seeds 128 ./satoscope-db ./satoscope-utxo-db bitcoin 100000 42 400000
```

On a terminal, a line under the blocks bar says what the writer is doing,
such as `Indexing block 43,125/100,000 (43.13%): 1,240/2,105 txs` or
`Saving the blocks up to 43,125/100,000 (43.13%)...`, so that you can tell
a save from a stall. Without a terminal, it is a plain line every 5
seconds.

Without a last height, the same command indexes to the tip and then keeps
indexing new blocks as they come. That is possible, but not the goal, and
a reorg at the tip is rolled back (see below).

On a terminal the run draws progress bars, one for the headers and one for
the blocks, with the speed and the time left. When the output is piped it
prints plain lines instead, about one every 5 seconds, so `run.log` stays
readable. The progress goes to stderr, hence `2>&1`. The time left is
optimistic: early blocks are tiny and later ones are not, so the speed
drops and the real time is longer. The lines and the bars are described in
`docs/Phase 2.md`, section 7. Before blocks appear, the run downloads every
header (close to a million on mainnet), which took about 75 seconds in the
first run.

Check how far a limited run got. Heights 0 to 10000 are 10,001 rows:

```
cargo run -p index --example dump_blocks -- ./satoscope-db | wc -l
```

Ctrl+C commits what is done and exits. Peers that are slow or gone are
replaced by the run itself. If it stops anyway, run the same command again
with the same two directories. It resumes where the last commit was, and
asks the peers only for the headers after the last indexed block. A
reorg at the tip is rolled back: when a peer shows a chain with more work,
the run undoes the blocks that left the chain and indexes the new ones,
printing `Reorg: rolled back N block(s), now at height H`. This works for
the last 100 blocks. A peer with less work is skipped. A deeper reorg with
more work stops the run with an error, as does one that reaches a block
indexed before undo records existed. A run limited to an old
height, such as 100000, never meets a reorg. If the
directories hold an index of another chain, for instance after resetting
the regtest fixture, it stops at once with `could not sync headers: the
peer's chain does not continue from block <hash>`, where the hash is the
last indexed block. Delete both directories and start again.

### Arguments of `index_chain`

In this order, all optional:

| # | Argument | Default |
|---|----------|---------|
| 1 | `seeds`, or one peer address, for debugging only | `seeds` |
| 2 | blocks requested at once (window), ignored with `seeds` | `16` |
| 3 | main db directory | `./satoscope-db` |
| 4 | UTXO db directory | `./satoscope-utxo-db` |
| 5 | network (`bitcoin` for mainnet) | `bitcoin` |
| 6 | last height to index | none, follow the tip |
| 7 | memory target in GB, sizes the address cache | none, about 1.2 GB of cache |
| 8 | transactions per save | `200000` |

To pass one, pass the ones before it: with `seeds`, the window is not used,
but it still has to be there for the later arguments to take their place.
The commands above spell everything out, which is the clearest.

**Careful: with no arguments at all,** `index_chain` starts a full mainnet
sync in the current folder. It creates `./satoscope-db` and
`./satoscope-utxo-db` there, downloads the whole chain from public peers,
and then keeps following the tip. Run it from the folder where the index
should live, and add a last height to limit it.

To use the regtest fixture, spell out the address and the network, since
the defaults are for mainnet (see "Dev tests (regtest fixture)").

## Inspect the index

Print the `blocks` or the `links` rows. Both take one argument, the main
db directory (the same one as argument 3 of `index_chain`):

```
cargo run -p index --example dump_blocks -- ./satoscope-db
cargo run -p index --example dump_links -- ./satoscope-db
```

`dump_blocks` prints each block hash in the order block explorers use, so
it can be pasted into one. The database stores the raw digest, which is the
same bytes reversed, and that is not changed. `dump_links` prints each
address of a transaction with its amount in satoshis.

To tell whether two indexes hold the same bytes (#30), print a SHA-256 of
every table of both environments, and one over all of them. It takes the
main db directory and the UTXO db directory, and works on a finished index of
this version only:

```
cargo run --profile profiling -p index --example hash_index -- ./satoscope-db ./satoscope-utxo-db
```

It prints one line per table, `<main|utxo> <table> <n> rows <hash>`, then
`all <hash>`. It opens both environments for reading only and takes no writer
lock, so a running sync never waits for it, but LMDB still writes `lock.mdb`
(its table of readers) in each folder, so it fails on a read-only copy. A long
run next to a live sync keeps old pages from being reused and can make the
sync's file grow: run it on finished indexes. A folder with no index is
refused. The `profiling` profile builds into `target/profiling`, so nothing
rebuilds `target/release` next to a running sync.

A database from before schema v4 (layout 3) is refused with a message and
left unchanged. There is no migration: sync again from block 0, with new
index and UTXO map directories.

## Time the rollups

`profile_rollups` indexes a made-up chain (2,000 blocks of up to 20
transactions by default), deletes the day rollups, tags and edges, and times
the catch-up that writes them again, then the grouping of the addresses and
the cluster rollups, one line each. It never reads or writes an index of a
real chain. Without a folder it uses a temporary one and removes it at the
end. A folder given must not exist or must be empty, and is never removed:

```
cargo run --profile profiling -p ingest --example profile_rollups -- [new-empty-dir] [blocks] [txs-per-block]
```

To see where the time goes, a flamegraph of the same run:

```
cargo flamegraph --profile profiling -p ingest --example profile_rollups
```

It needs `cargo-flamegraph` installed and permission to use `perf`, which is
a system setting. Both are the person's to do: nothing installs them or
changes the setting for you.

## Other tools

Connect to a public mainnet peer, then print the command name and payload
size of every message it sends, for 90 seconds. It is a quick experiment,
not tied to an issue, and nothing is stored. The address is required, any
public peer will do:

```
cargo run -p ingest --example sniff -- <peer-ip>:8333
```

## Dev tests (regtest fixture)

Only for development tests, never for syncing. Some tests and examples
need a real peer to talk to, so the repository has a throwaway regtest
node in Docker. It holds a few blocks of no value, and satoscope itself
never needs it.

`docker compose up -d bitcoind` starts it.

`./scripts/mine.sh` runs `bitcoin-cli generatetoaddress` inside that same
container (prompts for how many blocks, default 101). It doesn't start or
manage the container itself.

`docker compose down` tears it down.

Some `ingest` tests need it (e.g. the real P2P handshake) and are marked
`#[ignore]`. With the container up, run them too with:

```
cargo test -p ingest -- --include-ignored
```

With the container up, these examples talk to it (the address is optional,
default `127.0.0.1:18444`, and the magic is regtest). Print what it says
about itself (user agent, protocol version, start height):

```
cargo run -p ingest --example handshake -- 127.0.0.1:18444
```

Sync its headers and fetch its whole chain, logging throughput. Nothing is
stored (`addr` and `window` are optional, defaults `127.0.0.1:18444` and
`16`):

```
cargo run -p ingest --example fetch -- 127.0.0.1:18444 16
```

Index its chain with one peer address, logging the UTXO cache hit rate,
then keep indexing new blocks as they come. This is the single-address
debugging path of `index_chain`:

```
cargo run -p ingest --example index_chain -- 127.0.0.1:18444 16 ./satoscope-db ./satoscope-utxo-db regtest
```

After resetting the regtest chain, delete both directories first.
