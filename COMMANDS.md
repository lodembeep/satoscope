# Satoscope commands

These are for Windows: type them in PowerShell, the `cargo` ones from the
project folder. Replace what is between `<...>`. On Linux, see `README.md`.

| I want to | Command |
|---|---|
| Install the program | `cargo install` (below) |
| Download blocks | `satoscope sync` (section 1) |
| Look up an address | `satoscope query` (section 2) |
| Open the map | `satoscope-ui` (section 9) |
| Make the address groups again | `satoscope regroup` (section 3) |
| Check or compare indexes | `hash_store` (section 4) |
| Measure the speed | `time_queries`, `cargo bench` (section 5) |
| Check the code | `cargo test` and others (section 7) |

## Install

From the project folder, and again after updating the code:

```powershell
cargo install --locked --path crates/satoscope
```

It needs Rust and a C compiler. `satoscope` alone lists the commands, and
`satoscope <command> --help` explains one.

## 1. Download blocks

```powershell
satoscope sync --folder "$HOME\satoscope-index" --memory 4 --last-height 100000
```

| Option | Meaning | Default |
|---|---|---|
| `--folder` | folder of the index | none |
| `--memory` | most memory to use, in GB | none |
| `--last-height` | last block, or `tip` to follow the chain without stopping | none |
| `--network` | chain | `bitcoin` |
| `--peers` | fewest peers to use at once | `100` |
| `--batch-txs` | transactions per save | `200000`, or fewer when the memory is small |
| `--addr` | one peer instead of the public ones, for debugging only | `seeds` |
| `--window` | blocks asked of that one peer at once | `16` |

- **Stop**: Ctrl+C. The program says it is stopping and saves what is done.
- **Resume**: run the same command again, with the same folder.

## 2. Look up an address

```powershell
satoscope query <address or id> --folder "$HOME\satoscope-index" --memory 1
```

Prints the balance, the transactions, the ancestors and the inheritors.
`--memory 1` is 1 GB. The command only reads the index.

| Option | Effect |
|---|---|
| `--all` | prints every row, instead of the first and last ones |
| `--details` | prints the real addresses and the txids. Downloads blocks from public peers, which see which ones are asked for |

Examples:

```powershell
satoscope query 9 --folder "$HOME\satoscope-index" --memory 1
```

```powershell
satoscope query 12higDjoCCNXSA95xZMWUdPvXNmkAduhWv --folder "$HOME\satoscope-index" --memory 1 --all
```

## 3. Make the address groups again

```powershell
satoscope regroup --folder "$HOME\satoscope-index" --memory 4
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
satoscope --version
```

## 7. For development

| Command | Effect |
|---|---|
| `cargo build --release --workspace` | builds the libraries and `satoscope` |
| `cargo format` | formats the code (changes the files) |
| `cargo format-check` | checks the formatting |
| `cargo run-clippy` | looks for common mistakes |
| `cargo check-workspace` | checks that everything compiles, without making a program |
| `cargo test-workspace` | runs all the normal tests |

The commands with a hyphen, such as `cargo run-clippy`, are shortcuts of this
project, set in `.cargo/config.toml`.

### With a peer

Print the messages of a public peer, until Ctrl+C or 90 seconds without one:

```powershell
cargo run -p ingest --example sniff -- <peer-ip>:8333
```

## 8. Type less: the config file

Satoscope reads `~/.config/satoscope/satoscope.toml`. When there is none,
`sync`, `regroup` and `query` make it with the defaults and say where. They
never change a file that is there. To edit it:

```powershell
notepad "$HOME\.config\satoscope\satoscope.toml"
```

A line starting with `#` sets nothing, so remove the `#` from a setting you
want. For instance:

```toml
folder = "~/satoscope-index"
memory_gb = 4
last_height = 100000
```

The commands then become:

```powershell
satoscope sync
```

```powershell
satoscope query <address or id>
```

What is typed wins over the file. The other settings are `network`, `addr`,
`window`, `batch_txs`, `peers` and `coinjoin_min`, and for `query` the limits
`query_hops`, `query_fan_out`, `query_txs`, `query_nodes`, `query_dust` and
`query_rows` (`docs/Phase 3.md`, section 3).

## 9. Open the map

`satoscope-ui` is a program of its own.

```powershell
cargo install --locked --path crates/satoscope-ui
```

```powershell
satoscope-ui
```

It opens a window, starts the sync with the settings of the config file
(section 8), as `satoscope sync` does, and shows the transactions placed in
time. The map grows as blocks arrive: while they come in, the sync saves at
least every 5 seconds. A line above the timeline says what the sync is doing. A
newer save is read beside the one on screen. If the two do not fit in the
window's memory together, new blocks are not shown and the window says so:
restart it, with more memory if need be. Closing the window or Ctrl+C saves
first.

