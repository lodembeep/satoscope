# satoscope

A Bitcoin indexer in Rust, with a first map of how money moves between
addresses.
It reads blocks from public Bitcoin peers.

**You do not need a Bitcoin node, and nothing here asks you to run one.**

## What works

- Downloads blocks from many public peers at once, found through the DNS seeds
  of Bitcoin Core.
- Indexes them into its own storage engine: which addresses each transaction
  links, with amounts and balances.
- Resumes after a crash, follows new blocks and undoes reorgs of up to 100
  blocks.
- Counts what each address did by day, week, month and year, and tags miners.
- Groups addresses that are spent together, leaving likely CoinJoins out.
  No command shows the counts, the tags or the groups yet.
- Looks an address up: its transactions, who may have fed it and whom it may
  have fed.
- You set how much memory it may use, from 1 GB up.
- `satoscope-ui`, a second program, is the map. It syncs in a window and draws
  the transactions placed in time as the blocks arrive, with the coins between
  them, folded into rings when zoomed out. A dot can be pinned to see its
  addresses and follow its money through a tree, an address can be searched,
  and a second mode shows a row for each address (see "Open the map").

## What does not work yet

- The map is rough where it is busy: zoomed in on a busy hour the lines cover
  each other, and most dots are drawn at the smallest size. With a long chain
  the first blocks take some seconds to show.
- The whole chain has not been synced. The target so far is the first 100,000
  blocks.
- Proof of work and merkle roots are not checked. This is a known gap, left on
  purpose for now: the peers are trusted for both.
- At the smallest memory limits, or on very large indexes, a run can stop
  instead of slowing down.
- The index format can change without a migration. Then you sync again.

## How it is built

Satoscope is built by a crew of Claude agents (Claude is an AI made by
Anthropic). They write the code, the tests and the docs, and review each
other's work. A human maintainer decides what gets built and runs every real
sync. Commits are signed with the agent's role: Mr. Meeseeks or Necron Ferengi
for code, Aun'Vael for UI code, The Scribe for docs and Tech Priest for
reviews. No outside person has reviewed the code.

## Requirements

- Rust, the current stable release, and a C compiler.
- Linux or Windows. On Windows, Rust with the MSVC toolchain. The tests that
  crash the engine or fill its disk only run on Linux.
- On Linux, a hard limit on open files of 2048 or more (`ulimit -Hn`). The
  program raises a lower soft limit, often 1024, by itself.
- Disk space for the index: not measured yet.

## Install

In the project folder:

```
cargo install --locked --path crates/satoscope
```

This builds the program `satoscope` and puts it where Cargo keeps programs
(`~/.cargo/bin`, which rustup adds to your `PATH`). Run it again after you
update the code. `satoscope --help` lists the commands, `satoscope <command>
--help` explains one, and `satoscope --version` prints the version and the
commit it was built from.

## Sync mainnet

`satoscope sync` finds public mainnet peers through the DNS seeds of Bitcoin
Core and downloads blocks from at least 100 of them at once (not the 7 seeds
themselves, which are only asked for addresses), replacing the ones that fail,
are pruned or are far slower than the rest. The block progress shows how many
are connected, such as `100/100 peers`, and a line `Peer <address> replaced:
<reason>` tells when one is swapped.

Start with the first 10,000 blocks, so that a problem shows up in minutes
and not days. With a last height, the run stops there and does not follow
the tip:

```
satoscope sync --folder ~/satoscope-index --memory 8 --last-height 10000
```

The folder of the index is a new one, or one an earlier run made. The memory,
in GB, is the limit of the whole run: `8` is only an example, and any whole
number from 1 up to the machine's memory works. On Linux the index needs 2048
open files. The program raises a lower limit where the hard limit allows, and
else stops and says to check `ulimit -Hn`. To keep a log, pipe it:

```
satoscope sync --folder ~/satoscope-index --memory 8 --last-height 10000 2>&1 | tee run.log
```

