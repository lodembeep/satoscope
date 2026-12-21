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

With `bitcoind` up, sync headers and fetch the whole chain, persisting the
LMDB env instead of using a throwaway directory (created automatically if
it doesn't exist; pick any path, on any OS):

```
cargo run -p ingest --example fetch -- 127.0.0.1:18444 16 ./satoscope-db
```

`addr`, `window` and the db directory are all optional positional args
(defaults: `127.0.0.1:18444`, window `16`, a deleted-on-exit tempdir).

Inspect what ended up in the `blocks` database:

```
cargo run -p index --example dump_blocks -- ./satoscope-db
```

Prints one `height: hash` line per stored block.

With `bitcoind` up, sync headers, fetch the whole chain, and index every
block (`addr_out`, the UTXO map, `tx_edges`), logging the UTXO cache hit
rate:

```
cargo run -p ingest --example index_chain -- 127.0.0.1:18444 16 ./satoscope-db ./satoscope-utxo-db
```

`addr`, `window`, the main db directory and the UTXO db directory are all
optional positional args (defaults: `127.0.0.1:18444`, window `16`,
`./satoscope-db`, `./satoscope-utxo-db`).

Inspect what ended up in `tx_edges`, with each output's `addr_id`
resolved to its script via `addr_rev`:

```
cargo run -p index --example dump_tx_edges -- ./satoscope-db
```