- The window takes a quarter of the memory entered and the sync the rest, so a
  sync needs at least 2 GB.
- Without `last_height`, the window shows the map and does not sync.
- If something else is syncing the folder, the window says so and shows the map.

Zoomed out, the transactions of a month, week, day or hour fold into one ring,
and a bigger ring holds more of them. Point at a ring for its dates, count,
blocks and output total (change included), and click it to zoom to it.

Single dots show while a day is wide enough to be a column and at most 5,000
transactions are in view. They stand on two time axes that follow the zoom: with
two days or more in view, across is the day and up is the time of day; from
three hours, across is the hour and up is the minute; closer, across is the
block and up is the place in it. The top of the map says which, and the dots
slide when the axes change.

A dot is bigger the more its transaction pays, and the dots of newly mined
coins are green. In Addresses, a dot by each name is bigger the more
transactions the address has, and green if it was paid newly mined coins.

The lock scale button, in Transactions, keeps what across and up stand for while
you zoom. If there get to be too many transactions in view for dots, the rings
show and the map says why.

Lines show the money. Between dots, a line goes from the transaction that made
coins to the one that spends them. Pointing at a dot lights where its coins came
from and went as far as what is in view goes, and a click shows all of it (500
transactions at most). Zoomed out, each ring shows its biggest link to a later
period as an arc, and all its links when you point at it. A thicker line or arc
is more money. A line whose two dots are both off screen is very faint.

Click a dot to pin it: its ways stay lit while you drag and zoom. Pointing at
another dot then only tells about it, clicking another moves the pin, and Esc or
a click on empty space lets go.

A pinned dot also shows its transaction id and what it pays in all, and lists its
addresses on the right: where its coins came from and where they went, each with its amount and its number of transactions. Point
at a row to light its lines, and click it to search that address. The box at the
top searches an address, or an id as `id 1234`: it shows the number of
transactions and the balance, marks them in gold on the map and the timeline,
and steps to the earlier or later ones. A very busy address arrives in pieces, so
its count grows for a while, and the x button stops it.

The index keeps only hashes of addresses and no transaction ids, so on mainnet
both are read from blocks fetched from a public peer: an address from the block
that first paid it, checked against the index. That peer learns which blocks you
look at. Until an address arrives its id is shown, with why: still fetching, or
what is in the way. On other chains nothing is fetched. A
sixteenth of the window's memory is kept for this.

The switch on top changes between Transactions and Addresses, and keeps the time
in view and the pinned dot. In Addresses, each address in view has a row, and its
stream is thicker the more it holds. A transaction is a bar that joins the rows:
a hollow end is paid from, a full end is paid to, and a small loop means that
money came back to the same address. The searched address comes first, then those
of the pinned transaction, then those that moved the most. Drag up or down for
more rows, click a name to search it, and click a bar to pin its transaction.
Zoomed out to where dots fold into rings, only the searched and pinned addresses
have rows.

Click the pinned dot again, or the pinned bar in Addresses, to open its money
tree in place of the map: where its money came from to the left, where it went to
the right, a step for each transaction. The biggest coin goes straight on and
smaller ones branch off, each with its amount and how long it waited. Four or
more payments in a straight chain fold into one, which a click unfolds. A tree
stops at 500 transactions, and then says how many more at least are left out. A
big one opens on its own transaction: scroll to pack the rows or spread them,
and amounts are written where there is room. Click a transaction in it for its
own tree, drag to move, and press Esc or the map button to go back.
A search, the top left or the timeline also closes it.

In a tree, clicking an address in the panel lights its way instead of searching
it: the transactions that pay it or spend what it has, and the coins between
them. Click it again or press Esc to let go.

The panel copies the block number, the transaction id, the total, and the amount
and address of a row you point at. A click on an amount in a money tree copies
it, and you can paste into the search box.

While the window is still reading, it says so at the top of the map: a bar while
it reads the chain at the start or the balances in Addresses, and a line while a
view's dots or addresses have not come.

The map reaches the last block of the index. It reads dots and lines only for
what is in view, so they can take a moment to show. If the arcs of hours and
days do not fit in the window's memory, the oldest are left out and the top bar
says so.

The top left says where the view is: click a part of it to go there. Esc lets go
of a pin, and with none goes one step out. While you type in the search box, Esc
leaves the map as it is.

The window keeps a copy of its view of the whole chain in a file `map` in the
index folder, so the next launch reads only the newer blocks. You can delete it:
the map is then read from the index again.

Drag to move, turn the wheel to zoom in time, point at a dot for its date and
block, and click or drag the timeline to go elsewhere. While single dots show,
Ctrl and the wheel zoom up and down, around the mouse. Going out to rings brings
the whole height back.

The folder and the memory can also be typed, with `--folder` and `--memory`.
