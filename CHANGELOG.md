# Changelog

One section per milestone, newest first. Version `0.<milestone>.0`
is a finished milestone, `-dev` marks a build of one still being made, and a
later number, such as `0.4.1`, fixes a finished one.

## 0.6.0-dev: M6, a better map (being built)

### Added

- Ctrl and the wheel zoom the map up and down, with finer names of the heights
  the closer it goes. Going out to rings brings the whole height back.
- A click on a dot follows its transaction: the lines of its coins' path are
  drawn bright over the map at every zoom, as beads and arcs over rings. A click
  on a point of the path shows its details, one off the path follows that
  instead, and only Esc lets the path go. It stops at 500 transactions, and says
  how many at least are left out.
- On the time axes of the dots a block stands at least 30 seconds after the
  block before, so blocks stand in chain order.
- Warp mode: at opening, from the warp button and after 5 minutes without
  input, the map draws itself in chain order, a day a second, with slower,
  faster and stop. It starts from block 0, and the warp button from where the
  view is. Every transaction gets its dot, and a warp never turns into rings.
  After stop, warp goes on from where it was. Where it is too full to read in
  full, as in a locked view that holds too much, the biggest coin lines of each
  block are drawn, as many as frames stay quick with, and the map says how
  many. A warp that started on its own after a quiet while gives the window
  back as it was, at the first touch.
- The lock scale button holds the scope while zooming: dots stay dots on the
  same axes, and rings stay rings of the same period, no further out than can
  be drawn.
- A view that is still being read shows its transactions as bare dots instead of
  nothing.
- A settings panel: coin lines, dots, dot sizes by amount, warp at opening, and
  warp after 1 to 120 minutes without input. It also shows the version and
  commit. The choices are kept in `window.toml`, beside the config file.

### Changed

- The minimum machine is 16 GB of RAM given to Satoscope, a dedicated graphics
  card (only a GTX 1080 has been measured) and the index on an SSD. The window
  says when the machine is below it, and runs all the same.
- How many dots show follows the memory entered and the speed of the frames.
  Rings come only where a day gets too narrow, no longer past 5,000
  transactions. With no sync to run, the window takes all the memory entered.
- A ring's area follows its number of transactions, against the busiest period
  of the same length in the whole chain.
- Past 3,000 lines on screen each is that much fainter, so busy hours don't
  close into a solid wall. All are still drawn.
- Dot sizes differ more: the smallest up to 0.001 BTC, half a smallest dot more
  with each ten times the money, and four times the smallest from 1,000 BTC.
- The map reads faster: it keeps the blocks it has read and reads on several
  threads, and it sends coin lines to the graphics card only when they change.

## 0.5.0: M5, first pixels (2026-12-30)

Tag `v0.5.0`.

### Added

- `satoscope-ui`, a second program: the 2D map of the chain, in a window on
  Linux and Windows. It starts the sync from the config file and grows as
  blocks arrive (`README.md`, "Open the map", and `docs/Phase 4.md`).
- Transactions placed in time, on axes that follow the zoom, folded into rings
  when zoomed out, with a timeline and a lock scale button.
- The coins between them as lines, and as arcs between rings. A pinned dot
  lights where its money came from and went, shows its id and amount and lists
  its addresses.
- A search by address or id, an Addresses mode with a row for each address,
  and a money tree for a transaction.
- Dots sized by what a transaction pays, newly mined coins in green, and copy
  and paste.
- The map reaches the last block of the index at any height, and keeps within
  its memory by reading only what is in view.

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
