# Satoscope

Bitcoin indexer and map, in Rust. It reads blocks from public peers over raw
P2P and stores which addresses exist and which transactions link them.

## Hard rules

Settled decisions. Do not reopen them, ask about them, or plan around them.

- **`OP_RETURN` is never indexed.** An output whose script starts with
  `OP_RETURN` is not an address: no `addr_id`, no row in any table, no UTXO
  entry, not listed among a transaction's outputs.
- **Amounts and balances are stored (schema v4).** Decided on 2026-12-22: the
  old rule that none were stored is lifted. `links` keeps the amount of each
  address per transaction, `threads` the balance after it, the sync UTXO map
  the value of each coin, and undo records the value of each spent coin. There
  is no separate balance table. Fees and the amounts of `OP_RETURN` outputs
  are not stored. The detail is in `docs/database-schema.md`. Schema v4 is
  approved and built on branch `m3` (reviewed), and a v3 index is refused, not
  migrated.
- **No full node.** Satoscope never requires or suggests running a Bitcoin
  node. It syncs from public peers via the chainparams DNS seeds, and
  `seeds` is the only sync path. A single peer address exists only as a
  debugging option. The one node in the repository is the throwaway regtest
  fixture for dev tests (`docker-compose.yml`), and docs mention it only
  under "Dev tests (regtest fixture)". Decided on 2026-12-21: the project
  has no node and does not want one. Never write "your node",
  "own node", "run bitcoind" or "pass your node's IP" in code, docs or
  replies.

## Which document wins

Read these before planning. When two disagree, the higher one wins:

