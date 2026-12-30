# The storage engine: file formats and rules (issue #59)

Status: the storage engine is on `main` since pull request #61. This document
describes its code, and was written while the engine was built on a branch of
its own, first up to commit `d90bb1b` (crates `sorted`, `logs`, `coins` and
the part of `engine` that is committed). The formats were read at `bef70d2`
and the changes up to `0c86a5c` were read after that. After it, only the files
of the grouping of addresses (section 4.1, with `days`), the engine's reader
(section 6.1), the pauses of the join and `start_save` (section 5.1) and the
few lines of the join that these touch were read. Since then, the commits
`bee7528` (what a reader's memory counts, section 6.1) and, in
`crates/ingest`, `fe08b70`, `8666a30`, `481c6ba`, `17b18f3` and `ac67833` (the
sync into the engine, section 9.1) were read. After those, `1952e91` (the mark
of the engine's folder, section 1, reviewed and approved), `ae6e589` (buckets
read in passes, section 6.1) and `ac8cbc4` and `e80e18f` (the CoinJoin limit
in the list, which is format 2, and what `prepare_grouping` answers, sections
2.1, 4.1 and 9.1) were read. Last came `5a5609a` (the queue of closed days,
section 9) and `d8cbbb0` (the links of a bucket read in passes, and the frames
of a day's links, sections 2.6 and 6.1). `ac8cbc4` and its fix `e80e18f` are
reviewed and approved. `ae6e589`, `5a5609a`, `d8cbbb0` and the later commits
up to `d66b5b2` (the disk and RAM fixes of section 5.1 and 9) are reviewed and
approved too. Last, the commit "the index keeps where each spent coin was made and who
spent it" (2026-12-29: `sources.log`, the spends table, list format 3 and
the wider coin) was read for what it changes here. Commits that this document
does not name were not read for it.
Where this document and the code differ, the code wins, and the document is
wrong. The joining layer (`crates/engine`) is described in section 9.

The examples are worked out from the code by hand (a script that follows the
encoders). Tests write them with the real code and compare them with bytes
copied from this document (`crates/logs/src/tests.rs`, from the comment "The
tests below write the examples", and `crates/sorted/tests/format_examples.rs`,
commits `743e4fd` and `e706e8c`). They compare the code with the document, so
a change of the document alone goes unnoticed: change an example here, and the
test has to change with it. A review also reports that the examples up to
`5321b7e` matched the code byte for byte (a reported result, not reproduced
here). Which tests pass was not checked for this document.

All numbers in files are big-endian, except where a section says
"variable-length integer". Every checksum is CRC32C (Castagnoli, the
function `codec::checksum::crc32c`, whose check value for `123456789` is
`e3069283`; since commit `69fad9b` it takes 8 bytes a step, with the same
results). A sum is stored as 4 bytes, big-endian.

## 1. What is in the folder

The folder holds the logs, which say what is valid, and the tables:

```text
<folder>/
  satoscope-engine      the mark of a folder the engine made (below)
  list                  what is valid. Replaced by a rename: the one commit point
  list.tmp              the next list, only while it is being written
  lock                  held by the one writer
  map                   the map's copy of the chain's totals, not the engine's:
                        written by satoscope-ui (docs/Phase 4.md, section 8)
  map.new.<process>     the next copy, only while it is being written
  blocks.log            76 bytes per block, at height * 76
  links.log             one frame per block, back to back
  sources.log           the same, with the coins each transaction spends
  days.log              frames of the finished days, back to back (a day has several)
  addrs/<n>.log         script hashes, 32 bytes per address, in segments
  coins/<n>.log         one frame per block of coins created and spent, in segments
  clusters/<n>/roots    the group of each address, one grouping (section 4.1)
  clusters/<n>/members  the addresses of each group of two or more
  clusters/<n>/days     what each group of two or more did each day
  tables/history/       sorted files of `threads` (kind History)
  tables/addresses/     sorted files of `addr_dict` (kind Fixed<32,4>)
  tables/coins/         sorted files of the unspent coins (Fixed<36,20>)
  tables/balances/      sorted files of the balances (Fixed<4,8>)
  tables/spends/        sorted files of the spent coins (Fixed<16,8>)
```

**The mark.** A new folder gets the file `satoscope-engine` before anything
else is made in it. It holds the 24 bytes of `satoscope engine folder` and a
line feed, and is synced, and so is the folder (`crates/engine/src/folder.rs`,
`1952e91`). `Engine::open` takes a folder only if it is not there, is empty,
holds this mark, or has a list that reads as the logs' (a folder from before
the mark). Anything else is refused as `Error::NotEngineFolder` before a file
in it is made, changed or deleted, so that a wrong path typed in touches no
data. A run that stopped while it wrote the mark, with nothing else in the
folder, writes it again.

`tables/coins/` and `tables/balances/` belong to the `coins` crate. The
five table folders are under `tables/`, and the engine passes that folder to
each part.

Names of segment files: `addrs/` and `coins/` hold files named
`<offset / unit>` as 20 decimal digits plus `.log`. The unit is 32 for
`addrs` (the name is the `addr_id` of the first address in the file) and 1
for `coins` (the name is the byte offset of its start). A new segment starts
once the last one has reached 256 MiB (`SEGMENT_BYTES`). A write goes whole
into one file, so a segment can be a little larger.
`addrs/00000000000000000000.log` is the first. The offsets in the logs are
those of the whole log, not of the file.

Names of sorted files: `<file number as 16 hex digits>.sorted`, and the same
with `.tmp` while it is being written. The numbers only grow and are never
reused, also not those of files that were deleted.

Each table is a folder of its own, with one `sorted::Store` writing it.

## 2. The logs

### 2.1 The list

The list is the one file whose replacement commits a save or a reorg. It is
written beside the old one as `list.tmp`, synced, renamed over `list`, and
the folder is synced.

```text
offset  bytes  what
0       8      magic "SATOLIST"
8       4      format, 3
12      8      cuts: how many times the logs were cut by a reorg
20      4      blocks: the number of blocks
24      8      links_len: bytes of links.log
32      8      coins_start: where the coin log starts (before it is deleted)
40      8      coins_len: bytes of the coin log, deleted ones included
48      4      addrs_start: the first addr_id the address log still holds
52      4      addresses: the number of addresses, which is the next addr_id
56      8      days_len: bytes of days.log
64      8      sources_len: bytes of sources.log
72      4      number of sections
76      ...    the sections
end-4   4      CRC32C of everything before it
```

A section, one per part of the engine (1 is the history, 2 the addresses,
3 the coins and balances, 4 the grouping of the addresses, only once one was
made, 5 the spends):

```text
1   part number (1 history, 2 addresses, 3 coins and balances, 4 grouping,
    5 spends)
4   replay_from: the first block the part has not stored in its files
1   0 if keep_id is none, 1 if it has one
4   keep_id (0 when none): the first addr_id the part has not stored itself
4   length of the part's own bytes
..  the part's own bytes (for a sorted table: its section, see 3.2)
```

The first 20 bytes (magic, format and the cut counter) are what a reader
looks at after each read to see whether the logs were cut.

Example: logs of 8 blocks, cut once, with one section for the history table
(its bytes are the example of 3.2):

```text
0000  53 41 54 4f 4c 49 53 54  00 00 00 03  00 00 00 00 00 00 00 01
0014  00 00 00 08                                   8 blocks
0018  00 00 00 00 00 00 00 3e                       links_len 62
0020  00 00 00 00 00 00 00 00                       coins_start 0
0028  00 00 00 00 00 00 00 3c                       coins_len 60
0030  00 00 00 00  00 00 00 01                      addrs_start 0, 1 address
0038  00 00 00 00 00 00 00 3c                       days_len 60
0040  00 00 00 00 00 00 00 3d                       sources_len 61
0048  00 00 00 01                                   1 section
004c  01  00 00 00 03  00  00 00 00 00  00 00 00 35   part 1, replay_from 3, no keep_id, 53 bytes
005a  (the 53 bytes)
008f  d9 a3 15 73                                   checksum
```

The list of empty logs, made by `Logs::create`, is 80 bytes: the magic, format
3, and zeros up to the section count, then the checksum `db b8 d1 d0`.

The format was 1 until 2026-12-23 (`ac8cbc4`): the section of part 4 grew by
the CoinJoin limit (section 4.1), so a list of format 1 is refused by its
format, as "a list of another format", and nothing is changed. There is no
migration (section 7, rule 10).

The format was 2 until 2026-12-29: `sources_len` came with `sources.log`,
and a list of format 2 is refused the same way.

### 2.2 blocks.log

One record of 76 bytes per block, at offset `height * 76`.

```text
0   32  block hash, raw
32  4   header time (unix seconds)
36  4   bits
40  4   first_addr_id: the next addr_id when the block starts
44  8   links_offset: where the block's frame starts in links.log
52  8   coins_offset: where the block's frame starts in the coin log
60  4   addr_checksum: CRC32C of height (4 bytes) then the hashes of the
        addresses first seen in the block
64  8   sources_offset: where the block's frame starts in sources.log
72  4   CRC32C of height (4 bytes) then bytes 0 to 71
```

The end of a block's frame, in each of the three logs that have one per
block, is the start of the next block's, or the end of the log from the list
for the last block. The checksum is seeded with the
height, so a record read from the wrong place does not pass.

Example, block 7 (hash all `11`, time 1,700,000,000, bits `1d00ffff`, first
address 5, links at 1200, coins at 3000, address checksum `aabbccdd`,
sources at 900):

```text
11 x32  | 65 53 f1 00 | 1d 00 ff ff | 00 00 00 05 | 00 00 00 00 00 00 04 b0
        | 00 00 00 00 00 00 0b b8 | aa bb cc dd | 00 00 00 00 00 00 03 84
        | 57 11 20 d3
```

### 2.3 links.log

One frame per block, with one row per transaction (`LinksValue`: the
addresses on each side with their amounts, no `OP_RETURN` outputs). The rows
are in chunks of 64, so a read of one transaction reads one chunk.