The target is the first 100,000 blocks, which is enough (a full mainnet
sync is not the goal). That is the same command with last height 100000:

```
satoscope sync --folder ~/satoscope-index --memory 8 --last-height 100000
```

### The config file

Settings can be written once, in `~/.config/satoscope/satoscope.toml`,
instead of typed. When there is none, `sync`, `regroup` and `query` make it
with the defaults and print `Made <path> with the defaults`. `folder`,
`memory_gb` and `last_height` have no default, so they are examples behind a
`#`: remove the `#` and set them. A file that is there is only ever read.
For instance:

```toml
folder = "~/satoscope-index"
memory_gb = 8
last_height = 100000
```

With that file, the run above is:

```
satoscope sync
```

What is typed wins over the file, and the file wins over the defaults. A run
that takes settings from the file says which. A file with an unknown setting
or a bad value is refused before anything is made, with the line that is
wrong.

| Option of `sync` | Name in the file | Default |
|------------------|------------------|---------|
| `--folder <dir>`: folder of the index | `folder` | none, needed |
| `--memory <GB>`: memory limit | `memory_gb` | none, needed |
| `--last-height <n\|tip>`: last height to index, or `tip` to follow the chain | `last_height` | none, needed |
| `--network <name>` | `network` | `bitcoin` |
| `--peers <n>`: peers to download from at once, at least | `peers` | `100` |
| `--batch-txs <n>`: transactions per save | `batch_txs` | `200000`, or fewer when the memory is small |
| `--addr <ip:port>`: one peer instead of the seeds, for debugging only | `addr` | `seeds` |
| `--window <n>`: blocks asked of that one peer at once | `window` | `16` |
| CoinJoin limit of the address groups (file only) | `coinjoin_min` | `5` |

In the file, `folder` is a full path or starts with `~/`, and `last_height` is
a height or `"tip"`.

A run that reaches its last height groups the addresses that are spent
together. A transaction with at least `coinjoin_min` distinct input
addresses and at least `coinjoin_min` outputs of one amount is taken for a
CoinJoin and joins none. The groups keep the limit they were made with. To make them again with the one
now in the file, with no peer and no new block:

```
satoscope regroup
```

`regroup` takes the folder and the memory, from `--folder` and `--memory` or
from the file.

A number of transactions per save that the memory cannot hold is refused,
and the message names the largest that fits.

With `--last-height tip`, the same command indexes to the tip and then
keeps indexing new blocks as they come. That is possible, but not the goal, and
a reorg at the tip is rolled back (see below).

Before blocks appear, the run downloads every header (close to a million on
mainnet). On a terminal it then draws progress bars, with the speed and the
time left, and a line under the blocks bar that says which block the writer
is indexing. When the output is piped it prints plain lines instead, about
one every 5 seconds, so `run.log` stays readable. The progress goes to
stderr, hence `2>&1`. The time left is optimistic: early blocks are tiny and
later ones are not, so the speed drops. The lines and the bars are described
in `docs/Phase 2.md`, section 7.

Ctrl+C, or `kill` on Linux, saves what is indexed and exits. The run prints
`Stopping: saving what is indexed before exiting...` while it does. Once the
last block is indexed, the run writes the days and groups the addresses.
Ctrl+C and `kill` do not stop that part. Peers that are slow or gone are
replaced by the run itself. If it stops anyway, run the same command again
with the same folder. It resumes where the last save was, and
asks the peers only for the headers after the last indexed block. A
reorg at the tip is rolled back: when a peer shows a chain with more work,
the run undoes the blocks that left the chain and indexes the new ones,
printing `Reorg: rolled back N block(s), now at height H`. This works for
the last 100 blocks. A peer with less work is skipped. A deeper reorg with
more work stops the run with an error. A run limited to an old
height, such as 100000, never meets a reorg. If the
folder holds an index of another chain, for instance after resetting
the regtest fixture, it stops at once with `could not sync headers: the
peer's chain does not continue from block <hash>`, where the hash is the
last indexed block. Delete the folder and start again.