1. What the user says now.
2. This file.
3. `docs/database-schema.md` (schema v4, approved, reviewed and on `main`
   since pull request #61).
4. The GitHub issue being worked on.
5. `docs/Phase *.md` (what is built today).
6. `docs/guides/*.md` (how-to notes only, never a source of decisions).

If you find a document that breaks a hard rule, follow the rule and fix the
document in the same change.

## Where things stand

- Syncing resumes after a crash (#13).
  Schema v4, which stores amounts and balances, was approved on 2026-12-22,
  built and reviewed: the docs came first, then the code. It is on `main`
  since pull request #61, and `docs/Phase 2.md` describes it. `phase-1` still
  writes schema v3 (#58).
  The day rollups (#23, daily counts per address, no amounts) are built and
  reviewed, and so are weeks, months and years (#24, summed on request,
  nothing stored), the miner tags (#26, a flags byte per address) and the
  links between addresses per day (#25, `day_edges` and `big_edge_txs`). The
  clusters (#27, addresses spent together) are built and reviewed too, with
  the CoinJoin rule that keeps likely CoinJoins out of the groups (#28), and
  so is what each group did each day (#29, `cluster_day_rollups`). All of
  these are on `main`.
- Parsing is parallel (#14) and the tip is followed (#16). The first 10,000
  mainnet blocks were indexed and checked against the real chain. Next is the
  sync to height 100,000 (#17). Decided on 2026-12-22: 100,000 blocks are
  enough, so a full mainnet sync is no longer the goal. Decided on
  2026-12-24: no full syncs before the Mx milestone.
- Reorg rollback (#15) is built, and its test (#19) with it, including a
  reorg on the regtest fixture. A peer whose chain has more work makes the
  follower roll back up to 100 blocks (undo records) and index the
  new branch. A peer with less work is skipped at any depth. Only a deeper
  fork with more work stops the follower. Blocks indexed before the
  undo records existed cannot be rolled back.
- Build order: sync to height 100,000 first, fast and solid, with minimal
  data. Range and fast scan modes and other toggles come after. Approved on
  2026-12-22 and added to this scope: schema v4 (amounts and balances), built
  on `m3` after the docs. Part of the approved v4 plan: the lookup stage also
  reads the last `threads` row of each address it finds, which holds the
  balance the writer starts from (`crates/ingest/src/sync.rs`).
- The goal of M4, decided on 2026-12-23: by the end of M4 the project is built
  properly and used as a real command line program, before M5 starts on
  pixels. It is planned in #66, which ties together #64 (a config file), #65
  (versioning) and the queries. The names and commands in those issues are
  proposals: plan first, and they need a maintainer decision.

## Working here

- Do exactly what was asked. No extra mechanics, knobs or scenarios.
  Approved exceptions, kept by decision on 2026-12-21 (what each does and
  why is in `docs/Phase 2.md`, sections 6 and 7). From #16:
  - a 1 second reconnect retry loop (`crates/ingest/src/follow.rs`),
  - a 5 minute listener silence limit (`crates/ingest/src/follow.rs`),
  - a 30 second read timeout on handshake streams
    (`crates/ingest/src/handshake.rs`),
  - header chain validation, `NotOnChain` (`crates/ingest/src/header_sync.rs`),
  - the `network` argument of `index_chain`
    (`crates/ingest/examples/index_chain.rs`).

  From #17, approved the same day:
  - the optional last height that stops a run, `Config::last_height`
    (`crates/ingest/src/follow.rs`) and the sixth argument of `index_chain`,
  - the progress events and the lines `index_chain` prints for them
    (`crates/ingest/src/follow.rs`, `crates/ingest/examples/index_chain.rs`),
  - downloading blocks from several peers at once, with its peer rules and
    the 5 second connection limit (`crates/ingest/src/multi_fetch.rs`,
    `peers.rs`, `follow.rs` and `handshake.rs`),
  - a 2 second limit on header replies when there are several peers, so a
    slow header peer is left for the next one (`crates/ingest/src/follow.rs`
    and `header_sync.rs`),
  - the connected and wanted peer count in the block progress, and the
    `Peer <address> replaced: <reason>` lines (`crates/ingest/src/follow.rs`,
    `multi_fetch.rs` and `crates/ingest/examples/index_chain.rs`),
  - `indicatif` progress bars, which fall back to plain lines when the
    output is not a terminal (`crates/ingest/examples/index_chain.rs`),
  - `dump_blocks` printing block hashes in explorer order, the reverse of
    the stored bytes (`crates/index/examples/dump_blocks.rs`).

  From the faster sync, approved on 2026-12-22, with the requirement that the
  RAM be easy to configure:
  - a stage that looks up addresses and coins ahead of the writer
    (`crates/ingest/src/sync.rs`),
  - the memory target in GB, the seventh argument of `index_chain`, which
    sizes the address cache (`crates/ingest/src/memory.rs`,
    `script_cache.rs` and `crates/ingest/examples/index_chain.rs`),
  - LMDB `NO_READ_AHEAD` on both environments (`crates/index/src/lib.rs`
    and `utxo.rs`),
  - reading the pages of the sorted `threads` rows on every core at the start
    of a save, before they are written (`crates/ingest/src/indexer.rs` and
    `crates/index/src/threads.rs`). Approved on 2026-12-22.

  From the progress display, requested on 2026-12-22 (the block being indexed,
  its share of the chain and its transactions, because the bar only moved at
  each save):
  - the `Indexing` event, and the line under the bar or every 5 seconds in a
    log: `Indexing block <h>/<target> (<p>%): <done>/<txs> txs`, or `Saving
    the blocks up to <h>/<target> (<p>%)...` (`crates/ingest/src/follow.rs`,
    `sync.rs` and `crates/ingest/examples/index_chain.rs`),
  - the time of each save on the commit line, split into its four parts
    (`threads`, coins, index commit, coin commit).

  From the save size, after a request on 2026-12-22 to try more than 200,000
  transactions per save (making it an argument was not part of the request,
  and it passed review):
  - the transactions per save as the eighth argument of `index_chain`,
    default 200,000 (`crates/ingest/examples/index_chain.rs`).

  From #23 (the day rollups), approved on 2026-12-22 after the plan was
  posted. The sweep and the catch-up are how #23 is built, not separate
  approvals:
  - `day_rollups`, its mark and the sweep that counts finished days before
    each save, whose time is part of the `threads` part of the save time
    (`crates/ingest/src/indexer.rs`, `sync.rs`, `crates/index/src/rollups.rs`),
  - an index without rollups gets them when `Syncer::open` runs the same
    sweep, a million transactions per commit (`crates/ingest/src/sync.rs`),
  - a rollback to the mark's block or below it is refused
    (`crates/ingest/src/rollback.rs`).

  From #24 (weeks, months and years), where building it now was approved on
  2026-12-22:
  - the levels are summed from `day_rollups` on request and nothing is
    stored (`crates/index/src/rollups.rs`, `crates/codec/src/records/rollups.rs`),
  - `IndexError::RollupOverflow` for a sum that does not fit in a u32
    (`crates/index/src/lib.rs`).

  From #26 (miner tags), where starting on it was approved on 2026-12-22:
  - the `addr_flags` database and its `MINER` bit, written with the day
    rollups by the same sweep (`crates/index/src/flags.rs`,
    `crates/codec/src/records/flags.rs`, `crates/ingest/src/indexer.rs`),
  - an index with day rollups but no tags is refused with
    `ResumeError::NoMinerTags` (`crates/ingest/src/sync.rs`), and `follow`
    makes the same check first of all (`crates/ingest/src/follow.rs`). The
    "From #25" entry below replaced this check.

  From #25 (edges between addresses), approved on 2026-12-23:
  - `day_edges` and `big_edge_txs`, with a transaction of more than 10,000
    links (`MAX_EDGE_PAIRS`) kept as a `big_edge_txs` row whose links are
    worked out on request (`crates/index/src/edges.rs`,
    `crates/codec/src/records/edges.rs`).

  From #25, still waiting for maintainer approval: the code is built on `m3`
  and reviewed, but these mechanics are not confirmed yet, so they are not
  approved. Do not treat them as settled until they are:
  - the edges of a day written in slices of input addresses, each slice up
    to a fiftieth of the entered RAM limit (`crates/ingest/src/memory.rs`,
    `crates/ingest/src/indexer.rs`),
  - the sweep running after the save, in its own commits, and no longer
    inside the save (`crates/ingest/src/sync.rs`),
  - the derived version, `DERIVED_VERSION` in `metadata` (in
    `crates/index/src/rollups.rs`), which replaced #26's tag check: an
    index whose rollups, tags and edges are from another version of the
    program is refused with `ResumeError::Outdated`
    (`crates/ingest/src/sync.rs`), and `follow` makes the same check first
    of all (`crates/ingest/src/follow.rs`).

  From #27 (clusters), approved on 2026-12-23:
  - the `cluster_members` table, which lists the addresses of a group
    (`crates/index/src/clusters.rs`, `crates/codec/src/records/clusters.rs`),
  - a grouping stops 101 blocks below the tip (`UNDO_BLOCKS` + 1), so a
    reorg, which can undo up to 100 blocks, never breaks a group
    (`crates/index/src/clusters.rs`, `crates/ingest/src/rollback.rs`).

  From #27 (clusters), #28 (the CoinJoin rule) and #29 (cluster rollups),
  still waiting for maintainer approval: the code is built on `m3` and
  reviewed, but these mechanics are not confirmed yet, so they are not
  approved. Do not treat them as settled until they are:
  - `addr_clusters`, the generation byte in the keys of it and of
    `cluster_members`, and the `clusters_state` value in `metadata`
    (generation, through height, filter version, covered day, CoinJoin
    limit; 17 bytes) (`crates/index/src/clusters.rs`,
    `crates/codec/src/records/clusters.rs`),
  - the grouping run once at the end of an `index_chain` run that reached
    its last height, with the line `Clusters: grouped up to block <h>, <n>
    likely CoinJoins left out` (or `Clusters: already grouped up to block
    <h>` when nothing changed) and a memory check of 13 bytes per address
    against the entered RAM limit (`crates/ingest/src/clusters.rs`,
    `crates/ingest/src/memory.rs`, `crates/ingest/examples/index_chain.rs`),
  - the likely CoinJoin rule, `FILTER_VERSION` = 1: a transaction with at
    least N distinct input addresses and at least N outputs of the same
    amount joins no addresses into a group, and is still indexed and counted
    like any other (`crates/codec/src/coinjoin.rs`,
    `crates/ingest/src/clusters.rs`). N is configurable, 5 by default
    (`DEFAULT_COINJOIN_MIN`), refused under 2 (`LEAST_COINJOIN_MIN`) and
    stored in `clusters_state`: decided on 2026-12-23 (#22), and built on
    `m3`. A different N regroups from the existing data, never a new sync,
    and a run keeps the stored N,
  - `cluster_day_rollups` (#29), a database of what each group of two or
    more did each day, counted in a second pass over `links` after the groups
    are written, with the covered day in the state and a transaction counted
    once per group and side, CoinJoins included. An address in no group is
    read from `day_rollups`, cut at the same covered day
    (`crates/index/src/clusters.rs`, `crates/ingest/src/clusters.rs`,
    `crates/codec/src/records/rollups.rs`).

  From #60 (the sync follows the entered RAM limit), approved on
  2026-12-23 (the code is built on `m3` and reviewed):
  - the smallest limit is 1 GB (`MIN_GB`, from `smallest_limit()` in
    `crates/ingest/src/memory.rs`), where it was 10 GB, and a target under
    it is refused with `MemoryError::TooSmall`,
  - a number of transactions per save entered that does not fit the limit
    is refused at the start, naming the largest that does
    (`MemoryError::SaveTooLarge`, `crates/ingest/src/memory.rs`),
  - a save that ends early, before a block whose priced bytes would take it
    past its share of the limit, besides ending at the number of
    transactions entered (`save_price` in `crates/ingest/src/memory.rs`,
    `crates/ingest/src/sync.rs`),
  - the memory line of `index_chain` naming the split: the address cache,
    the blocks in flight and the most a save may take
    (`impl Display for Memory` in `crates/ingest/src/memory.rs`, printed by
    `crates/ingest/examples/index_chain.rs`).

  From #30 (the index is the same bytes however it is built), approved on
  2026-12-23:
  - the `profiling` profile in the workspace `Cargo.toml` (release with
    debug info, built into `target/profiling`), which the `hash_index` and
    `profile_rollups` examples are run with, so that nothing rebuilds
    `target/release` next to a running sync.

  From the restart speed-up, approved on 2026-12-22:
  - asking peers only for the headers after the last indexed block when
    `follow` starts, instead of from the genesis
    (`crates/ingest/src/follow.rs`).

  From the peer count rule, approved on 2026-12-22 and changed on
  2026-12-23:
  - the peer count is steered by the speed of the peers
    (`crates/ingest/src/multi_fetch.rs`). A slow peer is replaced only while
    the reader has to wait for blocks (approved on 2026-12-22). Each peer was
    expected to send at least 0.5 MB/s (first set at 1 MB/s, lowered on
    2026-12-22). That rule is replaced: it was decided on 2026-12-23 to fix
    the slow peers after the merge, so that a peer is judged after its first
    blocks and very slow ones are replaced much sooner (its finer mechanics
    are listed below as waiting for maintainer approval),
  - at least 100 peers download at once, where the limit was at most 50.
    Decided on 2026-12-23 (`crates/ingest/src/multi_fetch.rs`).

  From the slow peer fix (`3e09660`), built on `engine`, reviewed, and waiting
  for maintainer approval. The fix was decided on 2026-12-23 (see above), and
  these mechanics were not. Do not treat them as settled until they are:
  - a peer's speed taken from its chunks of 100 kB or more, and fast meaning
    at or above the median of the measured peers, so that when all are slow
    the best still count as fast,
  - a chunk of the length a peer sends in about 5 seconds (1 to 16 blocks),
    and one block or just enough to measure a peer with no speed yet,
  - a slow peer, under a quarter of the median, replaced after 2 ranked
    chunks or 10 seconds, only if the reader waited since it connected and an
    address is ready, and any peer that is not fast leaving after its chunk
    when the peer count is cut,
  - a late next chunk (twice what the median peer needs, at least 3 seconds)
    given to one fast helper at a time, three workers on a chunk at most. One
    part of that decision was left out on purpose: the next blocks do not go
    only to fast peers. Any peer may take them, because the strict rule could
    stall the download in the simulation,
  - an address that failed, closed or was replaced resting 30 seconds,
    doubled each time up to 10 minutes, until a good chunk, and the first
    connection to each address made at once, the others at most 10 a second
    (`crates/ingest/src/multi_fetch.rs`).

  From the 100 peers, built on `engine` and reviewed, but these mechanics are
  not confirmed yet, so they are not approved. Do not treat them as settled
  until they are:
  - the number of peers as an argument of `index_chain` (the ninth, and the
    eighth of its `engine` form), 100 by default, and a download that adds
    at most as many peers again as that number
    (`crates/ingest/src/follow.rs`, `multi_fetch.rs` and
    `crates/ingest/examples/index_chain.rs`),
  - the blocks handed out ahead following the number of peers (250 or two
    chunks a peer, whichever is more), a block on its way counted at the
    size of the recent ones and at its own size once the peer says it,
    before it is read, and a peer whose block does not fit the memory
    keeping its connection and waiting until it does (`FetchError::NoRoom`,
    `fa37078`), and a helper for a slow next chunk while there is still new
    work (`crates/ingest/src/multi_fetch.rs` and `fetch.rs`),
  - the `FewerPeers` event and the `Memory:` line that says the limit holds
    fewer downloads of large blocks than the peers asked for
    (`crates/ingest/src/follow.rs`, `crates/ingest/examples/progress/mod.rs`),
  - the display that the LMDB index and the engine share, from one module
    (`crates/ingest/examples/progress/mod.rs`).

  From the engine (#59), built on `engine` and reviewed, but these mechanics
  are not confirmed yet, so they are not approved. Do not treat them as
  settled until they are:
  - `index_chain engine <addr> <window> <folder> <network> <last-height|tip>
    <memory-gb> [batch-txs] [peers]`, which indexes into an engine folder
    and replaced the `engine_sync` example. The LMDB command is unchanged
    and is any command that does not start with `engine` (replaced by #64,
    below: the engine needs no word, and the LMDB command comes after
    `lmdb`). A folder given for an LMDB index that holds other files, such as
    an engine folder, is refused and left as it is, and one with only a
    `lock.mdb` counts as empty (`crates/ingest/src/command.rs`,
    `crates/ingest/examples/index_chain.rs`),
  - the speed shown in the block progress: the MB/s received from all peers
    in the last 5 seconds, and the blocks and headers a second and the time
    left over the last minute, where they were taken over the whole run, and
    chunks of one block until a block has said how large they are
    (`crates/ingest/examples/progress/mod.rs`, `crates/ingest/src/follow.rs`
    and `multi_fetch.rs`),
  - the `hash_store` example, which prints a SHA-256 of each table of an LMDB
    index or an engine folder, or compares the two and names each table
    that differs, with the first key that does
    (`crates/ingest/examples/hash_store.rs` and
    `crates/ingest/src/store_digest.rs`), run with the `profiling` profile
    on two stores that end at the same block and that no sync is writing
    to.

  From #15, approved on 2026-12-22:
  - the `Reorg: rolled back N block(s), now at height H` line that
    `index_chain` prints (`crates/ingest/examples/index_chain.rs`).

  From #64 (the config file), decided on 2026-12-24:
  - one TOML file, `~/.config/satoscope/satoscope.toml`, holds every setting
    and is the one source for them. It is only ever read, never written or
    made (`crates/ingest/src/config.rs`),
  - the engine is the default, with no word typed. The LMDB index gets no
    more work. Its removal is expected and not decided, so nothing of it is
    removed (`crates/ingest/src/command.rs`),
  - the address defaults to `seeds` and the window to 16,
  - the LMDB index comes after the word `lmdb` and reads no config file,
  - `index_chain regroup [folder] [memory-gb]` makes the groups again with the
    file's `coinjoin_min` and syncs nothing. A run keeps the limit the groups
    were made with and says so when the file asks for another
    (`crates/ingest/src/follow.rs`, `engine_store.rs`),
  - `folder` in the file is a full path or starts with `~/`.

  The argument positions named above for `index_chain` are those of the LMDB
  command, which since #64 comes after `lmdb`.

  From #64, built on `m4`, but these mechanics are not confirmed yet, so they
  are not approved. Do not treat them as settled until they are:
  - what is typed wins over the file, and the file over the defaults,
  - a wrong file, unknown setting or bad value is refused with its line, and
    a run that takes settings from the file prints which,
  - an LMDB command from before, without `lmdb`, is stopped when its fourth
    argument is not a network or its folder holds an LMDB index, and the word
    `engine` in front is still accepted and means nothing,
  - the `toml` and `serde` dependencies of `ingest`.

  This list is closed. Anything else beyond the issue text needs a decision.
- The RAM limit is the one entered when the program starts (the memory
  argument of `index_chain`, or `memory_gb` in the config file). No code or
  doc treats a number such as 42 GB as fixed: it is only an example value.
  Standing rule, 2026-12-22, as interpreted.
- Every real sync is started by hand by a maintainer. Threads never sync from
  or benchmark against real peers, not even briefly. Tests use the fake peers
  and the regtest fixture. Decided on 2026-12-22.
- Ingest talks P2P through `BlockSource`, never RPC. RPC is only for the
  regtest dev scripts.
- Mainnet peers come only from the DNS seeds in Bitcoin Core's chainparams,
  no `addr` gossip, no other source. The seed operators are mostly Bitcoin
  Core developers, and that trust is accepted.
- Accepted gap: no merkle root check of blocks and no proof of work check of
  headers. Declined on purpose on 2026-12-21, postponed again on 2026-12-22
  as a known cost. Do not add either unasked. Until proof of work is checked,
  a peer that lies about its chain's work could make the follower replace up
  to the last 100 blocks. See `docs/Phase 2.md`, section 6.
- Before calling work done:
  `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`.
- Update the matching `docs/Phase *.md` in the same change as the code.
- Docs, issues, PR texts and commit messages name nobody. Write what was
  decided, or that a maintainer decision is needed. Commit trailers and
  signed comments are the exception. Decided on 2026-12-24.
- Commits carry no Claude attribution: no `Co-Authored-By` naming Claude and
  no session line. Each persona signs its own commits with its trailer:
  - `Co-Authored-By: Mr. Meeseeks <meeseeks@satoscope.invalid>` for code,
  - `Co-Authored-By: The Scribe <scribe@satoscope.invalid>` for docs,
  - `Co-Authored-By: Tech Priest <techpriest@satoscope.invalid>` for reviews
    (reviews are read-only, so this trailer is rare).

  Decided on 2026-12-21. History is not rewritten.
