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
through the DNS seeds of Bitcoin Core and downloads blocks from at least 100
of them at once (not the 7 seeds themselves, which are only asked for
addresses), replacing the ones that fail, are pruned or are far slower than
the rest. The block progress
shows how many are connected, such as `100/100 peers`, and a
line `Peer <address> replaced: <reason>` tells when one is swapped. It only
works on `bitcoin`. Use `--release`.

Start with the first 10,000 blocks, so that a problem shows up in minutes
and not days. With a last height, the run stops there and does not follow
the tip:

```
cargo run --release -p ingest --example index_chain -- seeds 16 ~/satoscope-index bitcoin 10000 8
```

In order: `seeds`, the window (`16`, which `seeds` ignores), the folder of
the index, the network, the last height and the memory in GB. The folder is
a new one, or one an earlier run made. The memory is the limit of the whole
run: `8` is only an example, and any whole number from 1 up to the machine's
memory works. The index needs an open file limit of 2048 or more: a run
that has less stops and says which `ulimit -n` to use. To keep a log, pipe
it:

```
cargo run --release -p ingest --example index_chain -- seeds 16 ~/satoscope-index bitcoin 10000 8 2>&1 | tee run.log
```

The target is the first 100,000 blocks, which is enough (a full mainnet
sync is not the goal). That is the same command with last height 100000:

```
cargo run --release -p ingest --example index_chain -- seeds 16 ~/satoscope-index bitcoin 100000 8
```

### The config file

Settings can be written once, in `~/.config/satoscope/satoscope.toml`,
instead of typed. You create the file: satoscope only reads it.

```toml
folder = "~/satoscope-index"
network = "bitcoin"
last_height = 100000
memory_gb = 8
```

With that file, the run above is:

```
cargo run --release -p ingest --example index_chain
```

What is typed wins over the file, and the file wins over the defaults. A run
that takes settings from the file says which. A file with an unknown setting
or a bad value is refused before anything is made, with the line that is
wrong.

| # | Argument | Name in the file | Default |
|---|----------|------------------|---------|
| 1 | `seeds`, or one peer address, for debugging only | `addr` | `seeds` |
| 2 | blocks asked of that one peer at once (window), ignored with `seeds` | `window` | `16` |
| 3 | folder of the index | `folder` | none, needed |
| 4 | network (`bitcoin` for mainnet) | `network` | none, needed |
| 5 | last height to index, or `tip` to follow the chain | `last_height` | none, needed |
| 6 | memory in GB | `memory_gb` | none, needed |
| 7 | transactions per save | `batch_txs` | `200000`, or fewer when the memory is small |
| 8 | peers to download from at once, at least | `peers` | `100` |
| | CoinJoin limit of the address groups (file only) | `coinjoin_min` | `5` |

Typed arguments are positional: to pass one, pass the ones before it. In the
file, `folder` is a full path or starts with `~/`, and `last_height` is a
height or `"tip"`.

A run that reaches its last height groups the addresses that are spent
together. A transaction with at least `coinjoin_min` distinct input
addresses and at least as many outputs of one amount is taken for a CoinJoin
and joins none. The
groups keep the limit they were made with. To make them again with the one
now in the file, with no peer and no new block:

```
cargo run --release -p ingest --example index_chain -- regroup
```

`regroup` takes the folder and the memory, typed or from the file.

A number of transactions per save that the memory cannot hold is refused,
and the message names the largest that fits.

On a terminal, a line under the blocks bar says what the writer is doing,
such as `Indexing block 43,125/100,000 (43.13%): 1,240/2,105 txs` or
`Saving the blocks up to 43,125/100,000 (43.13%)...`, so that you can tell
a save from a stall. Without a terminal, it is a plain line every 5
seconds.

With `tip` as the last height, the same command indexes to the tip and then
keeps indexing new blocks as they come. That is possible, but not the goal, and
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

Ctrl+C commits what is done and exits. Peers that are slow or gone are
replaced by the run itself. If it stops anyway, run the same command again
with the same folder. It resumes where the last commit was, and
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
last indexed block. Delete the folder (with `lmdb`, both directories) and
start again.

### The LMDB index

The index satoscope had first is still there, after the word `lmdb`. It reads
no config file. A command written for it before the config file needs `lmdb`
in front now:

```
cargo run --release -p ingest --example index_chain -- lmdb seeds 128 ./satoscope-db ./satoscope-utxo-db bitcoin 10000
```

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

The memory is a target for the whole sync, not a hard limit, and what it does
not use is left to the system to cache the database files. Indexing into it
stops during a save.

**Careful: with no arguments after `lmdb`,** it starts a full mainnet sync in
the current folder. It creates `./satoscope-db` and `./satoscope-utxo-db`
there, downloads the whole chain from public peers, and then keeps following
the tip.

Check how far a run limited to height 10000 got. Heights 0 to 10000 are
10,001 rows:

```
cargo run -p index --example dump_blocks -- ./satoscope-db | wc -l
```

## Inspect the index

These tools read an LMDB index, not the folder of `index_chain` without
`lmdb`. `hash_store` compares the two (`docs/Phase 2.md`, section 7).

Print the `blocks` or the `links` rows. Both take one argument, the main
db directory (the same one as argument 3 after `lmdb`):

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

Index its chain with one peer address, then keep indexing new blocks as they
come. This is the single-address debugging path of `index_chain`:

```
cargo run -p ingest --example index_chain -- 127.0.0.1:18444 16 ~/satoscope-regtest regtest tip 1
```

A config file on the machine also applies here, for what is not typed. The
same into an LMDB index:

```
cargo run -p ingest --example index_chain -- lmdb 127.0.0.1:18444 16 ./satoscope-db ./satoscope-utxo-db regtest
```

After resetting the regtest chain, delete the folders first.
