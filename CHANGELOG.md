# Changelog

One section per milestone, newest first. Version `0.<milestone>.0`
is a finished milestone, `-dev` marks a build of one still being made, and a
later number, such as `0.4.1`, fixes a finished one.

## 0.6.0-dev: M6, a better map (being built)

### Added

- Ctrl and the wheel zoom the map up and down, with finer names of the heights
  the closer it goes. Going out to rings brings the whole height back.

## 0.5.0: M5, first pixels (2026-12-30)

Tag `v0.5.0`.

### Added

- `satoscope-ui`, a program of its own for the 2D map (`docs/Phase 4.md`), in
  a window on Linux and Windows. It draws one dot for each transaction of an
  index, placed in time, with drag, zoom, time labels and a timeline. Pointing
  at a dot shows its date and block.
- Opening `satoscope-ui` starts the sync from the config file, with a status
  line, and the map grows as blocks arrive. Closing it saves first.
- Zoomed out, the transactions of a month, week, day or hour fold into one ring,
  bigger the more there are. Pointing at it shows its dates, count, blocks and output
  total, and a click zooms to it. Single dots show while a day is wide enough to
  be a column, and 5,000 transactions at most are in view.
- Single dots stand on two time axes that follow the zoom: days across and the
  time of day up, hours across and the minute up, or blocks across and the place
  in the block up. They slide when the axes change.
- Coins are drawn: between single dots as lines, thicker for more money, when
  an end of the coin is on screen, and very faint when neither is. Zoomed out, each ring shows its biggest link to
  a later period as an arc, and all its links when pointed at. Pointing at a dot
  lights where its coins came from and went, as far as what is in view goes, and
  a pinned dot lights all of it, through 500 transactions at most. The counts of
  the rings moved under them.
- A click on a dot pins it, with a gold ring: its ways stay lit while the view
  moves. A click on another dot moves the pin, and Esc or a click on empty space
  lets go.
- A pinned dot shows its transaction id, read from a public peer's block, and
  what it pays in all.
- A pinned dot lists its addresses in a panel: what it spent from and paid to,
  with amounts and each address's number of transactions. A search takes an
  address or its id and marks its transactions in gold on the map and the
  timeline. A very busy address arrives in pieces and can be stopped. The
  written address is read from a block fetched from a public peer, on mainnet
  only; until then the id is shown, and why. The block of the pinned dot gives
  all the addresses it pays at once. That peer learns which blocks are looked
  at. A sixteenth of the window's memory is kept for it.
- The addresses mode, by a switch on top: a row through time for each address in
  view, thicker when it holds more, and a bar for each transaction that joins
  the rows it spends from and pays. A click on a name searches the address, and
  one on a bar pins the transaction. The time in view and the pin stay when the
  mode changes.
- A pinned dot or bar clicked again opens its money tree: where its money came
  from to the left and where it went to the right, the biggest coin straight on.
  Straight chains of four or more payments fold into one. A tree stops at 500
  transactions and says how many more at least are left out. Its rows pack with
  the scroll wheel.
- A transaction dot is bigger the more its transaction pays, on a log scale, and
  newly mined ones are green. In the addresses mode a dot by each name is sized
  by the address's transaction count, and green if it was paid newly mined coins.
- While the window is reading it says so at the top of the map, with a bar for
  the chain at the start and for the balances of the addresses mode.
- A lock scale button in the transactions mode keeps what across and up stand
  for while zooming.
- In a money tree, a click on an address lights its way: the transactions it is
  in and its coins between them.
- Text pastes into the search box. The panel copies the block number,
  transaction id, total, amounts and addresses, and a click on an amount in a
  money tree copies it.
- The map reaches the last block of the index, whatever its height. For the whole
  chain it keeps only each block's time and size and the totals of the periods.
  Dots and coins are read for one scope, the blocks in view and some around
  them, and dropped when the view leaves. If the arcs of hours and days do not
  fit in memory, the oldest are left out and the top bar says so.
- The top left says where the view is, by year, month, day and hour, and a click
  on one goes there. Esc lets a pin go, and with none goes one step out.
