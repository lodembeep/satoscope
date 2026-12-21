# M4 Queries live (phase 3)

Goal of the milestone: ask about any address and get its life and its family tree, fast enough to feel instant.

Order: #31, #32, #34, #33, #35, #36. Values (#34) come before pruning (#33), because a dust floor needs amounts.

One rule for the whole milestone: open a read txn per query and drop it when the query ends. A forgotten read txn makes the LMDB file grow while the ingester runs.

---

## #31 Lifeline query

**Why.** "Show me everything this address ever held" is the base of every click.

**Steps**

1. `addr_out` keys start with the `addr_id`, so one prefix scan gives every coin, in order of birth.
2. Decode each row into a struct: where it was born, where it was spent (if it was).
3. Return an iterator, not a `Vec`.

Rough shape (not compiled yet):

```rust
pub fn lifeline<'t>(
    &self,
    rtxn: &'t RoTxn,
    addr_id: AddrId,
) -> heed::Result<impl Iterator<Item = Result<Coin, QueryError>> + 't>
```

**For a cluster:** list its members from the reverse table (#27), open one scan per member, merge them with a `BinaryHeap` that always hands out the earliest.

**Traps**

- Births come out in time order, spends don't. Document it and let the caller sort if it wants one timeline.
- A cluster with a million members can't have a million open scans. Use the cluster rollups there.

**Rust you learn:** the result borrows from the txn, so it can't outlive it. `'t` is how you tell the compiler.

**Done when** it streams an address with a huge history at constant memory.

---

## #32 Ancestry BFS

**Why.** The heart of the project: where did these coins come from, and where did they go.

**One hop is one tx.**

- **Ancestors:** take the tx that created the coin, read its `tx_edges` inputs. Each input is the `addr_out` key of an older coin. Go to the tx that created that one.
- **Inheritors:** take the coin's `spent_at`, read that tx's `tx_edges` outputs. Each output position gives you the next `addr_out` key. Read it, follow its `spent_at`.

**Steps**

1. One `walk` function with a `VecDeque` of (tx position, hop) and a `HashSet` of visited txs.
2. Pass the "give me the neighbours" step as a closure. One walk, two modes.
3. Stop at max hops, at a coinbase (no inputs), or at an unspent coin.
4. Return the nodes with their hop number, and the edges.

**Traps**

- Mark a tx visited when you **push** it, not when you pop it, or the queue fills with duplicates.
- No looking up by txid anywhere. If you need the `tx` table here, something is off.
- Starting from an address means starting from all its coins. That can already be a lot: #33 handles it.

**Done when** both modes give the right answer on the fixture, checked by hand, including the spend inside one block.

---

## #33 Pruning and truncation report

**Why.** One hop through an exchange touches millions of addresses. The walk must stop early and say so.

**Limits**

- **Fan-out cap:** at most N neighbours per tx or address.
- **Total cap:** at most M nodes for the whole walk.
- **Dust floor:** ignore flows below X sats. The index has no values, so this needs #34. Apply it last, on what survived the caps, or you'll fetch thousands of blocks.

**Steps**

1. Put the limits in a `WalkLimits` struct with sane defaults.
2. Return `WalkResult { nodes, edges, truncation }`, where `truncation` says which limit hit, where, and how many were skipped.

**Traps**

- When you cap, always keep the same ones (first by position, or biggest). Otherwise the same click gives a different picture.
- Don't return a `bool`. "Was it cut" is useless without "where and how much".

**Done when** a walk from a huge cluster returns fast and reports what it left out.

---

## #34 Values on demand with LRU

**Why.** The index stores no amounts. When you need one, fetch the block from the node and read it there.

**Steps**

1. Add a second small trait for random access, `fn block_at(&mut self, height) -> Block`. `BlockSource` only goes forward.
2. Look up the hash in `blocks`, fetch over P2P with the connection from #8.
3. Keep decoded blocks in an LRU (the `lru` crate) of `Arc<Block>`, behind a `Mutex`.
4. Amount of a coin: block at its height, tx at its index, output at its vout.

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

- WGSL has no `u64`, so an `addr_id` doesn't fit. Give each visible node a `u32` slot and keep the slot to id table on the CPU.
- Alignment in WGSL isn't Rust's. A `vec3` takes 16 bytes. Stick to `u32`, `f32`, `vec2` and `vec4`, and add explicit padding fields.

**Done when** the layout is documented field by field, and a test checks sizes and offsets.

---

## #36 Bench: interactive-speed target

**Why.** "Feels fast" needs a number, or it will slowly rot.

**Steps**

1. Pick targets. A starting point: lifeline of 1000 coins under 10 ms, capped walk under 100 ms.
2. Write `criterion` benches for both on the fixture, plus a bigger generated chain.
3. Add a separate run against the mainnet index for a normal address, a busy one and an exchange.

**Traps**

- The first query reads from disk, the next from RAM. Report both. The first click is the one people feel.
- CI machines are noisy. Let CI only check that the benches run, and judge speed on your own machine.

**Done when** benches are in the repo and the mainnet numbers meet the target.