```text
frame   = header, chunk, chunk, ...
header  = rows u32, then for each chunk the offset where it ends (u32, from
          the start of the frame), then CRC32C of height and all of that
chunk  = rows, then CRC32C of height, chunk index (u32) and the rows
row    = length (variable-length integer), then the LinksValue bytes
```

A `LinksValue` is: number of inputs `u32`, then each input entry, then each
output entry, where an entry is `addr_id u32` and `amount u64` (12 bytes).
The number of outputs is what is left. The header is `4 + 4 * chunks + 4`
bytes. The variable-length integer here is 7 bits a byte, low bits first,
the high bit set on every byte but the last, and at most 5 bytes.

Example, block 7 with two transactions, a coinbase that pays address 1 with
50 and a transaction that spends 20 of address 1 and pays address 2 with 15:

```text
00 00 00 02                     2 rows
00 00 00 3e                     the only chunk ends at 62
00 b9 52 89                     header checksum
10  00 00 00 00  00 00 00 01 00 00 00 00 00 00 00 32          row 0, 16 bytes
1c  00 00 00 01  00 00 00 01 00 00 00 00 00 00 00 14
                 00 00 00 02 00 00 00 00 00 00 00 0f          row 1, 28 bytes
f8 37 6f ed                     chunk checksum
```

**sources.log** holds, framed in the same way, one row for each transaction
with the coins it spends, in `vin` order. The header, the chunks of 64 rows,
the row lengths and the checksums are those of `links.log`. A row is one
entry of 20 bytes for each coin, with no count, since the length of the row
gives it:

```text
0   4   maker height: the block of the transaction that made the coin
4   4   maker tx_index
8   4   addr_id
12  8   amount, in satoshis
```

A coinbase has an empty row, also a repeated one, whose `links` row lists the
coin it replaces.

### 2.4 The coin log (coins/)

One frame per block: the coins the block created and the coins it spent, so
that a reorg can undo it and a part can replay the coins it has not saved.

```text
created u32, spent u32, then each created coin, then each spent coin, then
CRC32C of height and all of that
coin = key 36 bytes (txid 32, vout u32) and value 20 bytes (addr_id u32,
       amount u64, maker height u32, maker tx_index u32)
```

Example, block 7 creates one coin (txid all `aa`, vout 0) of 50 for address 1
and spends none: 68 bytes, `00 00 00 01 | 00 00 00 00 | aa x32 | 00 00 00 00 |
00 00 00 01 | 00 00 00 00 00 00 00 32 | 00 00 00 03 | 00 00 00 02 |
7a 1f 7e ab`. The maker written here, block 3, transaction 2, is the value of
the test: the sync would name block 7 and the transaction that made it.

The start of the log moves up as the parts no longer need old frames (see
section 7). A frame before `coins_start` is gone, and reading it gives
`NotKept`.

### 2.5 The address log (addrs/)

The script hash (32 bytes) of each address, at `addr_id * 32`, so the hash
of address `n` is at offset `32 n`. The addresses first seen in a block are
a run of hashes, in id order, starting at the block's `first_addr_id`. They
are under the `addr_checksum` of the block's record. The start of the log
moves up like that of the coin log, and an id below `addrs_start` has no
hash any more (`NotKept`).

### 2.6 days.log

One day is a run of frames, back to back, all with the same `day`. The
writer at `6120ff9` writes them in this order: any number of frames of links
(kind 3, and kind 4 once if the day has any), then one frame of counts
(kind 1), then one frame of miners (kind 2), which ends the day.

```text
header  day u32, last_height u32, kind u8, last u8, body length u32, CRC32C of those 14 bytes
body    the rows, then CRC32C of day (4 bytes), kind (1 byte) and the rows
```

The header is 14 bytes and its checksum 4, so 18 bytes in all
(`DAY_HEADER_LEN`), and a body of `n` bytes takes `n + 4`.

| `kind` | Name | Rows |
|---|---|---|
| 1 | counts | 12 bytes a row: `addr_id u32`, `as_input u32`, `as_output u32` |
| 2 | miners | 4 bytes a row: an `addr_id` |
| 3 | `Edges` | 12 bytes a row: `from u32`, `to u32`, `count u32` |
| 4 | `Big` | 8 bytes a row: `height u32`, `tx_index u32` |

