# M4 Queries live (phase 3)

> Written while the index was on LMDB, which was removed in M4 (#68). The
> storage engine (`docs/engine-file-formats.md`) is the only index, so what
> this file says about LMDB, `heed` and read transactions no longer applies.

> Built. What is built today is in `docs/Phase 3.md`.

> How-to notes, not decisions. `CLAUDE.md`, `docs/database-schema.md` and the GitHub issues win over this file. `OP_RETURN` is never indexed. Amounts and balances are stored from schema v4 on (approved on 2026-12-22, built on `m3`), see `CLAUDE.md`.

Goal of the milestone: ask about any address and get its life and its family tree, fast enough to feel instant.

Order: #31, #32, #33, #34, #35, #36. Pruning (#33) does not wait for #34: a dust floor reads the amounts that `links` stores from schema v4. #34 is only for what the index does not hold.

One rule for the whole milestone: a query reads through `engine::Reader` (`docs/engine-file-formats.md`, section 6.1), which takes no lock and never makes the ingester wait. Drop what it holds when the query ends, so that files a save replaced can go.

---

## #31 Lifeline query

**Why.** "Show me everything this address ever did" is the base of every click.

**Steps**

1. `threads` keys start with the `addr_id`, so one prefix scan gives every tx it appears in, in chain order.
2. For each one, read the `links` row to know its side: input, output or both.
3. Return an iterator, not a `Vec`.

Rough shape (not compiled yet):

```rust
pub fn lifeline<'t>(
    &self,
    rtxn: &'t RoTxn,
    addr_id: AddrId,
) -> heed::Result<impl Iterator<Item = Result<Appearance, QueryError>> + 't>
```

**For a cluster:** list its members from the reverse table (#27), open one scan per member, merge them with a `BinaryHeap` that always hands out the earliest.

**Traps**

- Two members of a cluster can share a tx. Hand it out once.
- A cluster with a million members can't have a million open scans. Use the cluster rollups there.

**Rust you learn:** the result borrows from the txn, so it can't outlive it. `'t` is how you tell the compiler.

**Done when** it streams an address with a huge history at constant memory.

---

## #32 Ancestry BFS

**Why.** The heart of the project: which addresses fed this one, and which ones did it feed.

**The walk goes from address to address.**

- **Ancestors:** for each tx in the address's thread where it is an output, the input addresses of that `links` row.
- **Inheritors:** for each tx where it is an input, the output addresses of that `links` row.

**Steps**

1. One `walk` function with a `VecDeque` of (address, hop) and a `HashSet` of visited addresses.
2. Pass the "give me the neighbours" step as a closure. One walk, two modes.
3. Stop at max hops. A coinbase has no inputs, so ancestors end there.
4. Return the nodes with their hop number, and the edges.

**Traps**

- Mark an address visited when you **push** it, not when you pop it, or the queue fills with duplicates.
- One busy address can have millions of txs: #33 handles it.

**Done when** both modes give the right answer on the fixture, checked by hand.

---

## #33 Pruning and truncation report

**Why.** One hop through an exchange touches millions of addresses. The walk must stop early and say so.

**Limits**

- **Fan-out cap:** at most N neighbours per tx or address.
- **Total cap:** at most M nodes for the whole walk.
- **Dust floor:** ignore flows below X sats. Each `links` row has the amount of each address, so this needs no fetch. Apply it last, on what survived the caps, so you decode as few rows as possible.

**Steps**

1. Put the limits in a `WalkLimits` struct with sane defaults.
2. Return `WalkResult { nodes, edges, truncation }`, where `truncation` says which limit hit, where, and how many were skipped.

**Traps**

- When you cap, always keep the same ones (first by position, or biggest). Otherwise the same click gives a different picture.
- Don't return a `bool`. "Was it cut" is useless without "where and how much".

**Done when** a walk from a huge cluster returns fast and reports what it left out.

---

## #34 Values on demand with LRU

**Why.** The index stores the amount of each address per transaction and its balance (schema v4), but no txids, scripts or the value of a single output. When you need one of those, fetch the block from a public peer and read it there.

**Steps**

1. Add a second small trait for random access, `fn block_at(&mut self, height) -> Block`. `BlockSource` only goes forward.
2. Look up the hash in `blocks`, fetch over P2P with the connection from #8.
3. Keep decoded blocks in an LRU (the `lru` crate) of `Arc<Block>`, behind a `Mutex`.
4. Details of a tx (txid, scriptPubKeys, the value of each output, the outpoints it spends): block at its height, tx at its index. Compute what you need and drop it, nothing goes back to disk.

**Traps**

- **Never hold the lock while fetching.** Lock, look, unlock. Fetch. Lock, insert, unlock.
- Two threads may fetch the same block at once. That's fine, it's only wasted work.
- A `RwLock` doesn't help: an LRU changes on every read.
- Size the cache in bytes, not blocks. A decoded block takes much more RAM than its size on disk.

**Rust you learn:** `Arc<Mutex<T>>`, keeping a lock short with a `{ }` scope.

**Done when** many threads query at once with no deadlock, and the hit rate is logged.

---

## #35 Highlight buffer output

**Why.** The GPU doesn't read Rust structs with `Vec`s in them. It wants flat bytes.

**Steps**

1. Define `HighlightNode` and `HighlightEdge` with `#[repr(C)]` and derive `Pod` and `Zeroable` from `bytemuck`.
2. Nodes: slot, hop number, flags. Edges: source slot, target slot, hop.
3. `bytemuck::cast_slice(&nodes)` gives you the bytes.

**Traps**

- Don't index GPU buffers by `addr_id`, ids are far too sparse. Give each visible node a `u32` slot and keep the slot to id table on the CPU.
- Alignment in WGSL isn't Rust's. A `vec3` takes 16 bytes. Stick to `u32`, `f32`, `vec2` and `vec4`, and add explicit padding fields.

**Done when** the layout is documented field by field, and a test checks sizes and offsets.

---

## #36 Bench: interactive-speed target

**Why.** "Feels fast" needs a number, or it will slowly rot.

**Steps**

1. Pick targets. A starting point: lifeline of 1000 txs under 10 ms, capped walk under 100 ms.
2. Write `criterion` benches for both on the fixture, plus a bigger generated chain.
3. Add a separate run against the mainnet index for a normal address, a busy one and an exchange.

**Traps**

- The first query reads from disk, the next from RAM. Report both. The first click is the one people feel.
- CI machines are noisy. Let CI only check that the benches run, and judge speed on your own machine.

**Done when** benches are in the repo and the mainnet numbers meet the target.
