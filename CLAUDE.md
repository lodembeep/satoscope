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
  address per transaction, `threads` the balance after it, the unspent coins
  the value of each one, and the coin log the value of each spent coin. There
  is no separate balance table. Fees and the amounts of `OP_RETURN` outputs
  are not stored. The detail is in `docs/database-schema.md`. Schema v4 is
  approved, built and reviewed. There is no migration: a folder the engine
  cannot read is refused.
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
2. This file, and `docs/Phase 2.md`, section 9 (the approved mechanics).
3. `docs/database-schema.md` (schema v4, approved, reviewed and on `main`
   since pull request #61).
4. The GitHub issue being worked on.
5. `docs/Phase *.md` (what is built today).
6. `docs/guides/*.md` (how-to notes only, never a source of decisions).

If you find a document that breaks a hard rule, follow the rule and fix the
document in the same change.

## Where things stand

- On `main` since pull request #61 (M3, tag `v0.3.0`): schema v4, the storage
  engine, counts for days, weeks, months and years (#23, #24), miner tags
  (#26), the links between addresses per day (#25), and the address groups
  with the CoinJoin rule and their daily counts (#27 to #29). A sync resumes
  after a crash (#13), parses in parallel (#14), follows the tip (#16) and
  rolls back a reorg of up to 100 blocks (#15, #19).
  `docs/Phase 2.md` describes all of it.
- M4 is being built on `m4` (pull request #67). In so far: the version (#65),
  the config file (#64), the first step of #63, the removal of LMDB (#68) and
  the queries (#31 to #36) with the command `query`, in `docs/Phase 3.md`.
  They were not timed on mainnet data yet.
- Build order: a fast and solid sync with minimal data first. Range and fast
  scan modes and other toggles come after.
- Decided on 2026-12-22: 100,000 blocks are enough, so a full mainnet sync is
  no longer the goal. Decided on 2026-12-24: no full syncs before the Mx
  milestone.
- The goal of M4, decided on 2026-12-23: by the end of M4 the project is built
  properly and used as a real command line program, before M5 starts on
  pixels. It is planned in #66, which ties together #64 (a config file), #65
  (versioning) and the queries. The names and commands in those issues are
  proposals: plan first, and they need a maintainer decision.

## Working here

- Do exactly what was asked. No extra mechanics, knobs or scenarios. Anything
  beyond the issue text needs a decision. What was approved beyond it is a
  closed list in `docs/Phase 2.md`, section 9.
- Built, but still waiting for a yes or no. These are not approved, so do not
  treat them as settled. The detail is in `docs/Phase 2.md`, section 9:
  - #25: day edges written in slices, and what counts as a self link,
  - #27 to #29: when the grouping runs and its memory check, the likely
    CoinJoin rule, the group day counts,
  - the slow peer fix: how speed is measured, chunk lengths, replacing slow
    peers, helpers and resting addresses,
  - the 100 peers: the peers setting and its cap, the blocks held ahead and
    the wait for room, the fewer-downloads line,
  - the engine (#59): the speed shown and `hash_store`,
  - the config file (#64): what wins, how a wrong file is refused, the old
    word `engine`, and the `toml` and `serde` dependencies,
  - the queries (#31 to #36): the choices in `docs/Phase 3.md`, section 8.
- `index_chain` indexes into an engine folder, the only index: LMDB was
  removed in M4 (decided on 2026-12-24, #68). Settings are in
  `~/.config/satoscope/satoscope.toml`, which is only ever read.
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