`last` is 1 on the frame that ends the day: the miners frame. A frame of
another day before the `last` one is damage ("a day without its last
frame"). The `last_height` is the last block of the day, the same in every
frame of it. The rows of counts and the miners are sorted by `addr_id`, each
once.

- **Links (kinds 3 and 4, issue #25).** The links between addresses of a day
  come in any number of frames, so that none has to be held whole: the writer
  fills a slice of input addresses at a time, each within its share of the RAM
  limit (`Shares::day_slice`, at least 20 MB, `DAY_SLICE_MIN`, which is more
  than `MAX_EDGE_PAIRS` links at the 96 bytes a link that the code assumes),
  and writes a slice that has more than 65,536 links as frames of at most that
  many (`EDGE_FRAME_LINKS`, `d8cbbb0`, reviewed and approved), so that a reader takes
  little to read one. A frame written before that, with more links, is read
  the same, and the format number is not changed. Each `Edges` row is a link
  from an input address to an output address of a transaction, counted once
  per transaction (an address to itself is no link), with the number of the
  day's transactions that made it (a count, no amounts). The rows are sorted
  by (`from`, `to`), and each frame goes on where the one before stopped, so
  across the frames of a day `from` only grows (it does not fall). Until
  `d8cbbb0` one input address was never split between two frames. Now it may
  be, when a slice is cut into frames, though a pair (`from`, `to`) is still
  in one frame of a slice only. A reader adds up a pair that it finds in more
  than one frame all the same. A transaction with more than `MAX_EDGE_PAIRS`
  (10,000) links has no `Edges` rows: it is a row of `Big`, and its links are
  worked out from its row in `links.log` when asked. `Big` has no frame if the
  day has no such transaction, and when it has, it follows the first `Edges`
  frame, in chain order.
- **Reading.** `Snapshot::day(day)` and `days(range)` give the counts and the
  miners, and skip the frames of links. `Snapshot::day_links(day)` gives the
  frames of links a part at a time, and each part is an error if it cannot
  be read.
- **Unknown kinds.** A program that does not know a kind refuses the frame
  as damaged. A frame of counts or miners is refused where links are read.

Example, day 20000, last block 700. Address 1 is an output once and a
miner. The links are one from address 1 to address 2 made by 3 transactions,
one from 2 to 5 made by 1 transaction, and transaction 4 of block 650 is a big one:

```text
edges  00 00 4e 20 | 00 00 02 bc | 03 | 00 | 00 00 00 18 | 03 4b e3 e7
       00 00 00 01  00 00 00 02  00 00 00 03
       00 00 00 02  00 00 00 05  00 00 00 01 | 49 94 41 dc
big    00 00 4e 20 | 00 00 02 bc | 04 | 00 | 00 00 00 08 | 95 5c d8 25
       00 00 02 8a  00 00 00 04 | 19 62 c6 5b
counts 00 00 4e 20 | 00 00 02 bc | 01 | 00 | 00 00 00 0c | 0f 03 13 54
       00 00 00 01  00 00 00 00  00 00 00 01 | b9 45 d9 a8
miners 00 00 4e 20 | 00 00 02 bc | 02 | 01 | 00 00 00 04 | 89 77 ef ed
       00 00 00 01 | fd 24 44 1d
```

The frames are 46, 30, 34 and 26 bytes, 136 in all. (In a real day the
`Big` frame would come after the first `Edges` frame; here there is only one
of each.)

A day is only written once it is out of reach of a reorg: its last block
plus 101 must be below the number of blocks. The day and the last block
must be higher than those of the day before. The writer finds the days by
reading the whole log when it opens, and the last one whole.

**What counts is `days_len` in the list.** A day is there only once it is
finished and `days_len` is past it. A day is written by a thread of its own
(`Logs::start_day`, which gives a `DayWriter`, then its frames, then
`Logs::finish_day`), from memory, at the end of the log: it writes past
`days_len`, where nothing reads, while blocks go on being appended and saved.
So bytes may be in `days.log` past the length that the list names, and they
do not count:

- a day that is still being written;
- a day that was written and not yet finished or not yet in a save;
- the bytes of a day that was dropped or failed. The next day is written over
  them, from `days_len`.

Only one day is written at a time (`start_day` refuses another). A save
names only finished days: `Logs::start_commit` freezes `days_len` as it is
then, and `Commit::run` syncs `days.log` before the list that names those
days is renamed (section 5.1). A day that was still being written at that
moment goes in the next save. At the next open the log is cut at the
`days_len` of the list, and the day that was not in it is counted again from
the logs (section 9). A reorg does not cut `days.log` (section 5.2).

## 3. The sorted files

A table is rows of a key and a value, written in sorted files that never
change. There are two kinds of table: `History` (`threads`) and
`Fixed<K, V>` (`addr_dict` is `Fixed<32, 4>`, the coins `Fixed<36, 20>`,
the balances `Fixed<4, 8>`, the spends `Fixed<16, 8>`).

### 3.1 A file

```text
header   16: "SATOSORT", version u32 (1), table kind u32
blocks   each: the rows, then CRC32C of the rows
filter   only in tables with one (3.5): its bytes, then CRC32C of them
index    per block: its first key and its offset (u64); then the file's last key
footer   rows u64, filter offset u64, index offset u64, checksum u32, "SATOSORT"
```

The checksum in the footer is the CRC32C of the header, the index and the
three numbers before it, so every byte of a file is under a checksum or is a
magic number. A file with no filter has the filter offset equal to the index
offset. `History` files written before their filter (3.5) are such files.
The table kind is 1 for `History`, and `K << 16 | V` for `Fixed`
(`0x00200004` for `addr_dict`, `0x00240014` for coins, `0x00040008` for
balances, `0x00100008` for spends). A block ends once it holds 16 KiB (`block_bytes`), and a file
once it would pass 256 MiB (`file_bytes`, with 512 bytes kept for what
follows the last block). A key is `KEY_LEN` bytes in the index: 12 for
`History`, `K` for `Fixed`.

A file is written under the name with `.tmp`, synced, and renamed once its
final name is known to be free. It is never changed after that.

Example, without a filter: a `History` file with three rows,
(address 1, height 5, tx 0, balance 100),
(1, 9, 2, 40), (4, 7, 0, 7). 101 bytes:

```text
0000  53 41 54 4f 53 4f 52 54 00 00 00 01 00 00 00 01
0010  01 02 05 00 64 04 02 28 03 01 07 00 07 eb bb e3
0020  67 00 00 00 01 00 00 00 05 00 00 00 00 00 00 00
0030  00 00 00 00 10 00 00 00 04 00 00 00 07 00 00 00
0040  00 00 00 00 00 00 00 00 03 00 00 00 00 00 00 00
0050  21 00 00 00 00 00 00 00 21 2c 6f 7a c2 53 41 54
0060  4f 53 4f 52 54
```

Read as:

```text
0..15    header: "SATOSORT", version 1, kind 1 (History)
16..28   the block, 13 bytes
29..32   its checksum eb bb e3 67
33..44   index: first key (address 1, height 5, tx 0)
45..52   index: its offset, 16
53..64   the file's last key (address 4, height 7, tx 0)
65..72   footer: 3 rows
73..80   footer: filter offset, 33 (no filter, so the same as the index offset)
81..88   footer: index offset, 33
89..92   footer checksum 2c 6f 7a c2
93..100  "SATOSORT"
```

The block of a `History` file is described in 3.4.

### 3.2 The section of a table

What the list keeps for a table (the part's own bytes): which files are
valid.

```text
version u8 (1), shift u32, next file number u64, slices u32
per slice:  slice number u32, runs u32
per run:    level u32, files u32
per file:   number u64, bytes u64, checksum u32 (the footer's)
```

The runs of a slice are oldest first. A table is opened from its section,
and a file that is in the folder and not in the section is not part of the
table. A file's length and footer checksum are checked against the section
when it is opened.

Example, the section of a table with the file above as its only file (53
bytes, `shift` 25, file number 0):

```text
01 | 00 00 00 19 | 00 00 00 00 00 00 00 01 | 00 00 00 01
| 00 00 00 00 | 00 00 00 01 | 00 00 00 00 | 00 00 00 01
| 00 00 00 00 00 00 00 00 | 00 00 00 00 00 00 00 65 | 2c 6f 7a c2
```

### 3.3 Slices, runs and merges

The key space is cut into fixed slices: a key's slice is its first four
bytes (big-endian) shifted right by `shift`. For keys that start with an
`addr_id` (`History`, balances) the shift is 25, so a slice is 2^25 ids. For
keys that start with a hash (`addr_dict`, coins) it is 28, so there are 16
slices, by the first four bits.

A flush makes, in each slice it has rows for, a run: one or more files with
key ranges that do not overlap, at level 0. A read of a key looks at the
runs of its slice, newest first, and the first row it finds is the one that
counts. `FAN_IN` (4) adjacent runs of one level, the oldest first, merge
into one run of the next level, in one merge. Levels never grow from older
to newer runs.

The last row of an address in the history (`Snapshot<History>::last`, which
holds its balance) takes the runs newest first and stops at the first run that
has a row of the address, instead of walking all of them (`62181d3`, reviewed
and approved). A run whose file has a filter that does not hold the address
(3.5) is passed over with no block read. That needs the runs written in chain
order: none holds a row of a block before those in the runs written earlier,
except a row stored again. An address whose last row is in the oldest run
costs as much as before unless filters pass over the newer runs. Before the
filters, a review measured 26, 147 and 415 microseconds at 3, 101 and 301
files, not reproduced here.

The value of a `Fixed` table that is all `0xFF` bytes is the delete marker:
a deleted key is a row of that value, and it hides older rows of the key. So
a value of all `0xFF` cannot be stored (the error is `Marker`). A merge keeps
deletes if an older run is below the runs it merges, and drops them if
not. `History` rows are never deleted, and neither are spends: the files get
only spent coins that no reorg can take back.

**The spends table.** Its key is the coin as the index knows it: `addr_id`,
the maker's height and tx_index, and the output position `vout` (16 bytes).
Its value is the height and tx_index of the transaction that spent the coin
(8 bytes). A coin with no row is not spent. The coins one transaction made
for one address follow each other, so they are read as one range.

### 3.4 The blocks of the two kinds

`Fixed<K, V>`: rows of `K + V` bytes, key then value, back to back.

`History`: the rows of an address are one group. A block is groups, and a
group is:

```text
step in addr_id from the group before (0 for the first group of the block),
number of rows, then per row: step in height from the row before (from 0 for
the first), tx_index, balance
```

all as variable-length integers (the same kind as in 2.3, here up to 10
bytes). An address whose rows pass the end of a block starts a new group in
the next block. In the example in 3.1 the block is
`01 02 | 05 00 64 | 04 02 28 | 03 01 | 07 00 07`: address step 1 and 2 rows,
the rows (height 5, tx 0, balance 100) and (height 9, tx 2, balance 40),
address step 3 (so address 4) and 1 row, (height 7, tx 0, balance 7). The
rows of the table are sorted by (`addr_id`, height, `tx_index`), each as
`u32` big-endian in the index.

### 3.5 The filter

A Bloom filter over the entries of one file: what it says is not there is
never in the file.

- In tables made with `hashes()` (`addr_dict` and the coins) an entry is a
  key.
- The spends table has no filter: its keys are asked for by range.
- In the history (`Options::history()`, #63, approved on 2026-12-24) an entry
  is an address: the 4 bytes of its `addr_id`, big-endian, once for each
  distinct address in the file, however many rows it has there. Only
  `Snapshot<History>::last` asks it.

14 bits per entry and 8 probes. The filter is cut in blocks of 64 bytes and
all the bits of an entry are in one block. Its length is the number of entries
times 14 bits, rounded up to whole blocks of 64 bytes, at least one block.
The hash of an entry is built from its bytes by the function `hash` in
`crates/sorted/src/filter.rs`, 8 bytes at a time, and files depend on it, so
it never changes. A filter is loaded into memory or dropped according to
the table's share of RAM, and a file with no filter loaded is read as if the
entry may be there. Saves and merges write the filter of each file they make.
The history's share of the entered RAM limit is its minimum and a part of what
the tables get for filters, weighed by the number of addresses, as the address
table is.

The file version stays 1. A `History` file without a filter reads as before,
and a merge gives its output one. A program from before the filter reads a
file that has one and never asks it.

## 4. The coins and the balances

The `coins` crate holds two sorted tables over the blocks that no reorg can
remove: the coins (`Fixed<36, 20>`: txid and output number to address,
amount and maker) and the balances (`Fixed<4, 8>`: `addr_id` to balance). A spent coin
is a delete of its key. A balance of zero is a delete too, so that an older
balance cannot come back. The balance of an address is always the sum of its
unspent coins, and `CoinStore` can check that. Only blocks out of reach of a
reorg are applied, so nothing is ever undone in these files.

The two tables are saved together and their sections are kept together, as
one run of bytes: the length of the coins section as `u32`, the coins
section, then the balances section. The part's `replay_from` is the first
block they do not hold. If one table was written and the other not, there is
no section to commit: the save is repeated, which is safe, since the newest
row of a key wins.

`CoinStore::open` deletes files a crash left, so only the writer may call
it. A reader opens each table with `sorted::Snapshot::open` and the section.

### 4.1 The groupings of addresses (`clusters/<n>/`)

A grouping says which addresses were spent together (#27): the input addresses
of a transaction are joined, except those of a coinbase (`tx_index` 0) and
those of a likely CoinJoin (the rule of #28: at least N distinct input
addresses and N outputs of one amount, in `codec::coinjoin`, which `ingest`
uses too). N is a setting (#22, decided on 2026-12-23):
`DEFAULT_COINJOIN_MIN`, 5, unless another is given, and under
`LEAST_COINJOIN_MIN`, 2, it is refused. A group is named by its smallest
`addr_id`. The grouping is made from the blocks that are **saved**, up to the
block 101 below the last saved one (`blocks - 102`), never from blocks only in
memory, so no reorg after a crash can reach it.

A grouping has a number (each rebuild that starts takes the next, which is 1
at first and, after the folder is opened, the listed number plus one) and a folder of its own, `clusters/<number>/` (the number in decimal,
with no zeros), with three files that are written once and never changed
(`File::create_new`, so one that exists is an error):

| File | Entries | Entry | Per page |
|---|---|---|---|
| `roots` | one for each address below `addresses`, by `addr_id` | the group the address is in, u32: itself if it is alone | 1,023 |
| `members` | one for each address of a group of two or more, the smallest included | (group u32, `addr_id` u32), sorted | 511 |
| `days` | one for each group of two or more and each day it was active, up to the covered day | (day u32, group u32, as input u32, as output u32), sorted by day, then group | 255 |

Every entry is big-endian. The entries are in pages: a full page of `roots`
is 1,023 \* 4 + 4 = 4,096 bytes, one of `members` 511 \* 8 + 4 = 4,092, one
of `days` 255 \* 16 + 4 = 4,084, and the last page of a file holds what is left. There is no padding and no
header: page `n` starts at `n` \* 4,096 bytes in `roots`, at `n` \* 4,092
in `members` and at `n` \* 4,084 in `days`, and a file is as long as `file_bytes` says (its entries and one
checksum for each page). A page ends with a checksum: the CRC32C of the
grouping's number (u64), a tag for the file (one byte: 1 `roots`, 2
`members`, 3 `days`), the page number (u64) and the page's entries, in that order, so
that no page can be taken for another file's, another page, or another
grouping's. An address from `addresses` on, which is newer than the grouping,
is its own group.

Example: grouping 3 of 6 addresses, where addresses 1 and 4 are one group
and 2, 3 and 5 another, and 0 is alone. The checksum is the last 4 bytes of
each file.

```text
roots    00 00 00 00  00 00 00 01  00 00 00 02  00 00 00 02  00 00 00 01
         00 00 00 02 | ed 00 7f 6d                                   28 bytes
members  00 00 00 01 00 00 00 01  00 00 00 01 00 00 00 04
         00 00 00 02 00 00 00 02  00 00 00 02 00 00 00 03
         00 00 00 02 00 00 00 05 | b3 e1 7a 6b                       44 bytes
```

**`days` (#29).** It counts what each group did on each day, so that a bucket
of days can be answered for groups too. A row is the number of transactions of
the day that had an address of the group among their inputs and among their
outputs, each transaction once for each group and side. The inputs of a
coinbase (`tx_index` 0) do not count, and likely CoinJoins do. Only groups
of two or more have rows, and only days up to **the covered day**: the day
before the day of the block after the last one that both the grouping
(`through`) and the day rollups (the mark of the logs) reach, so a day whose
blocks are not all counted is left out. A grouping made when no day has
closed, or with no mark, has an empty file, no page at all, with `covered`
none. A count that does not fit a u32 is `Overflow`. A day is counted by
reading its blocks from the logs. When it has more groups than fit the memory
left (`slice_bytes` over `GROUP_BYTES`, 48 bytes a group), it takes a pass
over its blocks for each such number of groups, the smallest first, and the
file is the same.

Example (computed, not a test's): the same chain, if its three blocks all fell
on day 12 and that day were counted. Group 1 has one transaction with an
address among the inputs and one among the outputs, and so has group 2:

```text
days     00 00 00 0c  00 00 00 01  00 00 00 01  00 00 00 01
         00 00 00 0c  00 00 00 02  00 00 00 01  00 00 00 01
         | 2b b4 75 1a                                              36 bytes
```

The list names the grouping with a section of part 4 (section 2.1), whose
own bytes are 40 (they were 36 until `ac8cbc4`):

```text
8   number
4   through: the last block grouped
4   rule: the version of the likely CoinJoin rule that made it (1, `FILTER_VERSION`)
4   coinjoin_min: the limit N it was made with (`ac8cbc4`)
4   addresses: how many addresses it covers
4   members: how many entries `members` has
4   covered: the last day counted (u32), ffffffff if no day is
8   day_rows: how many entries `days` has (u64)
```

A section of any other size, such as the old 24 bytes, is refused as
`GroupsError::Entry` when the folder is opened, and nothing is deleted: the
check comes before the folders of `clusters/` are looked at. A list with the
36-byte sections is of format 1 and is refused before that (section 2.1).

The section's `replay_from` is the coins' one and there is no `keep_id`: it
needs no log of its own. In the same example, with `through` 700, the rule 1,
a limit of 5, no day counted and a `replay_from` of 5, the whole section as
the list holds it is 54 bytes (the test `format_examples.rs` writes it with
the engine and compares it with these bytes, but for `replay_from`, which the
engine takes from the coins):

```text
04 | 00 00 00 05 | 00 | 00 00 00 00 | 00 00 00 28
00 00 00 00 00 00 00 03  00 00 02 bc  00 00 00 01  00 00 00 05  00 00 00 06
00 00 00 05
ff ff ff ff  00 00 00 00 00 00 00 00
```

The checksum of `days` was worked out with the same script as the other
examples and is not run through the engine, and no test copies it from this
document. That test checks only that `days` is empty for the chain it builds.

**What opening it checks.** `Groups::open(dir, files)` opens the three files and
checks that each is as long as the list says (`file_bytes`: its entries and one
checksum for each page): `Gone` if one is not there, `Damaged` if the length
is wrong. Each page it reads is checked with its checksum, and a page that
does not match is `Damaged`. A question reads only the page it needs:
`group_of(addr_id)` reads one page of `roots`, and `members(group)` finds
the first page whose last pair is not before the group by bisection, and reads
on from there until the group ends. No index is kept in memory.

**Writing it.** The union-find is made from the blocks (one read of each block
up to `through`), then `roots` is written, then `members`, then `days`. The
file is synced every 4,096 pages (about 16 MiB) as it grows, and at its end,
then the folder of the grouping and `clusters/` are synced, and the engine's
folder too, but only when `clusters/` was new. The members are written in
passes, each holding the smallest pairs not written yet (up to the memory
given for it, 16 bytes a pair), so less memory means more passes over `roots`,
and the same files. The days take the same memory as the members, which is
free again by then. The least memory (`ram_needed`) is 4 bytes for each
address, one bit for each address in 8 bytes a word, 5,000,000 for the rows of
one block (3.6 MB was the most measured by the commit's test, not reproduced
here) and 1,000,000 for the smallest slice (the same figure with the `days` as
at `03e3d70`; the days add none). Less is refused (`TooLittle`) before
anything is read or written. The check is made against the sync's address
cache, which is small at a small limit: a review measured that at 1 GB the
grouping is refused past about 3.2 million addresses, with `TooLittle` saying
how many bytes are missing, and that the sync itself goes on (the review's
number, not reproduced here).

**The CoinJoin limit (#22).** `Engine::prepare_grouping(limit)` takes N, and a
limit under 2 is refused with `GroupsError::CoinJoinMinTooSmall` before
anything changes. It answers `Preparation::Prepared(bytes)` (a grouping is
prepared, and the sync's address cache may hold that many bytes from now on),
`UpToDate` (the chain is too short, or what is saved is grouped already at
this limit) or `Busy` (a grouping is under way or waits for a save to name it,
so this limit was not taken: ask again after that save, `e80e18f`).
`Engine::coinjoin_min()` gives the limit of the groups one can read, those the
last save named, or 5 if there are none. `Engine::pending_coinjoin_min()`
gives that of a grouping prepared, under way or waiting for its save, if there
is one. A grouping made with another limit does not count as done: the saved
blocks are grouped again, with no sync, and readers see the old groups until a
save names the new ones. A rebuild that stops before a save names it changes
nothing: the old limit and groups stay, also after the folder is opened again.
Asking again with another limit while a rebuild is prepared and not started
changes its limit. The test `another_limit_groups_the_same_blocks_again`
(`crates/engine/src/grouping.rs`) groups at 5, at 3 and at 5 again, and asks
for 5 during the regroup at 3. It was not run for this document.

**The switch.** A grouping is rebuilt on a thread of its own, and is not
named until a save does it:

1. The engine builds grouping `n` in `clusters/n/`. It does so when the saved
   blocks reach further than the listed grouping (`through`), when the rule
   or the CoinJoin limit changed, or when more days have been written since
   (`covered`). It is in no list, so for
   anyone reading it does not exist.
2. The next save that begins after it is done puts a section of part 4 in the
   sections it gives (`Commit::run`), and every later save does too, with the
   same bytes, until another grouping replaces it (rule 5 of section 7). Before
   it names one, the save opens its files: if they are not there, it names
   nothing new, the one before stays, and the error is told.
3. The list is renamed. **This is the commit point.**
4. After the tables deleted what was replaced, the save deletes the folder of
   the grouping the list named before. Its number is not always `n - 1`: a
   rebuild that was stopped or failed has used up a number. A reader that has
   its files open goes on reading them (section 6.1).

*A crash before the rename:* the list names the grouping before, or none, and
`clusters/n/` is a folder the list does not name. *A crash after the rename
and before the deletion:* the list names `n` and the folder of the one
before is such a folder. *A crash while the files are written:* a folder with files that are
short or missing, not named either. When the folder is opened, every folder
of `clusters/` that the list does not name is deleted, so the numbers of
deleted ones may be given again. A rebuild that fails or is told to stop
deletes its own folder (and if that fails, the next open does). One that is
stopped is never named, also if the stop came after its files were written.
A reorg while a rebuild reads makes it start over with the same last block
on the logs as saved then (`Reorged`, a wait of 100 ms, the logs opened
again).

## 5. A save, a reorg and opening, step by step

### 5.1 A save (`Engine::save`, or `start_save` and `wait`)

1. **`start_commit` (on the main thread).** It freezes how far each log
   goes, and the engine freezes the rows and coins it will save. Nothing is
   written. Blocks go on being appended, and the next save takes them.
2. **The parts write what is out of reach, on the save's own thread.** All
   blocks except the newest 101 (`UNDO_BLOCKS + 1`) go to the files: the
   rows of `History` below height `blocks - 101`, the addresses whose id is
   below that of the first address of that block, the spends whose spender
   is below that height, and the coin and balance
   changes of the same blocks. Each new file is written, synced and renamed,
   then the folder is synced. The replaced files stay until step 5. *A crash
   here:* the list is the old one, it names none of the new files, and the
   state is the last save. The new files are deleted when the folder is
   opened again. Merges that are due run on another thread and are put in
   between saves, and leave the same kind of files.
3. **`Commit::run`: the logs are made durable.** The sections are checked
   (section 7). `links.log`, `sources.log`, `days.log` and `blocks.log` are
   synced (the days
that the list will name are finished, and their bytes are synced here, before
the rename; a day that is still being written is not named), then the
   segments of `addrs/` and `coins/` that were written, and their folder if a
   file was created or deleted. *A crash here:* the list is the old one, and
   the logs are longer than it says. They are cut back to the list when
   opened.
4. **The list is renamed.** `list.tmp` is written and synced, renamed over
   `list`, and the folder synced. **This is the commit point**: before the
   rename the state is the last save, after it the state is this save.
5. **The tables delete what was replaced,** still on the save's thread: the
   sorted files that the committed section no longer names. *A crash
   before:* they are deleted when opened.
6. **`finish_commit`, when the engine takes the save back** (the next
   append that finds it done, `take_saved` or `wait`). Snapshots taken from now on see the
   save. The segment files of `addrs/` and `coins/` that end before the new
   `addrs_start` and `coins_start` are deleted. *A crash before:* the old
   segments stay, and are deleted when opened.

Nothing in a save blocks appending except a full buffer (below), and nothing
waits for a reader.

**Starting a save (`Engine::start_save`).** It never waits for the save before.
If one runs, it returns `false` and marks a save as due: the next one begins
when that one is done, at the next `append` that finds it so, at `take_saved`,
at `wait` or at `save` (the last two make it and wait for it), or when a
buffer fills. If none runs, it begins one and returns `true`. A save that is
due and was not begun is lost if the engine is dropped: the next one goes on
from the last save that finished, as after a crash, so an end that is meant
calls `save`. `take_saved` gives the last save that is done since it was
asked (`Saved`: its tip, the times of its tables, coins and commit, and the
`Waits` since the one told of before), without waiting for one that runs, and
begins the due one after it. After a write that failed, `tip` and
`next_addr_id` give `Error::Failed` like every other read, since they could
count half a block, and no block is taken.

**When the appends wait,** from the code at `d90bb1b`. A wait is counted in
`Engine::waits()` (how many times and how long, by reason, since the folder
was opened; `Saved::waits` has those since the save told of before) and shown
live by `Engine::pause()`, a handle another thread can read, which says the
reason and since when from one atomic word and never holds the writer. A wait
inside another gives the outer reason back when it ends. The reasons:

| Reason | What the appends wait for |
|---|---|
| `memory` | A buffer is full while a save still runs: the coin buffer is at its room, or the rows waiting are half the buffers' share. This is the one wait for a save, and the buffer being full is why. Also, merges still hold what the save or a new split of the RAM needs (`make_room`, and `share` while the tables do not fit), and a stopped grouping still holds its memory past what the system's part has left (section 9). |
| `save` | The disk is low: `append` makes a save of what is appended and reads the free space again (section 5.1, free disk space). A running save is waited for first, since `save` does. |
| `merges` | A slice of a table has more than `MOST_RUNS` runs when a save begins: it waits for merges until it does not. |
| `days` | The days that closed, written and queued, take more memory than `Days::set_room_bytes` gave them, so the appends wait until days are written and they fit (section 9). Also a new split of the RAM that does not fit while days wait, which writes the queued days first (`Days::make_room`), and `finish_days` waiting for all of them at the end of a run. |

The tests of the `memory` and `merges` waits hold the save or the merge with a
gate that the wait opens, so they use no clock (`bee7528`).

Two waits are not pauses and are not counted: `cut_to` for a reorg waits for
a save that runs or is due (`Engine::wait`), and `finish_grouping` waits for
the rebuild of a grouping at the end of a run. Nothing else makes the sync
wait. A wait inside another is counted under both reasons (`pause()` shows
the inner one, and gives the outer back when it ends), so the totals of
`waits()` can add up to more than the time that really passed.

**Free disk space (`Engine::append`, and the merges).** Before each block the
engine reads the free space of the folder's disk (`os::free_bytes`, the
space available to the process). If it is below `disk_needed`, or if the blocks are
stuck on a merge that does not fit (below), the block is not taken: what was
appended before it is saved, which also deletes the files that the save
replaced, and the free space is read again. If it is enough now, the block is
taken and the sync goes on. If it is still too little, `append` gives
`DiskLow` with the free and the needed bytes, and it works again once there is
room, unless the merges that run would give the room back (`1ab7acc`): a merge
takes disk for the files it writes and frees what it read only with the save
after it, so while what the merges running hold between them (what each may
still take, `Merger::holds`) covers what is missing, `append` waits for a merge
to finish, saves, reads the free space again, and repeats, and gives `DiskLow`
only when the disk is short by more than they hold, or when no merge runs and
none owes its files to the next save. `disk_needed` is twice what the buffers
and the rows in memory will write in the next save, plus a margin of 256 MiB
(`DISK_MARGIN`). It is recomputed whenever the RAM is shared (when a save
begins, and when the headers are counted), and the figure a block is checked
against (`Engine::needed_now`, `c306ff8`, reviewed and approved) depends on
whether a save runs. While one does, it is the figure that save began with,
since the save is still writing it. With no save running, it is worked out from
what waits to be written then, so that room is not asked for again for what a
save has already put on the disk: before `c306ff8` it stayed the figure from
when the last save began, and an append could find the disk short, save, and
then go on at the next block with the smaller figure (a commit measured 10 such
stops in 12 runs on a simulated small disk before, and none in 12 after, not
reproduced here). The merges keep that room free too (`Merger::keep_free`), and
since `d66b5b2` they take the new figure after an append has saved to make
room, where they kept the one from before that save, so that a merge that was
needed could not fit. A merge starts only if what it reads fits in the free
space beyond `disk_needed` and beyond what the merges already running may still
take (each may take as much as the size of its input files). One that does not
fit is left for later, and fewer merges run at once. At most one merge runs per
core (`std::thread::available_parallelism`, 4 if it cannot be read), and the
parts (history, addresses, spends, coins and balances) take turns to pick
first. A history, address or spends merge is also kept only if a flush of the
rows of the next save still fits in that part's share of the RAM beside it
(`prepare_merge_beside`); if it does not, it is left for later. The coins and
the balances pick the table with more runs first, and when a merge of one does
not fit the disk, the other is looked at. The blocks stop only when a slice of
a table has more than 32 runs (`MOST_RUNS`) and no merge fits: then what is
appended is saved and `DiskLow` says the needed bytes, `disk_needed` plus the
merge. If a merge finished after the save took its lists, its old files go only
with the next one, so when the disk is short and that is owed, one more save is
made before the disk is read again (the loop above). A merge that waited for
the tables and found no memory for its files is dropped and made again; any
other error of it is given by the next freeze or merge, not lost. These are
rules of the engine layer: the logs and the sorted files only fail, with the
error of the disk, if a write does, and a failed write leaves the folder as
last saved (section 7).

### 5.2 A reorg (`Logs::cut_to`)

1. It refuses while a save is under way (`Committing`), if the new last block
   is above the tip (`NoBlock`), more than 100 blocks below it (`TooDeep`), or
   at or below the last block that a written day counts, or that a day that
   is being written counts (`BelowDays`).
2. Each part's section must fit the logs as they will be after the cut: it
   replays from at most the new number of blocks and holds ids up to at
   most the new number of addresses, or it is refused (`PartRefusesCut`). So is
   a section that asks for coins or addresses that are deleted, and so is a
   cut whose sections leave out a part the last list had.
3. Everything appended is synced.
4. **The list is renamed**, with the cut counter one higher and the marks of
   the cut. **This is the commit point.** Readers see the new count before a
   byte of a log changes.
5. The logs are cut: `blocks.log`, `links.log` and `sources.log` are
   shortened (not
   `days.log`: a day is never rolled back, and one may be being written past
   its end), and the segments of `addrs/` and `coins/` that start at or after the new
   end are deleted and the last one is shortened. These changes are not
   synced here: the next save syncs them. *A crash anywhere after the
   rename:* the list is the new one and the logs are longer, and opening cuts
   them again. A test covers it.
6. Files of the address and coin logs that are no longer needed are deleted.

A reorg removes blocks after the new last block, and what is appended next
takes the same offsets in the logs, which is why a reader needs the counter.
If a step after the rename fails, the writer stays refused (`Committing`)
and the folder is opened again, as after a failed save.

The sorted files are not touched by a reorg. They hold blocks up to 101
below the tip of the save that wrote them, and a reorg goes back at most 100
blocks from the tip, so no row in them can belong to a removed block.

`Engine::cut_to(last)` (commit `0fb0142`) is the reorg of the joined engine.
It waits for a save that runs, then refuses with `Settled` if the first
block it would remove is below the first block that the files of a part
have or the next save will have (the largest of the first block the coins' store does not hold and the
`replay_from` of the history, the addresses and the spends). With the tip as
`last`
it removes nothing and writes nothing (`fb5c49a`). Otherwise it calls
`Logs::cut_to` with the sections as they are, and then drops the removed
blocks' rows from the memory layers of the tables and the coins and
lowers its block count. It is durable when it returns. An error of
`Logs::cut_to` that changes nothing (`NoBlock`, `TooDeep`, `BelowDays`,
`PartRefusesCut`) leaves the engine usable; any other leaves it refusing
writes until the folder is opened again.

### 5.3 Opening the folder (the writer)

1. The lock is taken. A second writer is refused at once (`InUse`).
2. The list is read and checked, and the length of every log: a log shorter
   than the list says is `TooShort`, and nothing is changed. A log with no
   list is `NoList`. The last block's `links` row, its coin frame and its
   addresses, the last day, and that no section asks for deleted data, are
   read and checked, as is its `sources` row.
3. The logs are cut back to the list. `days.log` is cut here and only here,
   at the `days_len` of the list. The segment files that end before the
   starts are deleted. `list.tmp` is deleted.
4. The folders of `clusters/` that the section of part 4 does not name are
   deleted (section 4.1), and the next grouping's number is the listed one plus
   one (1 if none). Each table is opened from the section in the list, and the sorted files
   that no section names are deleted (`Store::sweep`, called by the engine).
5. The rows of the blocks the tables have not stored, from the smallest
   `replay_from`, are made again from the logs, into memory.

## 6. A reader in another program

A reader takes no lock, creates, cuts and deletes nothing, and never makes
the writer wait. It sees what was last committed.

1. **Open the logs read-only** with `logs::Snapshot::open(dir)`. It reads the
   list and opens the files, and starts again if the writer changed the list
   meanwhile, up to 16 times, then gives `ListChanged`: try again. A file that
   is missing or short while the list still says it is there is an error, and
   if the list changed meanwhile, it is the new list that counts.
2. **Open each table from its section** in `snapshot.sections()` with
   `sorted::Snapshot::open(table_dir, section_bytes, options)`, with the
   table's own `shift` and `filter` in the options (`Options::ids()`,
   `history()` or `hashes()`) and `ram_bytes` for what it may keep in memory. A reader must
   never call `Store::open` or `CoinStore::open`.
3. **`Reorged`.** Every read from the files of the logs looks at the cut
   counter in the list after reading, and gives `Reorged` and throws the bytes
   away if a reorg cut the logs since the snapshot was taken. The answers that
   come from memory (`blocks()`, `addresses()`, `sections()`, `rollup_mark()`,
   `is_miner()`) never say so: call `Snapshot::check()` last for an answer put
   together from several reads. After `Reorged`, take a new snapshot, and the
   sorted tables with it, since their sections are those of the new list.
4. **`Gone`.** Opening a table, or reading its files, gives `Gone` if a file the
   section names is not there: the writer committed a newer section and
   deleted the file. Read the list again, take the new section and open
   again. If the section is still the one in the list, the table lost a file.
5. **`StaleView`.** The cap the writer sets (`set_views_bytes`) covers only the
   copies of views that are taken inside the writer, such as the lookahead,
   and a read of a replaced file through one of these past the cap gives
   `StaleView`. A reader that opens the folder itself (`Snapshot::open`) is not
   under that cap and cannot get it: the files it holds stay readable.
6. **Cost to the writer's disk.** A snapshot holds its files open. A file the
   writer deleted keeps its disk space until every snapshot that opened it is
   dropped, and stays readable meanwhile. Do not keep one longer than an
   answer takes.
7. **Days.** `Snapshot::day`, `days`, `day_links` and `is_miner` read what
   `days.log` and the list say are written (section 2.6): they stop at the
   last day written, and the newest blocks' days are not there yet. Weeks,
   months and years are sums of days made by the reader (`engine::days`).
8. **`Damaged` and `TooShort`** are damage, not data: every read is checked
   against a checksum, and the checksums are seeded with the height or the
   day, so bytes read from the wrong place do not pass either.

What a reader sees of the newest blocks: the logs hold every committed
block, and the tables hold the blocks up to `replay_from`, which is 101
below the tip of the last save. The newer blocks' history, addresses, coins
and spends are in the writer's memory only. A reader who needs them has to make
them again from the logs, as the writer does when it opens. How a reader in
another program is served is not designed yet (section 9), except by the
engine's own reader of section 6.1.

### 6.1 The engine's reader (`engine::Reader`)

`Reader::open(dir, ram_bytes)` joins the rules above for the whole engine: it
opens the folder to read, beside a writer in this process or another. It takes
no lock and writes, creates, changes and deletes nothing. It answers as of one
save (the logs' list when it opened) with `addr_id`, `balance`, `history`,
`coin`, `block`, `links`, `sources_each`, `spends`, `bucket`, `edges`, `tip`,
`next_addr_id` and the grouping, until `refresh` is called.

- **Opening.** It opens the logs with `logs::Snapshot::open`, each table
  from its section with `sorted::Snapshot::open`, and the grouping of the list
  (section 4.1), with the block indexes and filters of the tables kept within
  `ram_bytes`. The blocks that no table holds yet, at most 101, are read from
  the logs into memory, as the writer does when it opens, and they count
  against `ram_bytes` too (`bee7528`). They are read twice: the first pass
  only adds up what they would take, so that nothing is kept of blocks that
  do not fit, and the second keeps them. The sum counts at most 64 bytes for
  each row of history (one for each address of each transaction, inputs and
  outputs), 112 for each new address, 64 for each spent coin, and the size of
  one record for each coin that a block created or spent. A coin's changes are kept in one list
  sorted by coin, with only the last change of each coin, and answered by a
  binary search. The sum also counts the largest block once more, as it is
  read, and half of what the logs keep in memory (`Logs::ram_bytes`, which
  counts a writer's two copies). If that, beside what the tables have taken
  so far, is more than `ram_bytes`, opening gives `Error::Ram`, which says the
  limit and the memory needed. What is left for the filters of the tables is
  `ram_bytes` less the indexes, these blocks and the part set aside for a
  bucket (below).
- **Reading many rows.** `history_iter` gives the rows of `history` as they are
  asked for, and `links_each` reads the `links` rows of many transactions, one
  held at a time, and looks for a reorg once, after the last. What was worked
  out from them counts only if it returns no error. Both are for the queries
  (`docs/Phase 3.md`).
- **Following coins.** `sources_each` does what `links_each` does for the
  `sources` rows: the coins each transaction spends, with where each was made.
  `spends(addr_id, height, tx_index)` gives the coins of one address that one
  transaction made and that are spent, as (`vout`, spender), by `vout`, the
  newest blocks included.
- **It notices a reorg.** Every answer that comes from the tables, the coins
  or the grouping looks at the cut counter of the list after it is read, and
  is `Error::Logs(Reorged)` if a reorg has cut the logs since the save the
  reader is on, until `refresh`. So are `block` and `links`, which read the
  logs, and the days. A file the writer replaced or deleted meanwhile is `Gone`
  at opening: the reader reads the list again and starts over, up to 100
  tries (`TRIES`), then gives `ListChanged`.
- **It notices replaced files.** The files of the save it is on stay open, so
  it goes on reading them after the writer deletes them, the tables' files
  and the two files of a grouping, until `refresh` takes a newer save. The
  writer's cap on views (section 6, item 5) does not apply to it. Their disk
  space is not given back until the reader lets go.
- **`refresh`.** It takes in the save the writer has made since, opening only
  the files it does not have open and sharing the ones both saves have, and
  the grouping too: it keeps the open files if the list names the same
  grouping. The new block indexes and newest blocks are read into what the
  old save leaves free (indexes, filters and newest blocks all count), and
  the old filters are dropped first where the two do not fit, so that no
  step takes more than `ram_bytes`. If the new save still does not fit
  beside the old one, it stays on the old save and gives
  `sorted::Error::Share` (the indexes) or `Error::Ram` (the newest blocks):
  drop the reader and open another. If only a filter
  of the new save cannot be read, the save is taken in all the same and the
  error returned. After any other error it stays on the save it was on.
- **`newer` and `read_filters`.** `newer` makes a second reader of the save
  the writer has made since, or gives `None` if there is none, and the first
  one goes on answering meanwhile. It opens only the files the first does not
  have open. The two fit in `ram_bytes` together: where they do not, the first
  reader's filters are dropped, and if the new save still does not fit it is
  the same error as from `refresh` and the first goes on. The new files have
  no filter until `read_filters` is called on the new reader, which is for once
  the first is gone.
- **Buckets of counts (`ae6e589`).** `Reader::bucket(level, day)` gives the
  counts of the day, week, month or year that holds `day`, by `addr_id` and in
  that order, as an iterator that takes `&mut self`, so one bucket is read at
  a time. It reads them in as many passes over the bucket's days as the memory
  set aside takes: each pass reads every day again and adds up the next ids it
  has room for, beside one day as it is read. That part is an eighth of
  `ram_bytes`, or what the busiest day takes (three times its bytes, which
  `Snapshot::largest_day` finds from the frame headers) and 1 MiB more, if
  that is more, as far as there is room; it is set aside when the reader
  opens, and is not given to the filters. An iterator that fails ends after
  the error, so a part of a bucket never passes for the whole of it, and a
  reorg between two passes is such an error. `days::bucket` still loads a
  whole bucket at once. The cost, as estimates the code gives and nobody
  measured: the busiest year of the whole chain has some 250 to 350 million
  rows, 3 to 4 GB, so with some 200 million ids that year takes about 5 passes
  with 1 GB and about 50 with 100 MB; up to block 100,000 a year is under a
  million rows, one pass.
  `Reader::edges(level, day)` (`d8cbbb0`, reviewed and approved) reads the links of a
  bucket the same way: it takes `&mut self` and returns an iterator of
  ((`from`, `to`), count) in that order, which reads in passes over the days
  of the bucket, in the same part of the RAM limit, adds up a pair that is in
  more than one frame or day, and ends after an error (`BucketError::Overflow`
  if a sum does not fit). A pass holds one frame of a day's links beside what
  it adds up. The links of a transaction with too many to count are worked out
  again from its row in each pass. `Snapshot::largest_day` now also counts the
  largest frame of links, and once a day is written the reader adds
  `BIG_ROW_BYTES` (5,000,000, an assumed room, not a measured need: a review
  measured a peak of 2.6 MB at the smallest reader with a 25,000-output
  transaction in the day) for the row of such a transaction to the three times
  that it counts for what one day or frame takes, before the 1 MiB
  (`PASS_MIN`). The number of passes of a year of links is a guess of the
  commit's, around 25 with 1 GB if a year has a billion distinct pairs, which
  nobody measured. `days::edges` still loads a whole bucket at once.
- **The grouping.** `Reader::grouping()` gives the grouping the list names, as
  `(Listed, &Groups)`, or nothing if none was saved: `Listed` has `through`,
  `rule`, `coinjoin_min` and the files' numbers, and `Groups` answers
  `group_of`, `members`, `rows` and `bucket` from the pages of its three
  files. `Reader::group_bucket(level, day)` gives the bucket of a day, week,
  month or year as `Groups::rows` does, and like `Reader::bucket` it takes
  `&mut self`, returns an iterator that reads in passes, and ends it after an
  error: the
  groups of two or more from `days`, and each address that is alone, named by
  itself, from the engine's own days, both cut at the covered day, so a bucket
  is complete (`complete`) only if its last day is not after it. An address
  with a row in `days` the same day is not counted again from the logs.
  Its three files keep no index in memory, and reading a bucket takes the part
  set aside for buckets above, not more.

## 7. The rules that keep data right

1. **Depth.** `UNDO_BLOCKS` is 100: a reorg removes at most 100 blocks, so
   the new last block is at most 100 below the tip. The logs always keep the
   coin frames and the addresses of the newest 100 blocks, since a reorg needs
   them. The tables get only blocks that are at least 101 below the tip, so
   they never hold a row of a block that a reorg can remove. A day is
   written only when its last block plus 101 is below the number of blocks.
2. **The last address id is `u32::MAX - 1`.** The number of addresses may
   reach `u32::MAX`, and not more (`Full`). `u32::MAX` is never an id, because
   the tables mark a deleted row with all `0xFF`, and an `addr_dict` value of
   `ff ff ff ff` cannot be stored. The engine refuses a block that would pass
   it (`AddrIdsFull`).
3. **`replay_from`.** Each part says in its section the first block whose rows
   are not in its files. The coin log keeps every block from the smallest
   `replay_from` of all the parts, or from the newest 100 blocks, whichever
   starts earlier. Segments are deleted whole, only those that end before
   that point, so a little more than needed stays.
4. **`keep_id`.** A part that does not hold all the hashes of the addresses in
   its files says the first id it has not stored. The address log keeps the
   ids from the smallest `keep_id` of all the parts, or from the first address
   of the newest 100 blocks, whichever is earlier, in whole segments. A part
   with no need of the address log gives none.
5. **Every part's section in every save.** `Commit::run` and `cut_to` replace
   the whole list of sections with the ones given, and take the smallest
   `replay_from` and `keep_id` of those given. A part left out would lose its
   section from the list and would no longer hold back the deletion of the
   coin and address logs. So every save and every reorg must give a section
   for every part, also for a part whose files did not change. Since commit
   `67dd450` this is checked: a section that the last list had and the new
   ones leave out is refused (`Section` for a save, `PartRefusesCut` for a
   cut), and so are two sections for one part. A part that the last list did
   not have can be added in any save.
6. **What a section may ask.** It may replay from at most the number of blocks
   (after a cut: of the cut), hold ids up to at most the number of
   addresses, and ask only for coins and addresses that are not deleted
   (`Section`, `PartRefusesCut`).
7. **The newest row of a key wins,** also across merges, and a delete hides
   older rows. A flush needs strictly increasing keys (`Unsorted`). Where a key
   is stored twice in one table of `History`, `last()` gives the newer row.
8. **Nothing is deleted before it is not needed.** The tables delete replaced
   files only after the list that no longer names them is renamed
   (`Store::committed`). The logs delete only segments the committed list
   no longer needs. A file is never overwritten: a file number is never reused,
   and a rename onto a name that exists is an error.
9. **One writer.** The lock is held by the writer, also while a save runs on
   another thread. After a write that failed, the writer takes no more writes
   and answers no reads: open the folder again, and it is as last saved.
10. **Versions.** The sorted file is version 1, the section version 1, the
    list format 3. A program that finds another refuses it. There is no
    migration, and no policy for one yet.
11. **Free disk space.** The engine takes no block when the free disk space
    is under what the next save and its margin need, and starts no merge that
    does not fit beyond that (section 5.1). Nothing is written then, so
    there is no damage to repair: the folder is as it was, and appending
    works again once there is room.
12. **A grouping.** A folder of `clusters/` is written once and never
    changed, and the list names at most one. A grouping is made only from saved
    blocks, 101 below the last saved one, and is deleted only after the list
    that names its successor is renamed.

## 8. Limits and numbers

| What | Number |
|---|---|
| Block record | 76 bytes |
| Rows of `links` and `sources` under one checksum | 64 |
| Log segment | 256 MiB, then a new file |
| Sorted block | 16 KiB |
| Sorted file | at most 256 MiB |
| Runs of one level that merge (`FAN_IN`) | 4 |
| Filter | 14 bits a key (in `History`, an address), 8 probes, blocks of 64 bytes |
| Deepest reorg (`UNDO_BLOCKS`) | 100 |
| Newest blocks kept out of the files | 101 |
| Tries of a reader that opens while the list changes | 16 |
| Links of one transaction counted in `Edges` (`MAX_EDGE_PAIRS`) | 10,000, more is a `Big` row |
| A day's frame header, with its checksum | 18 bytes |
| Rows of days: counts, miners, `Edges`, `Big` | 12, 4, 12, 8 bytes |
| Free disk space kept beyond the next save (`DISK_MARGIN`) | 256 MiB |
| Most runs of a slice before the blocks wait for merges (`MOST_RUNS`) | 32 |
| Files the process must be able to open | 2048 |
| Page of `roots`, full (1,023 entries and a checksum) | 4,096 bytes |
| Page of `members`, full (511 entries and a checksum) | 4,092 bytes |
| Page of `days`, full (255 entries and a checksum) | 4,084 bytes |
| Pages of a grouping between two syncs | 4,096 (about 16 MiB) |
| Tries of the engine's reader when the writer changes files | 100 |
| What a reader sets aside to read one bucket | an eighth of `ram_bytes`, or three times the largest day (counts and miners) or frame of links plus 5,000,000 bytes (`BIG_ROW_BYTES`, assumed) and 1 MiB (`PASS_MIN`), if that is more |
| Links of one frame of a day's links, as written (`EDGE_FRAME_LINKS`) | 65,536, older frames may have more |

## 9. Still changing: the joining layer (`crates/engine`)

Short, because it moves (read at `0c86a5c`, and for the grouping, the
reader, the pauses and the days of the join at `d90bb1b`):

- The committed engine opens the folder, appends blocks, saves, cuts back
  for a reorg and answers `addr_id`, `balance`, `coin`, `history`, `block` and
  `links`, over the logs and the history, address, coin, balance and spends
  tables, and `sources` and `spends`. It has parts 1 (history), 2 (addresses),
  3 (coins and balances), 4 (the groupings) and 5 (spends). The rows of the
  newest blocks are in
  memory, and are made again from the logs when it opens, from the smallest
  `replay_from` of history, addresses, coins and spends.
- A save runs on a thread of its own, and so does each merge, while blocks go
  on being appended. The merges that are due and fit start, one a core at
  most, and a save looks after them between its parts. `start_save` never
  waits for the save before (section 5.1). The blocks wait only for the four
  reasons of the table in section 5.1: memory (a buffer full while a save
  runs, merges or a stopped grouping holding what is needed), the disk being
  low, a slice with more than 32 runs, and closed days that take more memory
  than they were given. A lower open
  file limit is raised to 2048 where the hard limit allows, and the folder is
  refused at opening where it does not.
- The RAM limit is split among the parts (`ram.rs`), and the part for views is
  the cap on the old files that views taken inside the writer hold (item 5 of
  section 6), a quarter for each of history, addresses, spends and coins.
  The spends table has a share of its own, only what it cannot work without,
  since it has no filters. The split
  counts 176 bytes for every header of the chain (`HEADER_BYTES`, since
  `5f15bcb`): its 80 bytes and its hash three times, as the sync keeps them
  with several peers. It also counts a slice of a day's links (`day_slice`).
  Three changes of the split came late, all reviewed and approved. The history
  and address shares count what their files hold now, with the merges under
  way and the merge that is due (`Sizes::history_held` and `addresses_held`,
  `62181d3`), since files that wait for merges take more memory than their
  rows would as one, and at a small limit a save waited for memory that was
  free. The coins give back what they were given while the engine was empty:
  only their two buffers cannot shrink, so what stays reserved is the buffers
  and what the tables need now (`Engine::coin_floor`, `e28fd10`). At 1 GB with
  blocks of 3,000 transactions the append of block 133 failed with 47 MB too
  few before that, and 400 such blocks need about 785 MB after it (the
  commit's figure; a review measured a peak of 438 MB against a share of 457
  MB for 1,200 blocks, not reproduced here). The sync waits only when the RAM
  really is full, and with the disk changes of section 5.1 it no longer stops
  for a disk that is not short. A queued day counts for the room of its own,
  not for that of the busiest day before it (`62181d3`), and a limit that is
  too small for any folder, and an empty folder path, are refused when the
  engine opens.
- Reorgs are built: `Engine::cut_to` (section 5.2). What `Logs::cut_to`
  refuses is refused here too.
- Days are built as the module `engine::days`: `Days` counts a block once no
  reorg can reach it, and closes a day as soon as a block of a later day is
  counted. A closed day is written on a thread of its own, from memory, past
  the end of `days.log` (section 2.6), so blocks go on being appended, and one
  day is written at a time. Days that close meanwhile wait in a queue, in
  memory, and are written oldest first (`5a5609a`, reviewed and approved). A day is in the
  logs, whole, only once `Days::follow` or `Days::collect` finds it done, and
  the save after that commits it. A save never waits for them: one that begins
  before leaves them out, and after a crash or a close the days not written
  are counted again from the blocks, which `Days::open` reads again past the
  last day written, one day at a time however many there are (nothing of their
  own is on disk but `days.log`). The blocks wait only while the days, those
  being written and those queued, take more memory than `Days::set_room_bytes`
  gave them, and then until they fit (`Days::waits` counts the waits and their
  time). A new split of the RAM that does not fit also writes the queued days
  first (`Days::make_room`), before it fails. A queued day that closed out of
  a reorg's reach and is within it again after a reorg shortened the chain
  waits until the chain has grown, and is read again if the reorg went into
  it. A day that cannot be written is told by the call that finds out, and
  neither it nor the days after it are in the logs: the next call reads the
  blocks from the logs again, so no count shifts. `Days::queued_bytes` is the
  part of the days' memory that the queue takes. `bucket` and `edges` answer a
  day, week, month or year; `Reader::bucket` reads one in passes (section
  6.1). The join drives it: `append` calls `Days::follow`, a save calls
  `Days::collect` before it begins, the RAM split calls `set_slice_bytes` and
  `set_room_bytes`, and `Engine::finish_days` waits for every closed day to be
  written at the end of a run, leaving for later one that a reorg has brought
  back within reach (this wiring was read in `ea66af9` and `a1b96fb`, and the
  queue in `5a5609a`, only as far as it touches the above).
- The grouping of the addresses (section 4.1) is rebuilt on a thread of its
  own. It takes its memory from the sync's address cache alone, in two calls:
  `prepare_grouping(limit)` (the CoinJoin limit, section 4.1) lowers the
  cache's share (half of it, or what the grouping needs if that is more) and
  says how far the cache may grow, and `start_grouping` starts it once the
  cache holds that little, or says `CacheNotShrunk` and leaves it prepared. A
  new split that no longer holds its memory stops a rebuild, which keeps its
  memory counted until its thread has ended, and if the cache and the system's
  part do not hold it, the blocks wait for it. It looks at its stop flag at
  least every 2^20 entries, so a stop is noticed within a second or so (0.3 to
  0.75 s was the longest stretch measured by the commit, not reproduced here).
  `finish_grouping` waits for it at the end of a run, and the next save names
  it. Dropping the writer stops a rebuild and removes its folder.
- The reader (`engine::Reader`, section 6.1) is built.
- Open design points of #62, which moved to Mx: the version policy, and how a
  reader learns of a commit or a reorg without asking. The newest 101 blocks
  are read from the logs by `engine::Reader`.

### 9.1 The sync into the engine (`crates/ingest`)

Read at `ac67833` (the commits `fe08b70`, `8666a30`, `481c6ba`, `17b18f3` and
`ac67833`). `8666a30`, `481c6ba`, `17b18f3` and `ac67833` (the example
`engine_sync`) were reviewed and approved. No review of `fe08b70` was
reported: it only moves what `481c6ba` builds on. None of it was run for this
document. It moves with the rest of this section.

- **A store behind the follower.** The follower asks
  `crates/ingest/src/engine_store.rs` for the indexed block hashes, for where
  a fork leaves the index, for a rollback and for what writes the blocks of
  one catch-up. The follower was first shared with the LMDB index, which was
  removed in M4 (#68).
- **`follow_engine`.** `ingest::follow::follow_engine(config, dir, shutdown,
  on_event)` follows the chain into the engine's folder at `dir`, made if it
  is not there, with the peers, headers and fork rules of `docs/Phase 2.md`,
  section 6. The
  engine stays open for the whole run, since opening it replays the newest
  blocks. A failure of the folder is `FollowError::Engine`, which is not a
  connection failure: the run ends and does not retry. However a run ends,
  what was appended is saved.
- **The stages.** One thread reads blocks, one hashes
  and prepares them, one reads ahead what the writer will need, and the
  writer, on the caller's thread, turns each block into one `Engine::append`.
  The reading ahead goes through `Engine::lookahead()`, a handle on the
  tables, and what it finds is thrown away: it only brings files into memory,
  and the writer asks the engine for its answers. The handle is given anew
  after each save, or after 64 blocks without one (`LOOKAHEAD_BLOCKS`), since
  a file that was replaced is held until then.
- **Saves.** The writer calls `start_save` after every `batch_txs`
  transactions, which never waits for a save that runs (section 5.1). It asks
  `take_saved` after each block, and every 200 ms when no block comes
  (`IDLE`), since a save that was asked for while another ran begins only when
  it is asked about. A catch-up ends with a `save` that is waited for. The
  `Committed` event gets the save's tip, and the save times are the engine's:
  its tables, its coins and its commit, in the places of `threads`, coins and
  index commit. The coin cache's hits and misses are 0, since the engine has
  no such cache.
- **One split of the RAM leads.** The limit entered is split by
  `engine::ram::split`, and the queues between the stages, the download and
  the address cache take their sizes from `Engine::shares()`. Nothing of
  ingest's `Memory` is used but the limit. `DECODED` (5) and `PREPARED` (6),
  the floor and the queue ceilings have one copy, the engine's (`ram.rs`), at
  the values measured on 2026-12-23 (`crates/ingest/tests/memory_use.rs`, as
  reported in the comments of `ram.rs`). The smallest limit of the engine grew
  by 112 MB with them (`SYNC_FLOOR`, from 112,000,000 to 224,000,000 bytes).
  The peak of a whole sync into the engine at its smallest limit is still to
  be measured, as `ram.rs` says.
- **The shares change during a run.** The engine shares the limit again at
  each save, so the writer looks at `shares()` after each block and resizes
  what it queues (`8666a30`). A queue's budget is changed with
  `budget::Limit::set`: a raised budget wakes a sender that waits for room,
  and a lowered one keeps what is held and takes no more until that falls
  below it. The download's budget is changed with `Handle::set_ahead_bytes`,
  and workers that wait for room look again at once. The address cache is made smaller
  at once if its share fits a smaller generation, and larger only if a
  generation fits in nine tenths of the share, so that a share that wavers
  does not empty it each time.
- **A reorg.** `fork` walks back from the tip and compares each stored hash
  with the chain of the peer, adding up the work of the blocks that would go,
  at most 100 (`UNDO_BLOCKS`). A fork deeper than that is flagged as too deep.
  `roll_back` is `Engine::cut_to`, and the address cache is emptied
  after it, since the ids of the addresses that went are handed out again.
- **The end of a run.** A run that stopped before its last height saves what
  was appended and ends. One that reached it also calls `finish_days` and
  saves, then empties the address cache (the grouping borrows its memory), and
  asks for a grouping with the limit last chosen:
  `Engine::pending_coinjoin_min()` if a regroup is still to be saved, else
  `Engine::grouped_coinjoin_min()`, that of the groups, else the config
  file's `coinjoin_min`, else `Engine::coinjoin_min()`, which is 5 for a
  folder with no grouping yet (`ac8cbc4`, `e80e18f`, section 4.1, and #64).
  On `Prepared` it starts the grouping,
  and on `Busy` it asks again after the save. It waits for each with
  `finish_grouping`, saves, and asks again until the answer is `UpToDate`.
- **The test** (`crates/ingest/tests/engine.rs`, `17b18f3`) serves one chain
  from fake peers into the engine and compares its answers with the expected
  ones (`testkit::chain`): blocks, links, ids, balances, histories, coins with
  their makers, spends, sources, miners, and the
  counts and links of every day, week, month and year, for everything either
  branch names, and again after the engine is reopened. The chain has spends
  in the same block, a repeated coinbase, `OP_RETURN` outputs and a reorg that
  reuses an address id and then pays the removed address again, and the engine
  run stops part way, with two peers and a 1 GB limit, and goes on. A second
  test in the store asks for a save while another runs and checks that it is
  made while no block comes, and that what a run did not save is indexed
  again. The comparison passed on test blocks, as reported; it was not run
  against real peers, and not for this document.
- **`satoscope sync`** (`crates/satoscope/src/sync.rs`,
  `crates/ingest/src/command.rs`) indexes into an engine folder. It was the
  example `index_chain`, which came as `index_chain engine` (`6e448f9`,
  reviewed) and replaced the example `engine_sync` (`ac67833`). What is not
  typed is read from the config file (#64): the command is in `docs/Phase 2.md`,
  section 7. The engine's folder is refused if it is not one an engine made
  and is not empty (section 1). The batch is the save size (`7ef8188`,
  reviewed): by default 200,000 transactions or fewer if the limit is too small
  for them, and a batch the limit cannot hold is refused. The peers are how many to download from at once, at least (the
  download is described in `docs/Phase 2.md`, section 6). The progress display
  is a module of its own (`crates/satoscope/src/progress`,
  `73a5ec2`, reviewed): the bars, the `Peer <address> replaced` lines, the
  memory line that says how the engine shares the limit, and a save line that
  names the engine's own parts and shows how many spent coins were found in
  memory and how many were read from its files. It leaves out the coin commit
  time, which the engine has no counterpart of. It also prints what the
  engine's appends are paused for, which comes from `Writing::pausing` and
  `WritingNow::paused`, with the reasons of section 5.1 (`PauseReason`). The
  engine needs the process to be allowed 2048 open files (Linux only: Windows
  has no such limit). It raises a lower limit where the hard limit allows, and
  else refuses to open, saying to check `ulimit -Hn`. Ctrl+C, or `kill` on Linux, saves what is
  done and exits.
  One run of it was measured on
  2026-12-23 (a reported figure, not reproduced here), as the example
  `engine_sync` at `489b486`: blocks 0 to 250,000 from public peers, with 8 GB
  and 100 peers, took 5,094 s in all (about 85 minutes), the grouping of the
  addresses included. Its saves took 0.5 to 0.6 s. Of the spent coins, 84%
  were found in memory (38,373,288 found, 7,206,144 read from the files). That
  is one run on one machine. Every real sync is started by hand by a maintainer, and
  nothing else syncs from real peers.
- **`hash_store`** (`crates/ingest/examples/hash_store.rs`,
  `crates/ingest/src/store_digest.rs`, `63c23b4` and `29f3127`, reviewed,
  and approved on 2026-12-29) prints a SHA-256 of every
  table of an engine folder, or compares two folders and names each table that
  differs, with the first key that does, so that one can tell whether both hold
  the same chain. Both are opened for reading only. It is run with the
  `profiling` profile, on folders that no sync is writing to:

  ```
  cargo run --profile profiling -p ingest --example hash_store -- engine <engine-dir> <GB>
  cargo run --profile profiling -p ingest --example hash_store -- compare <engine-a> <engine-b> <GB>
  ```

  `<GB>` is the memory limit given to the engine's reader, in units of 10^9
  bytes (not GiB), and the reader takes a day of a table at a time within it.
  Each table is a list of rows in key order, laid out as
  `docs/database-schema.md` gives it. Where the engine keeps a table in another
  form, its rows are made again in that layout. Addresses have the ids of the
  order they are first seen in, and a group is named by its smallest id, so two
  folders of one chain give the same rows. Fifteen tables are compared:
  `blocks`, `addr_dict`, `links`, `sources`, `threads`, `undo`, `utxo`,
  `spends`, `balances`,
  `day_rollups`, `addr_flags`, `edges`, `groups`, `group_members` and
  `group_days`. `undo` is compared over the last 100 blocks, `day_rollups` up
  to the last day both have, `addr_flags` only when both have the same last
  day, and the groups, which are those of the current grouping only, as
  `groups` (`addr_clusters`), `group_members` (`cluster_members`) and
  `group_days` (`cluster_day_rollups`, with the addresses that are alone).
  `edges` holds the links of each day, those of big transactions worked out.
  `compare` is refused if the two folders end at other blocks, and groups made
  at another block or with another rule are a difference of `groups`. It prints
  each folder's last block, the last day its counts cover and its grouping, a
  line for each table with its rows and hash, and then `The stores hold the
  same data.` or, for each table that differs, a `DIFFERS <table>` line with
  both rows and hashes and the first key that differs, in hex, and how. The
  exit code is 0 if they are the same, 1 if they differ and 2 if it was refused
  or a folder could not be read. Nobody has reported a run of it on a real
  chain, and none was run for this document.
