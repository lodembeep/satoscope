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
  them, folded into rings when zoomed out. A click on a dot follows its money
  over the map and lists its addresses, a tree shows it step by step, an address
  can be searched, a second mode shows a row for each address, and a warp mode
  draws the chain from the first block (see "Open the map").

## What does not work yet

- The map is rough where it is busy: zoomed in on a busy hour the lines cover
  each other, and most dots are drawn at the smallest size.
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

## Install

Satoscope is built from its source, on Linux or Windows. There is nothing to
download ready-made yet. Start at step 1 on an empty machine.

You need:

- Rust 1.95 or newer (some libraries it uses ask for it). Step 2 installs the
  current one.
- A C compiler and linker: one library, `libsecp256k1`, is written in C and is
  built with the programs. Only building needs it.
- Git, to get the source.
- For the map, a graphics card with a driver for Vulkan or OpenGL (Linux), or
  DirectX 12 or Vulkan (Windows).

The minimum machine:

- 16 GB of RAM given to Satoscope (`--memory` or `memory_gb`, so the machine
  itself needs more),
- a dedicated graphics card. Only a GTX 1080 has been measured so far,
- the index on an SSD.

The programs still start with less, down to 1 GB for the sync and 2 GB to sync
in the map, and the window then says above the timeline that the machine is
below the minimum (the disk is only checked on Linux). Disk space for the index
is not measured yet.

### 1. System packages

On Ubuntu or Debian:

```bash
sudo apt update
sudo apt install build-essential git curl
sudo apt install libx11-6 libx11-xcb1 libxcursor1 libxi6 libxkbcommon0 libxkbcommon-x11-0 libwayland-client0 libwayland-egl1 libegl1 libvulkan1 mesa-vulkan-drivers
```

On Fedora:

```bash
sudo dnf install gcc git curl
sudo dnf install libX11 libX11-xcb libXcursor libXi libxkbcommon libxkbcommon-x11 libwayland-client libwayland-egl libglvnd-egl vulkan-loader mesa-vulkan-drivers
```

On Arch:

```bash
sudo pacman -S --needed base-devel git curl
sudo pacman -S --needed libx11 libxcursor libxi libxkbcommon libxkbcommon-x11 wayland libglvnd vulkan-icd-loader
```

The second line of each is for the map only, and a desktop system has most of it
already. On Arch also install the Vulkan driver of your card: `vulkan-intel`,
`vulkan-radeon` or `nvidia-utils`. With an NVIDIA card on the others, use
NVIDIA's own driver.

