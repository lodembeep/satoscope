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
| 1 | peer address | `127.0.0.1:18444` |
| 2 | blocks requested at once (window) | `16` |
| 3 | main db directory | `./satoscope-db` |
| 4 | UTXO db directory | `./satoscope-utxo-db` |
| 5 | network (`bitcoin` for mainnet) | `regtest` |
| 6 | last height to index | none, follow the tip |

To pass one, pass the ones before it. Ctrl+C commits what is done and
exits. Running it again with the same two directories resumes. After
resetting the regtest chain, delete both directories first.

### Test sync on mainnet

Use `--release`. Start with the first 10,000 blocks, so that a problem
shows up in minutes and not days. With a last height, the run stops
there and does not follow the tip:

```
cargo run --release -p ingest --example index_chain -- <peer-ip>:8333 16 ./satoscope-db ./satoscope-utxo-db bitcoin 10000 2>&1 | tee run.log
```

The progress lines go to stderr, so `2>&1 | tee run.log` shows them and
keeps them in `run.log`. They are described in `docs/Phase 2.md`,
section 7. Before blocks appear, the run downloads every header the peer
has (about 981k on mainnet), which takes about 75 seconds.

Check how far it got. Heights 0 to 10000 are 10,001 rows:

```
cargo run -p index --example dump_blocks -- ./satoscope-db | wc -l
```

If a peer is slow or drops the connection, take another one from the
seeds and run the same command again with the same two directories. It
resumes where the last commit was:

```
getent ahostsv4 seed.bitcoin.sipa.be
```

Raise the last height, or leave it out to sync to the tip and then follow
it. A reorg at the tip stops the run until rollback exists (#15).

Connect to a real mainnet peer, then print the command name and payload
size of every message it sends, for 90 seconds. It is a quick experiment,
not tied to an issue, and nothing is stored. The address is optional, and
its default is a fixed mainnet peer, so pass your own:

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
