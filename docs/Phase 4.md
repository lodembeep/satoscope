# The map

## 1. Purpose

Phase 4 draws the index as a 2D map of the whole chain. It is milestone M5, the
first map, in eight steps (section 8). This records what was approved on
2026-12-29. All eight steps are built (`0.5.0`): a window that syncs and draws the
transactions and their coins in time, folded when zoomed out, or a row for each
address, with zoom and a timeline. What each one does is in `CHANGELOG.md`.

The map has to work at any height: no block count is a limit to build for.
100,000 blocks are 216,577 transactions (measured).

## 2. The program

`satoscope-ui` is a program of its own next to `satoscope`: a native window,
on Linux and Windows. It draws with wgpu and egui, in WGSL only, without CUDA
(#37). Its crate, `crates/satoscope-ui`, replaced the empty `crates/map`, so
that `satoscope` gets no window or graphics libraries. It uses the same config file, engine and sync code as
`satoscope`.

Opening it starts the sync with the settings of the config file, and the map
grows as blocks arrive. A line above the timeline shows what the sync is doing.
While something shown has not been read yet, the top of the map says so.
Closing the window or Ctrl+C saves first.

## 3. Two modes

One switch moves between them, and keeps the time window, the zoom and the
selection.

- **Transactions.** A dot is a transaction. A line is a coin, from the
  transaction that made it to the one that spent it.
- **Addresses.** An address is a row through time. A transaction is one bar
  that joins the rows of its inputs and outputs, not a line for each pair.
  Money can come back to the same address, and such loops are drawn as they
  are.

Transactions mode is built first.

## 4. Where things are

The scopes of the map, one by one, are in `docs/map-scopes.md`.

- **x is time**, from the block headers (`blocks`).
- **Single dots** stand on two time axes that follow the zoom, by the clock of
  their block's header, but never less than 30 seconds after the block before,
  so blocks stand in chain order. Pointing tells the header's own time.
  From 2 days in view a column is a day and up is the time of day; from 3 hours a
  column is an hour and up is the minute; closer, each block stands at its time
  and up is the place in it, the first one lowest. Within a day or an hour, the
  transactions of a block are spread across the column in block order, so a line
  can run a little to the left there. The dots slide when the axes change.
- The rings, the timeline and the rows of the addresses mode go by a time that
  is never earlier than the block before.
- A lock keeps the scope while zooming, in the transactions mode (#80): the axes
  of the dots, or the period of the rings. Locked dots go no further out than a
  scope holds: the wheel stops there, and a view made wider by dragging, Esc or
  the timeline is drawn in around its middle. Where even the narrowest view
  holds too much, only the biggest coin lines are drawn, and the map says so.
  Locked rings stop at 1,500 in view.
- Labels go from years to months, days and hours as the view zooms in. Quiet
  stretches stay true to time. Pointing shows the date and the block number.
- The same data gives the same picture. Git lanes are used only once a dot is
  opened.

## 5. Folding and clicking

Zoomed out, dots that are close in time fold into one, by month, week, day or
hour. A folded dot shows its count, dates, blocks and amount, and the lines
between folded dots merge into thicker ones. How many dots are on screen follows
the machine. Folds are worked out as the map loads. Folding by straight chains or by
address group can come later.

Step 3 built the folding by time: one ring per period on one middle line,
its area following its number of transactions, against the busiest period of the
same length in the whole chain, and never under 6 points wide (#90). The period (month, week, day or hour, by UTC) follows the zoom,
pointing at a ring tells its dates, count, blocks and output total (change
included), and a click zooms to it. Single dots show while a day is at least 24
points wide, as many as the card holds and a quarter of the map's memory. A view
with more than the map reads in full, about half as many transactions as a frame
draws coin lines, shows its dots with only the biggest lines. Summing each block's outputs added
about 1% to loading at most (measured). A dot's size follows what its transaction pays: the smallest up to 0.001 BTC,
half a smallest dot more with each ten times the money, and four times the
smallest from 1,000 BTC (#84).

Step 4 built the coin lines. All that one transaction spends of another's coins
is one line, drawn between single dots, very faint when neither end is on
screen. Past 3,000 lines on screen each is that much fainter, and none is left
out (#83). Between rings the
lines merge into one arc for each pair of periods, and coins spent within one
period draw none. At rest each ring shows only its biggest link to a later
period, and a ring pointed at shows all of its links. Pointing at a dot lights
the ways its coins came and went, as far as the scope and one step beyond it,
and a clicked dot is followed through the whole chain: among dots its path is
the map's own lines, all bright, and over rings it has beads and arcs of its own
(#87). Both stop at
500 transactions, and a followed path says how many at least are left out. A thicker line or arc is more money. Coinbases and unspent coins are marked in the money
tree of step 5, not on the map.

So that no height is a limit, the map keeps for the whole chain only each
block's time and size and the totals of each period. Dots and coins are held for
one scope at a time: the blocks in view and some around them, read on a thread
beside the window and dropped when the view leaves. Coins spent after the scope
arrive after its dots, and the way of a clicked dot is looked up through the whole chain.
The totals are saved between launches (section 8).

Step 5 built the click. A first click on a dot follows it (on a bar of the
addresses mode, pins it), and lists its addresses (section 6). A second click
opens its branches as a git view in place of the map: the coins it spends go back to
the left, what it pays goes on to the right, with long straight chains folded.
A tree stops at 500 transactions and says how many more at least are left out. The walk
starts from a transaction and is made of the index's own spends, not of
`query::walk`, which starts from an address or a group only.
In the tree, a click on an address of the panel lights its way: the transactions
that pay it or spend what it has, and its coins between them (#82).

## 6. The screen

Plain 2D. Search and the mode switch are on top, the map is in the middle, the
details of the selected dot are on the right, only when something is selected,
and the whole chain is a small timeline at the bottom. The sync status is in
the bottom bar. The map opens on the whole chain, zoomed out.

The warp mode (#89) draws the chain in chain order, at its own time: at opening
once the chain is read and after 5 minutes without input from block 0, and from
the warp button from the left edge of the view. Every transaction has its dot,
in day columns with 2 to 14 days in view: a warp never turns into rings or
waits for the index. Where even 2 days hold more than 5,000 transactions the
sizes and the biggest coin lines of each block are read, block by block: as many
lines as frames stay quick with, and the map says how many of all. A stopped or
ended warp keeps its view and dots until zoomed, and until then or a move the
warp button goes on from there. A warp that started after the 5 quiet minutes
ends at the first touch of the mouse or a key, which does nothing else, and the
window is as it was left.

The settings panel (#93) switches coin lines, dots, dot sizes by amount, the
warp at opening and the warp after some minutes without input. A change acts at
once, also in a warp, and moves no view. Lines off also hides the arcs between
rings, except those of the ring pointed at. A followed path shows with lines or
dots off, and a hidden dot can still be pointed at and clicked. The switches
are kept in a file of the window's own, `window.toml`, beside the config file,
which the panel does not write.

A line above the timeline says when the machine is below the minimum: less than
16 GB entered, an integrated or software graphics card, or, told on Linux only,
an index on a turning disk. Nothing is refused.

Approved on 2026-12-29, after trying steps 3 and 4, and built:

- The zoom levels stay month, week, day and hour.
- Every coin line is drawn, also for a transaction with very many coins.
- Coins that only pass through the view, with neither end on screen, are drawn
  very faint, from the loaded blocks. Those with an end on screen are brighter,
  and a lit or pinned way is white.
- The top left says where the view is, such as "All > 2012 > Jul > 5 Jul", a
  click on a part goes there, and Esc goes one step out once any pin is let go.

Approved the same day, addresses, built in this order:

- A pinned dot lists its addresses and amounts in the details. A row lights the
  lines to the dots its coins came from or went to, and a click on it searches
  the address.
- A search takes an address or its id, and marks its transactions on the map and
  the timeline.
- The addresses mode, with one stream for each address, thicker when it holds
  more.

A pinned dot also shows its transaction id, read the same way from its block,
and the total it pays, `OP_RETURN` excluded.

The index has only the hash of each script, so a written address is read from
the block that first paid it, fetched from a public peer of the DNS seeds and
checked against the index, on a thread of its own and on mainnet only. The peer
learns which blocks are looked at. Until then the id is shown,
and why. The block of the pinned transaction gives every address it pays at
once. The index does not change.

## 7. Reading the index

The map reads through the same read-only `engine::Reader` as `satoscope query`
(`docs/engine-file-formats.md`, section 6.1). It works while a sync writes, and
takes in new saves. Neither one waits for the other.

It needs no schema change and no new sync. The `Reader` got three additions for
it: `links_block`, all the links of a block, and `newer` with `read_filters`, so
that a newer save is read in the background while the map still answers from the
one it has. Where the two do not fit in the window's memory together, new blocks
are not shown and the window says so, until there is room or it is restarted.

The totals of the periods are built block by block, only adding, so that a saved
map only has to add the newer blocks. The one thing the window writes in the
folder is its own file `map` (section 8).

## 8. The steps

| Step | What can be opened at the end | Issues |
|---|---|---|
| 1 | The window with every transaction as a dot, a time axis, zoom and a timeline | #38, #39, #40 |
| 2 | The sync inside the window, with its status | #76 |
| 3 | Dots folded by time | #73 |
| 4 | Coin lines | #74 |
| 5 | A click opens a dot's branches, with search and details | #50 |
| 6 | Addresses mode and the switch | #75 |
| 7 | Size and colour of dots | #41 |
| 8 | A saved copy of the prepared map, for a quick reopen | #42 |

Step 8 was built right after step 4, because a map of any height needs it. The
file `map` in the index folder holds what the map keeps of the whole chain: each
block's time and size, and the totals and arcs of the periods, but no dots or
coins. It leaves out the newest 100 blocks, since a reorg can change them, and
names the last block it holds and that block's hash. It can always be rebuilt
from the index, and is not used when its version, checksum or block hash does
not match.

## 9. Decided while building

Built as proposed, and decided on 2026-12-31. M6 changes the look of the rings
(#90) and the size of the transaction dots (#84), as their issues say.

- the sync runs in the same process as the window,
- under the window the sync saves on a full batch, as `satoscope sync` does,
  and also once 5 seconds have passed since the last save,
- beside a sync the window takes a quarter of the memory entered, and all of it
  with no sync, a sixteenth of its share for the written addresses and an eighth for the blocks it has read, kept to be read
  again,
- the zoom levels at which the rings change,
- the spans at which the time axes of the dots change (2 days and 3 hours),
- green for newly mined coins, and in the addresses mode a dot by each name
  sized by its transaction count,
- a money tree opens on the second click on a dot or bar, folds straight chains
  from 4 transactions, and stops at 500 transactions,
- the rows of the addresses mode: the searched address, then those of the pinned
  transaction, then those that moved most in view, all of them, and only the
  first two kinds when zoomed out to rings,
- one arc per ring at rest, and the 500 transactions a lit way goes through,
- a scope as big as the machine allows (a quarter of the map's memory holds two,
  and it has no more coins than a frame draws lines of), with as many blocks
  again on each side of the view as fit in that,
- leaving out the oldest arcs of hours and days when they do not fit in memory,
- writing the saved copy again once it can hold 1,000 blocks more, or a tenth
  more.

The cost of saving every 5 seconds was measured once each way, on made-up
chains with the fake peer, on a shared machine:

| Chain | Sets the pace | Without | With |
|---|---|---|---|
| 20,000 blocks, 120,000 transactions | the peer | 132 s, 52 MB folder | 129 s, 57 MB |
| 3,000 blocks, 302,000 transactions | the peer | 69 s | 70 s |
| 4,000 blocks, 2 million transactions | the processor | 238 s, 10 saves, 776 MB | 258 s, 51 saves, 790 MB |

So it costs about 8% where the processor sets the pace, and nothing seen where
the peer does. No pauses were seen.

Decided on 2026-12-31: what is drawn gets no fixed limits. It follows the memory
entered and the graphics card. Built for the dots, what is read in full and the
coin lines. A warp still counts a view past 5,000 transactions in 2 days as
busy.

Sizing the dots of the addresses mode by link count, with its switch, was
dropped (2026-12-30).