- The map is saved in a file `map` in the index folder, all but the newest 100
  blocks, so a relaunch reads only the newer ones. It is only a copy: if it does
  not match the index, the map is read from the index as before.

### Data formats

| Format                  | Version |
|-------------------------|---------|
| Index schema            | 5       |
| CoinJoin rule           | 1       |
| Engine list             | 3       |
| Engine sorted files     | 1       |
| Engine sorted sections  | 1       |
| Map's saved copy        | 2       |

## 0.4.1: a fix after M4 (2026-12-29)

Tag `v0.4.1`.

### Fixed

- A coinbase that repeats an earlier one now takes over its coin, as in Bitcoin
  Core, so the coin is recorded as made by the later block (91,842 and 91,880).
  Balances were right already. An index synced before still opens, and keeps
  the earlier block as the maker of those two coins.

## 0.4.0: M4, queries and one program (2026-12-29)

Tag `v0.4.0`.

### Added

- One program, `satoscope`, with the commands `sync`, `regroup` and `query`,
  named options and `--help` on each, installed with `cargo install`.
- `satoscope query` looks an address up: its transactions, its ancestors and
  its inheritors.
- A config file, `~/.config/satoscope/satoscope.toml`, for the settings typed
  in the command, made with the defaults when there is none.
- A version number, shown by `satoscope --version`.
- On Linux, `kill` saves a sync and exits, as Ctrl+C does. A sync that is asked
  to stop says that it is saving.
- On Linux, the program raises its open file limit to the 2048 the engine needs
  where the hard limit allows.
- It builds and runs on Windows. The formats are the same as on Linux.
- A filter over the addresses of each history file of the engine.
- The `query` library: everything an address or a group did, walks that follow
  its coins to ancestors and inheritors within limits that say what they cut,
  details of a transaction fetched from a peer, and walks packed for the GPU.
  `cargo bench -p query` and the example `time_queries` time it.
- The index keeps, for each spent coin, which transaction made it and which
  spent it, so a walk can follow coins.
- The limits of `query` and the rows it prints can be set in the config file.

### Changed

- `--network` is `bitcoin` unless another is given.
- The index is schema version 5. A folder made before, also by an earlier
  `0.4.0-dev`, is refused and not migrated: sync it again.

### Removed

- The example `index_chain` and the program `query`, with their arguments
  given by position and the word `engine` in front. `satoscope` replaces them.
- The LMDB index, with `dump_blocks`, `dump_links`, `hash_index` and
  `profile_rollups`. The storage engine is the only index. An index made with
  LMDB cannot be opened, and there is no migration: sync it again.
  `hash_store` now compares two engine folders.

### Data formats

| Format                  | Version |
|-------------------------|---------|
| Index schema            | 5       |
| CoinJoin rule           | 1       |
| Engine list             | 3       |
| Engine sorted files     | 1       |
| Engine sorted sections  | 1       |

## 0.3.0: M3, rollups and clusters (2026-12-24)

Tag `v0.3.0`. A program built from that tag still reports `0.0.0`: the version
number was introduced after it.

### Added

- Amounts and balances: the amount of each address per transaction, the
  balance after it, and the value of each coin.
- Counts per address for each day, with weeks, months and years summed on
  request.
- Miner tags on addresses.
- The links between addresses for each day.
- Groups of addresses that are spent together, with likely CoinJoins left out
  (the limit is 5 by default, and no command changes it yet), and the counts
  of each group for each day.
- A storage engine of its own, as `index_chain engine`, next to the LMDB index.
- `hash_index` and `hash_store`, which compare what two indexes hold.

### Changed

- The sync follows the RAM limit entered at the start, from 1 GB up.
- Blocks are downloaded from at least 100 peers at once, ranked by their
  speed.

### Data formats

| Format                  | Version |
|-------------------------|---------|
| LMDB layout             | 4       |
| Derived tables          | 1       |
| CoinJoin rule           | 1       |
| Engine list             | 2       |
| Engine sorted files     | 1       |
| Engine sorted sections  | 1       |

An index made with layout 3 is refused and not migrated: sync it again.