An index made by the earlier LMDB version of satoscope cannot be opened, and
neither can one of schema version 4, made before the index followed coins.
Give a new folder: the old directories are left as they are.

## Look up an address

```
satoscope query <address|id> [--folder <dir>] [--memory <GB>] [--all] [--details]
```

It prints the balance, the transactions, and the addresses found by following
its coins back and forward, up to 3 hops, where a hop is money changing hands.
The folder and the memory come from the config file if they are not typed. An
address is found only if it was used up to the last block of the index.

The config file can set how far it walks and how much it prints:
`query_hops` (3), `query_fan_out` (50), `query_txs` (100), `query_nodes`
(1000), `query_dust` (546 sats) and `query_rows` (10). What each bounds is in
`docs/Phase 3.md`, section 3.

The index holds no address as text, so other addresses are printed as ids, and
an id can be looked up too. With `--details` their text and the txids are
fetched from public peers, on mainnet only. `--all` prints every row. The rest
is in `docs/Phase 3.md`.

## Open the map

```
cargo install --locked --path crates/satoscope-ui
```

```
satoscope-ui [--folder <dir>] [--memory <GB>]
```

It opens a window, starts the sync with the settings of the config file, as
`satoscope sync` does, and shows the transactions placed in time. The map grows
as blocks arrive: while they come in, the sync saves at least every 5 seconds.
A line above the timeline says what the sync is doing. A newer save is read
beside the one on screen. If the two do not fit in the window's memory
together, new blocks are not shown and the window says so: restart it, with
more memory if need be. Closing the window or Ctrl+C saves first.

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

On Linux it needs a graphics card with a Vulkan or OpenGL driver.

## Inspect the index

A developer tool, not part of the program: `hash_store` prints where an index
ends, and a SHA-256 of each of its tables, and it compares two indexes table by
table. The memory it may use is given in GB:

```
cargo run --profile profiling -p ingest --example hash_store -- engine ~/satoscope-index 1
cargo run --profile profiling -p ingest --example hash_store -- compare <folder-a> <folder-b> 1
```

Run it on indexes no sync is writing to. `compare` needs both to end at the
same block, and exits with 0 if they hold the same data, 1 if they differ and
2 if it was refused (`docs/engine-file-formats.md`, section 9.1). The
`profiling` profile builds into `target/profiling`, so nothing rebuilds
`target/release` next to a running sync.

## Other tools

Connect to a public mainnet peer, then print the command name and payload
size of every message it sends, until Ctrl+C or 90 seconds without one. It
is a quick experiment, not tied to an issue, and nothing is stored. The address is required, any
public peer will do:

```
cargo run -p ingest --example sniff -- <peer-ip>:8333
```

## Format and lint checks

They need two components:

```bash
rustup component add clippy rustfmt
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

`./scripts/dump-fixture.sh` replaces
`crates/ingest/fixtures/regtest-chain.hex` with the blocks of that chain. On
Windows, both scripts need a Unix shell, such as Git Bash.

`docker compose down` tears it down.

Some `ingest` tests need it (e.g. the real P2P handshake) and are marked
`#[ignore]`. With the container up, run them too with:

```
cargo test -p ingest --test fetch --test follow --test handshake \
  --test header_sync -- --include-ignored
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
come. This is the single-address debugging path of `satoscope sync`:

```
cargo run -p satoscope -- sync --addr 127.0.0.1:18444 --network regtest \
  --folder ~/satoscope-regtest --last-height tip --memory 1
```

A config file on the machine also applies here, for what is not typed.
After resetting the regtest chain, delete the folder first.

## More

- [COMMANDS.md](COMMANDS.md): the commands for Windows, one by one.
- [CHANGELOG.md](CHANGELOG.md): what each version added.
- [LICENSE](LICENSE): MIT.
