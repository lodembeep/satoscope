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