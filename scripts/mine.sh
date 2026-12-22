#!/bin/sh
set -eu

cli() {
    docker compose exec -T bitcoind bitcoin-cli -regtest -rpcuser=satoscope -rpcpassword=satoscope "$@"
}

printf "Blocks to mine [101]: "
read -r BLOCKS
BLOCKS="${BLOCKS:-101}"

cli listwallets | grep -q '"regtest"' \
    || cli loadwallet regtest >/dev/null 2>&1 \
    || cli createwallet regtest >/dev/null

ADDRESS=$(cli -rpcwallet=regtest getnewaddress)

cli -rpcwallet=regtest generatetoaddress "$BLOCKS" "$ADDRESS" >/dev/null

echo "Mined $BLOCKS blocks to $ADDRESS"
