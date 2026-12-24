# M7 Click to trace (phase 4)

> How-to notes, not decisions. `CLAUDE.md`, `docs/database-schema.md` and the GitHub issues win over this file. `OP_RETURN` is never indexed. Amounts and balances are stored from schema v4 on (approved on 2026-12-22, built on `m3`), see `CLAUDE.md`.

Goal of the milestone: click any node, see its life and its family light up.

Order: #50, #51, #52, #53, #54, #55.

---

## #50 Id buffer picking

**Why.** You need to know which node is under the mouse, out of millions, without searching on the CPU.

**Idea.** Draw the scene a second time into a hidden `R32Uint` texture, writing the node's slot instead of a colour. Read the pixel under the cursor.

**Steps**

1. Add the hidden texture, same size as the window. Recreate it on resize.
2. Same vertices as the normal pass, a fragment shader that outputs `slot + 1`. 0 means nothing.
3. On click, copy a small square around the cursor (say 5 by 5 pixels) into a buffer.
4. `map_async` it, and pick the id nearest to the cursor when it arrives, a frame or two later.

**Traps**

- No blending and no multisampling on this texture. Mixed ids are nonsense.
- `bytes_per_row` must be a multiple of 256, even for 5 pixels.
- Only draw this pass on frames where someone clicked.
- Turn the slot into an id with the table **of that frame**. Slots may have moved since.
- On scaled displays, make sure the mouse position is in physical pixels.

**Done when** a click returns the right id, on tiny nodes and overlapping ones too.

---

## #51 Query thread and render loop

**Why.** A walk can take 100 ms. A frame has 16.

**Steps**

1. One worker thread with its own access to the index. It waits on a channel of requests.
2. Every request carries a number that goes up by one each time.
3. The worker sends results back, and wakes the window with winit's `EventLoopProxy`.
4. The render loop checks with `try_recv`, never `recv`.
5. A result with an old number is thrown away.

**Cancelling.** Share the latest number as an `AtomicU64`. The walk compares it every few hundred nodes and stops if it's outdated.

**Traps**

- If three requests are waiting, only the last one matters. Drain the channel before starting.
- A read txn per request. Don't keep one for the life of the thread.
- A panic in the worker must show up on screen, not just go quiet.

**Rust you learn:** splitting an app into parts that own their data and talk through messages.

**Done when** an artificial 2 second query doesn't drop a single frame.

---

## #52 Click lights up lifeline and ancestry

**Why.** The moment the whole project was built for.

**Steps**

1. Click, slot, id (#50).
2. Send a request: id, mode, hops, limits (#51).
3. The worker runs the lifeline (#31) and the walk (#32, #33), and packs the result (#35).
4. Upload the highlight buffers. Dim everything else, brighten the trace, colour by hop.
5. Show the details in an egui panel: address, first seen, last active, tx count.

**Traps**

- The trace will contain nodes that aren't loaded, because of time or level of detail. Draw them from the highlight buffer itself.
- In cluster view, a click means the cluster. Walk its members under the same caps.
- Escape, or a click on nothing, clears it.

**Done when** a click on any node shows its trace.

---

## #53 Controls: mode and max hops

**Steps**

1. An egui panel: ancestors, inheritors or both, a slider for max hops (1 to 20), the dust floor.
2. Keep the values in one `WalkSettings` struct with `PartialEq`.
3. Each frame, compare with the settings of the last request. Different means send a new one.

**Traps**

- Dragging the slider fires every frame. Wait until it's released, or for 150 ms of calm.
- Keep the old trace on screen until the new one arrives, or it flashes.

**Done when** changing a control updates the trace by itself.

---

## #54 Truncation indicator

**Why.** A cut trace that looks complete is a lie.

**Steps**

1. Use the `truncation` from #33.
2. In the panel, say it in words: "Stopped at 5,000 nodes, 1.2M more not shown".
3. On the map, mark the nodes where it was cut (a dashed ring or a "+").
4. Clicking that mark starts a new walk from there.

**Done when** nobody can mistake a cut trace for a full one.

---

## #55 Test: click-to-highlight on any node

**Steps**

1. Automated: pick 1000 random nodes over all levels, put the camera on each, pick at its position, check the id comes back.
2. For 50 of them run the full trace, and compare it with a direct call to the query crate.
3. By hand: a miner from 2009, an exchange, an address seen in a single tx, a CoinJoin.

**Trap.** A node can be covered by a bigger one. Count that as fine if the returned node really is on top.

**Done when** all pass at every level of detail.

---

# Backlog

## #56 Decision: Ethereum, revisit after M7

Leave it alone until M7 is done.

When you get there, ask first what would be reused. Ethereum has accounts instead of coins, so the sync UTXO map and the input side of `links` don't fit: there is no coin to trace back to an address. The rollups, the clusters as a concept and the whole map could carry over. The ancestry walk would mean something else.

**Done when** there's a yes or a no, with one paragraph of reasons.
