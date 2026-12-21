# satoscope

Deps :

rustup component add clippy rustfmt

## Regtest

`docker compose up -d bitcoind` starts a regtest node.

`./scripts/mine.sh` runs `bitcoin-cli generatetoaddress` inside that same
container (prompts for how many blocks, default 101). It doesn't start or
manage the node itself.

`docker compose down` tears the node down.

Some `ingest` tests need that live node (e.g. the real P2P handshake) and
are marked `#[ignore]`. With `bitcoind` up, run them too with:

```
cargo test -p ingest -- --include-ignored
```

## Dev tools

With `bitcoind` up, connect to it and print what it says about itself (user
agent, protocol version, start height). The address is optional, default
`127.0.0.1:18444`, and the magic is regtest:

```
cargo run -p ingest --example handshake -- 127.0.0.1:18444
```

With `bitcoind` up, sync headers and fetch the whole chain, logging
throughput. Nothing is stored:

```
cargo run -p ingest --example fetch -- 127.0.0.1:18444 16
```

`addr` and `window` are optional (defaults: `127.0.0.1:18444`, `16`).

With `bitcoind` up, index the whole chain, logging the UTXO cache hit
rate, then keep indexing new blocks as they come:

```
cargo run -p ingest --example index_chain -- 127.0.0.1:18444 16 ./satoscope-db ./satoscope-utxo-db regtest
```

The arguments, in this order, are all optional:

| # | Argument | Default |
|---|----------|---------|
| 1 | peer address, or `seeds` (mainnet only) | `127.0.0.1:18444` |
| 2 | blocks requested at once (window), ignored with `seeds` | `16` |
| 3 | main db directory | `./satoscope-db` |
| 4 | UTXO db directory | `./satoscope-utxo-db` |
| 5 | network (`bitcoin` for mainnet) | `regtest` |
| 6 | last height to index | none, follow the tip |

To pass one, pass the ones before it: with `seeds`, the window is not used,
but it still has to be there for the later arguments to take their place.
Ctrl+C commits what is done and
exits. Running it again with the same two directories resumes. After
resetting the regtest chain, delete both directories first.

### Test sync on mainnet

There is no node of our own to sync from. With `seeds` as the address, the
run finds public mainnet peers through the DNS seeds of Bitcoin Core and
downloads blocks from up to 16 of them at once, replacing the ones that
fail, are pruned or are slow. It only works on `bitcoin`.

Use `--release`. Start with the first 10,000 blocks, so that a problem
shows up in minutes and not days. With a last height, the run stops
there and does not follow the tip:

```
cargo run --release -p ingest --example index_chain -- seeds 128 ./satoscope-db ./satoscope-utxo-db bitcoin 10000
```

The `128` is the window, which `seeds` ignores. To keep a log, pipe it:

```
cargo run --release -p ingest --example index_chain -- seeds 128 ./satoscope-db ./satoscope-utxo-db bitcoin 10000 2>&1 | tee run.log
```

On a terminal the run draws progress bars, one for the headers and one for
the blocks, with the speed and the time left. When the output is piped it
prints plain lines instead, about one every 5 seconds, so `run.log` stays
readable. The progress goes to stderr, hence `2>&1`. The time left is
optimistic: early blocks are tiny and later ones are not, so the speed
drops and the real time is longer. The lines and the bars are described in
`docs/Phase 2.md`, section 7. Before blocks appear, the run downloads every
header (close to a million on mainnet), which took about 75 seconds in the
first run.

Check how far it got. Heights 0 to 10000 are 10,001 rows:

```
cargo run -p index --example dump_blocks -- ./satoscope-db | wc -l
```

Peers that are slow or gone are replaced by the run itself. If it stops
anyway, run the same command again with the same two directories. It
resumes where the last commit was. A single address still works, such as
`<peer-ip>:8333`, with the window used as before.

Raise the last height, or leave it out to sync to the tip and then follow
it. A reorg at the tip stops the run until rollback exists (#15).

Connect to a real mainnet peer, then print the command name and payload
size of every message it sends, for 90 seconds. It is a quick experiment,
not tied to an issue, and nothing is stored. The address is required:

```
cargo run -p ingest --example sniff -- <peer-ip>:8333
```

Print the `blocks` or the `links` rows. Both take one argument, the main
db directory (the same one as argument 3 of `index_chain`):

```
cargo run -p index --example dump_blocks -- ./satoscope-db
cargo run -p index --example dump_links -- ./satoscope-db
```

`dump_blocks` prints each block hash in the order block explorers use, so
it can be pasted into one. The database stores the raw digest, which is the
same bytes reversed, and that is not changed.
