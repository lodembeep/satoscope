#!/bin/sh
set -eu

OUT="crates/ingest/fixtures/regtest-chain.hex"

cli() {
    docker compose exec -T bitcoind bitcoin-cli -regtest -rpcuser=satoscope -rpcpassword=satoscope "$@"
}

HEIGHT=$(cli getblockcount)

: > "$OUT"
i=0
while [ "$i" -le "$HEIGHT" ]; do
    HASH=$(cli getblockhash "$i")
    cli getblock "$HASH" 0 >> "$OUT"
    i=$((i + 1))
done

echo "Wrote $((HEIGHT + 1)) blocks to $OUT"
