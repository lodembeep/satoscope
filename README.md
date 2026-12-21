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

With `bitcoind` up, sync headers and fetch the whole chain, logging
throughput. Nothing is stored:

```
cargo run -p ingest --example fetch -- 127.0.0.1:18444 16
```

`addr` and `window` are optional (defaults: `127.0.0.1:18444`, `16`).

With `bitcoind` up, index the whole chain, logging the UTXO cache hit
rate:

```
cargo run -p ingest --example index_chain -- 127.0.0.1:18444 16 ./satoscope-db ./satoscope-utxo-db
```

`addr`, `window`, the main db directory and the UTXO db directory are all
optional (defaults as above). Ctrl+C commits what is done and exits.
Running it again resumes. After resetting the regtest chain, delete both
directories first.

Print the `blocks` or the `links` rows:

```
cargo run -p index --example dump_blocks -- ./satoscope-db
cargo run -p index --example dump_links -- ./satoscope-db
```
