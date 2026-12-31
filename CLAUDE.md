# Satoscope

Bitcoin indexer and map, in Rust. The program, `satoscope`, reads blocks from
public peers over raw P2P, indexes which addresses each transaction links and
with what amounts, and looks an address up. The map is `satoscope-ui`, a program of its own.

## Hard rules

Settled decisions. Do not reopen them, ask about them, or plan around them.

- **`OP_RETURN` is never indexed.** An output whose script starts with
  `OP_RETURN` is not an address: no `addr_id`, no row in any table, no UTXO
  entry, not listed among a transaction's outputs.
- **Amounts and balances are stored** (2026-12-22). Fees and the amounts of
  `OP_RETURN` outputs are not. There is no migration: a folder the engine
  cannot read is refused (`docs/database-schema.md`).
- **No full node.** Satoscope never requires or suggests running a Bitcoin
  node. It syncs from public peers, and `seeds` is the only sync path. A
  single peer address is only a debugging option. The one node in the
  repository is the throwaway regtest fixture for dev tests
  (`docker-compose.yml`), and docs mention it only under "Dev tests (regtest
  fixture)". Never write "your node", "own node", "run bitcoind" or "pass your
  node's IP" in code, docs or replies (2026-12-21).

## Which document wins

When two disagree, the higher one wins:

1. What the user says now.
2. This file, and `docs/Phase 2.md`, section 9 (the approved mechanics).
3. `docs/database-schema.md`.
4. The GitHub issue being worked on.
5. `docs/Phase *.md` (what is built today, and in Phase 4 the map's plan).
6. `docs/guides/*.md` (how-to notes only, never a source of decisions).

A document that breaks a hard rule is fixed in the same change.

## Where things stand

- M5, the first map, is finished and on `main` (`0.5.0`, tag `v0.5.0`).
- M6, a better map, is being built on `m6` from the issues of its milestone.
  What is built is in `CHANGELOG.md`.
- 100,000 synced blocks are enough (2026-12-22), with no full syncs before the
  Mx milestone (2026-12-24). It is no limit to build for: the map works at any
  height (2026-12-29).

## Working here

- Do exactly what was asked. No extra mechanics, knobs or scenarios. Anything
  beyond the issue text needs a decision. Names and commands in issues are
  proposals: plan first.
- What was approved beyond the issues is in `docs/Phase 2.md`, section 9, and
  for the map in `docs/Phase 4.md`. What still waits for a yes or no is in
  `docs/Phase 3.md`, section 8, and `docs/Phase 4.md`, section 9, and is not
  settled.
- Every real sync is started by hand by a maintainer. Never sync from or
  benchmark against real peers, not even briefly. Tests use the fake peers and
  the regtest fixture (2026-12-22).
- Ingest talks P2P through `BlockSource`, never RPC. RPC is only for the
  regtest dev scripts.
- Mainnet peers come only from the DNS seeds in Bitcoin Core's chainparams: no
  `addr` gossip, no other source. Trusting the seed operators is accepted.
- The RAM limit is the one entered at start. No code or doc treats a figure
  such as 42 GB as fixed.
- Accepted gap: no merkle root check of blocks and no proof of work check of
  headers (`docs/Phase 2.md`, section 6). Do not add either unasked.
- Before calling work done:
  `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace`.
- Update the docs a change touches in the same change.
- Keep this file short. History and detail go in the docs.

## Git and writing

- A change that is reviewed and passes its tests is pushed to the branch of the
  milestone being built without asking, docs included (2026-12-29). Never to
  `main`, never with force, and no new branch or merge without asking.
- Docs, issues, PR texts and commit messages name nobody. Write what was
  decided, or that a maintainer decision is needed. Commit trailers and signed
  comments are the exception.
- Commits carry no Claude attribution: no `Co-Authored-By` naming Claude and
  no session line. Each persona signs its own commits:
  - `Co-Authored-By: Mr. Meeseeks <meeseeks@satoscope.invalid>` for code,
  - `Co-Authored-By: Necron Ferengi <necron@satoscope.invalid>` for the
    Necron's code,
  - `Co-Authored-By: Aun'Vael <aunvael@satoscope.invalid>` for UI code,
  - `Co-Authored-By: The Scribe <scribe@satoscope.invalid>` for docs,
  - `Co-Authored-By: Tech Priest <techpriest@satoscope.invalid>` for reviews.
- History is not rewritten.
