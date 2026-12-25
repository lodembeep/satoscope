# Satoscope commands

Type them in PowerShell, from the project folder. Replace what is between
`<...>`. What is between `[...]` is optional.

| I want to | Command |
|---|---|
| Download blocks | `index_chain` (section 1) |
| Look up an address | `query` (section 2) |
| Make the address groups again | `index_chain regroup` (section 3) |
| Check or compare indexes | `hash_store` (section 4) |
| Measure the speed | `time_queries`, `cargo bench` (section 5) |
| Check the code | `cargo test` and others (section 7) |

## 1. Download blocks

```powershell
cargo run --release -p ingest --example index_chain -- seeds 16 "$HOME\satoscope-index" bitcoin 100000 4
```

The values are typed in this order. To give one, give all those before it.

| # | Value | In the example | Default |
|---|---|---|---|
| 1 | `seeds`: public peers | `seeds` | `seeds` |
| 2 | window, has no effect with `seeds` | `16` | `16` |
| 3 | folder of the index | `"$HOME\satoscope-index"` | none |
| 4 | network | `bitcoin` | none |
| 5 | last block, or `tip` to follow the chain without stopping | `100000` | none |
| 6 | most memory to use, in GB | `4` | none |
| 7 | transactions per save | | `200000`, or fewer when the memory is small |
| 8 | fewest peers to use at once | | `100` |

- **Stop**: Ctrl+C. What is done is saved.
- **Resume**: run the same command again, with the same folder.

## 2. Look up an address

```powershell
cargo run --release -p query -- <address or id> "$HOME\satoscope-index" 1
```

Prints the balance, the transactions, the ancestors and the inheritors. The `1`
is the memory in GB. The command only reads the index.

| Option | Effect |
|---|---|
| `--all` | prints every row, instead of the first and last ones |
| `--details` | prints the real addresses and the txids. Downloads blocks from public peers, which see which ones are asked for |

Examples:

```powershell
cargo run --release -p query -- 9 "$HOME\satoscope-index" 1
```

```powershell
cargo run --release -p query -- 12higDjoCCNXSA95xZMWUdPvXNmkAduhWv "$HOME\satoscope-index" 1 --all
```

## 3. Make the address groups again

```powershell
cargo run --release -p ingest --example index_chain -- regroup "$HOME\satoscope-index" 4
```

Only useful after changing `coinjoin_min` in the config file. Downloads nothing.
Run it when no sync is running.

## 4. Check or compare indexes

Print the last block and a fingerprint of each table:

```powershell
cargo run --profile profiling -p ingest --example hash_store -- engine "$HOME\satoscope-index" 1
```

Compare two indexes that end at the same block:

```powershell
cargo run --profile profiling -p ingest --example hash_store -- compare <folder-a> <folder-b> 1
```

Run them when no sync is writing to these folders.

## 5. Measure the speed

On your index, with one or more addresses:

```powershell
cargo run --release -p query --example time_queries -- "$HOME\satoscope-index" 1 <address>
```

On generated chains, without an index:

```powershell
cargo bench -p query
```

## 6. Print the version

```powershell
cargo run --release -p ingest --example index_chain -- --version
```

```powershell
cargo run --release -p query -- --version
```

## 7. For development

| Command | Effect |
|---|---|
| `cargo build --release --workspace` | builds the libraries and `query` |
| `cargo format` | formats the code (changes the files) |
| `cargo format-check` | checks the formatting |
| `cargo run-clippy` | looks for common mistakes |
| `cargo check-workspace` | checks that everything compiles, without making a program |
| `cargo test-workspace` | runs all the normal tests |

The commands with a hyphen, such as `cargo run-clippy`, are shortcuts of this
project, set in `.cargo/config.toml`.

### With a peer

Print the messages of a public peer for 90 seconds:

```powershell
cargo run -p ingest --example sniff -- <peer-ip>:8333
```

### With the test chain (Docker)

Only for development tests. Satoscope does not need it to work.

| Command | Effect |
|---|---|
| `docker compose up -d bitcoind` | starts the test chain |
| `docker compose down` | stops and removes it |
| `cargo run -p ingest --example handshake` | connects to it and prints what it says about itself |
| `cargo run -p ingest --example fetch` | downloads its blocks and keeps nothing |
| `cargo test -p ingest -- --include-ignored` | also runs the long tests and those that need it |

Two scripts need a Unix shell, such as Git Bash:

| Command | Effect |
|---|---|
| `./scripts/mine.sh` | adds blocks to the test chain |
| `./scripts/dump-fixture.sh` | replaces `crates/ingest/fixtures/regtest-chain.hex` with the blocks of the test chain |

## 8. Type less: the config file

Satoscope reads `~/.config/satoscope/satoscope.toml` if it exists. It does not
create it. To create it:

```powershell
New-Item -ItemType Directory -Force "$HOME\.config\satoscope"
```

```powershell
notepad "$HOME\.config\satoscope\satoscope.toml"
```

Possible content:

```toml
folder = "~/satoscope-index"
network = "bitcoin"
last_height = 100000
memory_gb = 4
```

The commands then become:

```powershell
cargo run --release -p ingest --example index_chain
```

```powershell
cargo run --release -p query -- <address or id>
```

What is typed wins over the file. The other settings are `addr`, `window`,
`batch_txs`, `peers` and `coinjoin_min`.
