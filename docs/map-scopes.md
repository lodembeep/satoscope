# The map's scopes

A scope is one way the map shows the chain. The zoom picks it, and the lock
scale button holds it while you zoom. This page lists each one as built, and is
kept up to date when a scope changes.

Where a zoom is given in time, it is for a map 1,200 points wide.

## Rings

Shown when a day is narrower than 24 points (past about 7 weeks in view), or the
view holds more dots than your machine can show, which is rare. A ring stands for
the shortest period that is at least 24 points wide.

| Ring | In view, about |
|---|---|
| month | more than a year (the map opens here, on the whole chain) |
| week | 7 weeks to a year |
| day | 2 days to 7 weeks, only when the dots are too many |
| hour | less than 2 days, only when the dots are too many |

- **Across:** time. All rings stand on one middle line, so up means nothing.
- **A ring:** one period. Its area follows its number of transactions, against
  the busiest period of the same length. Pointing tells its dates, count, blocks
  and output total.
- **An arc:** coins made in one period and spent in a later one. At rest each
  ring shows its biggest, a ring pointed at shows all of its own.
- **Good for:** the whole history at once, quiet and busy periods, where money
  moved on to.
- **Not drawn:** single transactions, and coins spent within one period. If the
  arcs of days and hours do not fit in memory, the oldest are left out and the
  map says so.

## Dots

Shown when a day is at least 24 points wide and your machine can show as many
dots as are in view. In all three, a dot is a transaction and a line is a coin, from the
transaction that made it to the one that spends it. A dot is bigger the more its
transaction pays, newly mined coins are green, and a line is thicker for more
money. Past 3,000 lines on screen each is fainter, and a line with both ends off
screen is very faint. Unspent coins are not marked.

### Day columns

- **When:** 2 days or more in view.
- **Across:** the day. Within its column a dot's place is its place in the
  block.
- **Up:** the time of day.
- **Good for:** days side by side, so what happens at the same hour lines up.
  Dense coin lines make vortexes here and in the hour columns.
- **Note:** within a column a line can run a little to the left.

### Hour columns

- **When:** 3 hours to 2 days.
- **Across:** the hour, then the place in the block.
- **Up:** the minute.
- **Good for:** the blocks of a day one by one, and what was spent within the
  hour.

### Block columns

- **When:** less than 3 hours.
- **Across:** the block, at its own time.
- **Up:** the place in the block, the first one lowest.
- **Good for:** single blocks, and coins spent a few blocks later.

## Busy views and the barcode

A view of dots with more transactions than the map reads in full. That is about
half as many as the coin lines a frame draws (50,000 at first, fewer with little
memory), and 5,000 in 2 days for a warp and the picture it leaves. Dots show
first. Then, block by block, their sizes and the biggest
coin lines of each block arrive.

- **Across and up:** as above. In day columns each block is one row of dots, so
  with few lines a day reads like a barcode: a full row is a full block, a
  dotted one a nearly empty block, a gap a stretch with no block. Coin lines
  and dot sizes switched off in the settings leave the barcode alone. In the
  early years, with few transactions in a block, the picture reads more like a
  QR code.
- **A dot and a line:** as above.
- **Good for:** when blocks came and how full they were, day against day.
- **Not drawn:** the smaller coin lines. As many are drawn as frames stay quick
  with, and the map says how many of all.

While any view is still being read, its transactions show as bare dots.

## Lines only

The settings can hide the dots, or the coin lines and with them the ring arcs,
except those of a ring pointed at. With dots hidden the lines stand alone, and
a dot can still be pointed at and clicked where it would be.

## Over any scope

- **A followed transaction:** click a dot. Where its coins came from and went
  stays drawn over the map, through 500 transactions at most. Among dots it is
  the map's own lines, bright. Over rings it is a bead with a count for each
  period, and arcs to later ones.
- **A search:** the address's transactions are marked in gold, on the map and on
  the timeline.
- **Warp:** the map draws itself in chain order, in day columns with 2 to 14
  days in view. It never turns into rings.

## Other views

- **Addresses:** a row for each address in view, thicker the more it holds. A
  bar is a transaction that joins rows. Across is time. Good for one address
  over time and money that comes back to it. Zoomed out as far as rings, only
  the rows of the searched address and of the pinned transaction show.
- **Money tree:** the second click on a followed dot. Where its money came from
  on the left, where it went on the right, a step for each transaction, not to
  scale in time. Good for tracing one payment with its amounts and waits. It
  stops at 500 transactions.
- **Timeline:** the whole chain, small, at the bottom. Click or drag it to go
  there.

## New finds

Add here what a scope turns out to show: the date, the scope, and what was seen.