On Windows, install [Git](https://git-scm.com/download/win) and keep the driver
of your graphics card up to date. The C compiler comes with step 2.

### 2. Rust

On Linux, with rustup, then open a new terminal:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

On Windows, download and run `rustup-init.exe` from
[rust-lang.org](https://rust-lang.org/tools/install). Accept when it offers to
install the Visual Studio C++ build tools (by hand: the workload "Desktop
development with C++"). Then open a new PowerShell.

`rustc --version` shows 1.95 or more. If you already had an older Rust, run
`rustup update`.

### 3. The source

```bash
git clone https://github.com/lodembeep/satoscope.git
cd satoscope
```

### 4. Build and install

In the `satoscope` folder. The first build compiles many libraries, so it takes
a while:

```bash
cargo install --locked --path crates/satoscope
```

```bash
cargo install --locked --path crates/satoscope-ui
```

The first is the program `satoscope`, the second the map `satoscope-ui`. Cargo
puts both in `~/.cargo/bin`, which rustup adds to your `PATH`. `satoscope
--help` lists the commands, `satoscope <command> --help` explains one.

### 5. First run

Check that the program answers:

```bash
satoscope --version
```

Then sync the first 10,000 blocks (next section). It finds its peers by itself
and draws progress bars, and ends by writing the days and grouping the
addresses. Then open what you synced:

```bash
satoscope-ui --folder ~/satoscope-index --memory 16
```

It shows the map, and says `Map only, no sync` until a last height is in the
config file (see "The config file").

On Windows, the same commands for PowerShell are in [COMMANDS.md](COMMANDS.md).

### Update

```bash
git pull
```

Then step 4 again. If a new version cannot read your index, it says so, and you
sync into a new folder.

### Uninstall

```bash
cargo uninstall satoscope satoscope-ui
```

Then delete your index folder and `~/.config/satoscope`. `rustup self
uninstall` removes Rust too, if nothing else uses it.

### When something goes wrong

- `satoscope` is not found: open a new terminal. `~/.cargo/bin` must be on your
  `PATH`.
- `linker 'cc' not found`, or `link.exe` on Windows: the C compiler of step 1 or
  2 is missing.
- A library asks for a newer `rustc`: run `rustup update`.
- `the open file limit is ...`: the hard limit, `ulimit -Hn`, has to be 2048 or
  more. The program raises a lower soft limit, often 1024, by itself.
- The map's window does not open: install the graphics packages of step 1, and
  update the driver.
- No peer is found: the machine must reach the internet, and port 8333 outward.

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
satoscope sync --folder ~/satoscope-index --memory 16 --last-height 10000
```

The folder of the index is a new one, or one an earlier run made. The memory,
in GB, is the limit of the whole run: `8` is only an example, and any whole
number from 1 up to the machine's memory works. On Linux the index needs 2048
open files. The program raises a lower limit where the hard limit allows, and
else stops and says to check `ulimit -Hn`. To keep a log, pipe it:

```
satoscope sync --folder ~/satoscope-index --memory 16 --last-height 10000 2>&1 | tee run.log
```

The target is the first 100,000 blocks, which is enough (a full mainnet
sync is not the goal). That is the same command with last height 100000:

```
satoscope sync --folder ~/satoscope-index --memory 16 --last-height 100000
```

### The config file

Settings can be written once, in `~/.config/satoscope/satoscope.toml`,
instead of typed. When there is none, `sync`, `regroup`, `query` and `satoscope-ui` make it
with the defaults and print `Made <path> with the defaults`. `folder`,
`memory_gb` and `last_height` have no default, so they are examples behind a
`#`: remove the `#` and set them. A file that is there is only ever read.
For instance:

```toml
folder = "~/satoscope-index"
memory_gb = 16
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
satoscope-ui [--folder <dir>] [--memory <GB>]
```

Installed as in "Install". It opens a window, starts the sync with the settings of the config file, as
`satoscope sync` does, and draws the transactions placed in time as the blocks
arrive. A line above the timeline says what the sync is doing. Closing the
window or Ctrl+C saves first. On Linux it needs a graphics card with a Vulkan
or OpenGL driver.

- The window takes a quarter of the memory entered and the sync the rest, so a
  sync needs at least 2 GB. With no sync to run, the window takes all of it.
- Without `last_height`, the window shows the map and does not sync.
- If something else is syncing the folder, the window says so and shows the map.
- While blocks come in, the sync saves at least every 5 seconds. If two saves do
  not fit in the window's memory together, new blocks are not shown and the
  window says so: restart it, with more memory if need be.
- The window says at the top of the map what it is still reading.

### Move around

- Drag to move, turn the wheel to zoom in time, and click or drag the timeline
  to go elsewhere.
- While single dots show, Ctrl and the wheel zoom up and down, around the mouse.
  Going out to rings brings the whole height back.
- The top left says where the view is: click a part of it to go there. Esc lets
  go of a followed path, and with none goes one step out (not while you type in
  the search box).

### Warp

- Once the chain is read, the map draws itself from block 0 in chain order: the
  dots appear at their time and the lines grow from maker to spender. It does so
  at every opening and after 5 minutes without input (see "Settings"). The warp
  button starts from the left edge of the view instead, with what came before
  already drawn.
- It goes a day a second, with buttons for slower and faster (1 hour to 64 days
  a second) and stop. A drag, the wheel, a click or Esc also stops it and leaves
  the view there. What it showed stays until you zoom: dragged across, it stays
  in dots, with the whole chain drawn. Until you zoom or move, the warp button
  goes on from where it stopped.
- A warp that started after 5 minutes without input ends at any mouse move,
  click, wheel or key, and gives back the window as it was left. That first
  touch does nothing else.
- Every transaction gets its dot: a warp never turns into rings and never stops
  to wait. Where even 2 days hold more than 5,000 transactions, the sizes and
  the biggest coin lines of each block arrive block by block, as many lines as
  stay smooth, and the map says how many of them it draws. A stretch still being
  read shows bare dots until it arrives. Quiet stretches are not skipped.
- It runs in Transactions, with the side panel and the followed path hidden.

### Settings

The settings button at the top right opens a panel with five switches, all on at
first:

- coin lines, and the arcs between rings but for those of a ring you point at (a
  followed path shows either way),
- dots, so you can see the lines alone (a hidden dot can still be pointed at and
  clicked),
- dot sizes by amount,
- warp at opening,
- warp when left alone, after 1 to 120 minutes (5 at first).

A change acts at once and doesn't move the view. Esc or the button closes the
panel, which also shows the version and commit you are running. The choices are
kept in `window.toml`, beside the config file, which the panel leaves alone.

### Rings, dots and lines

- Zoomed out, the transactions of a month, week, day or hour fold into one ring,
  whose area follows how many there are, against the busiest period of that
  length in the whole chain. Point at it for its dates, count, blocks and output
  total (change included), and click it to zoom to it.
- Single dots show while a day is wide enough to be a column, as many as your
  machine can show. A view with more than it reads in full draws only the
  biggest coin lines and says how many. Across and up follow the zoom: from two
  days in view, the day and the time of day; from three hours, the hour and the
  minute; closer, the block and the place in it. The top of the map says which.
  On these axes a block stands at least 30 seconds after the block before.
  Within a column of a day or an hour a line can still run a little to the
  left. Until a view is read, its transactions show as bare dots.
- The lock scale button keeps the scope while you zoom: dots stay dots on the
  same two axes, and rings stay rings of the same period. Locked, the view goes
  no further out than it can draw, and the map says so: as many dots as the
  window holds at once, or 1,500 rings. Where even the narrowest view holds too
  many dots, only the biggest coin lines are drawn.
- A dot is bigger the more its transaction pays: the smallest up to 0.001 BTC,
  half a smallest dot more with each ten times the money, and four times the
  smallest from 1,000 BTC. Newly mined coins are
  green. Point at it for its date and block.
- A line goes from the transaction that made coins to the one that spends them,
  thicker for more money, and very faint when both ends are off screen. Zoomed
  out, a ring shows its biggest link to a later period as an arc, and all its
  links when you point at it.
- Past 3,000 lines on screen each gets fainter the more there are, so a busy
  stretch doesn't close into a wall. All are still drawn.
- With nothing followed, pointing at a dot lights where its coins came from and
  went, as far as what is in view goes.

### Follow a transaction

- In Transactions, click a dot to follow it: the lines of everywhere its coins
  came from and went are drawn bright at every zoom, through 500 transactions at
  most, and it says how many at least are left out. Over rings the path is a
  bead with a count for each period, and arcs to later ones.
- Click a dot on the path to see its details, and again for its money tree. A
  click on a dot off the path follows that one instead. Empty space keeps the
  path.
- Esc lets go of the point looked at first, then of the path.
- The panel on the right shows its transaction id, what it pays in all, and the
  addresses its coins came from and went to, each with its amount and number of
  transactions. Point at a row to light its lines, click it to search it.
- The panel copies the block number, the id, the total, and the amount and
  address of the row you point at.

### Search

The box at the top searches an address, or an id as `id 1234`, and takes pasted
text. It shows the number of transactions and the balance, marks them in gold on
the map and the timeline, and steps to the earlier or later ones. A very busy
address arrives in pieces, and the x button stops it.

### Addresses

The switch on top changes between Transactions and Addresses, and keeps the time
in view and the pin. In Addresses each address in view has a row, thicker the
more it holds. A transaction is a bar that joins rows: a hollow end is paid
from, a full end is paid to, and a small loop is money that came back. The
searched address comes first, then those of the pinned transaction, then those
that moved the most, and when dots fold into rings only the first two kinds.
Drag up or down for more rows, click a name to search it, and click a bar to pin
its transaction. A dot by each name is bigger the more transactions the address
has, and green if it was paid newly mined coins.

### The money tree

Click the followed dot or a point looked at again, or the pinned bar in
Addresses, to see where its money came from
(left) and where it went (right), a step for each transaction. The biggest coin
goes straight on, each with its amount and how long it waited.

- Four or more payments in a straight chain fold into one, which a click unfolds.
- A tree stops at 500 transactions and says how many more at least are left out.
- A big tree opens on its own transaction. Scroll to pack or spread the rows.
- Click a transaction for its own tree, drag to move, and click an amount to
  copy it.
- Click an address in the panel to light its way through the tree. Click it
  again or press Esc to let go.
- Esc, the map button, a search, the top left or the timeline goes back.

### What it reads and keeps

The index keeps only hashes of addresses and no transaction ids. On mainnet both
are read from blocks fetched from a public peer, an address from the block that
first paid it, checked against the index. That peer learns which blocks you look
at. Until an address arrives its id is shown, with why. On other chains nothing
is fetched. A sixteenth of the window's memory is kept for this.

The map reaches the last block of the index, and reads dots and lines only for
what is in view. If the arcs of hours and days do not fit in the window's
memory, the oldest are left out and the top bar says so. The window keeps a copy
of its view of the whole chain in a file `map` in the index folder, so the next
launch reads only the newer blocks. You can delete it.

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

A change is done when these pass. The tests that crash the engine or fill its
disk only run on Linux.

```bash
rustup component add clippy rustfmt
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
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
- `docs/`: how it is designed. `docs/Phase 4.md` is the map, and
  `docs/map-scopes.md` lists its scopes.
- [CHANGELOG.md](CHANGELOG.md): what each version added.
- [LICENSE](LICENSE): MIT.
