# M6 Dual GPU (phase 4)

> Written while the index was on LMDB, which was removed in M4 (#68). The
> storage engine (`docs/engine-file-formats.md`) is the only index, so what
> this file says about LMDB, `heed` and read transactions no longer applies.

> How-to notes, not decisions. `CLAUDE.md`, `docs/database-schema.md` and the GitHub issues win over this file. `OP_RETURN` is never indexed. Amounts and balances are stored from schema v4 on (approved on 2026-12-22, built in M3), see `CLAUDE.md`.

Goal of the milestone: the whole history, smooth, within 11 GB per card. Then find out if the second card is worth it.

Order: #43, #45, #44, #46, #47, then #48 only if #47 says yes, #49.

---

## #43 Force layout in WGSL compute

**Why.** Clusters that trade should sit near each other. x is fixed by time, so only y moves.

**Steps**

1. Two position buffers. Read from A, write to B, swap. Never read and write the same one.
2. Each pass, per node: pull towards neighbours along edges, push away from nodes close by, a weak pull to the centre.
3. Cool down: smaller steps over time, stop when nothing moves.
4. Run a few passes per frame so you can watch it settle.

**Traps**

- Every node against every node dies at around 100k nodes. Since x is fixed, sort by x and only push against the ones next to you.
- Clamp the distance in the push, or two nodes on the same spot give infinity, then NaN, then an empty screen.
- A dispatch is limited to 65,535 workgroups per dimension. With `@workgroup_size(64)` that's about 4 million nodes, beyond that use two dimensions.
- The default wgpu limits are low for buffers. Ask for the adapter's real limits when creating the device.
- Start from fixed positions (hash of the id), not random ones, so a run can be repeated.

**Done when** a month of clusters settles into something readable, twice the same way.

---

## #44 Stream the visible window

**Why.** The full history doesn't fit in VRAM. Load what's on screen, drop what isn't.

**Steps**

1. Cut time into chunks (one month at the current level).
2. Each frame, list the chunks needed: visible ones plus one on each side.
3. A worker thread reads them from the index and sends ready bytes over a channel.
4. The render thread uploads a limited number of MB per frame.
5. Over budget? Evict the chunk you haven't seen for longest.

**Traps**

- Allocate one big buffer with slots and reuse them. Creating buffers while panning causes stutter.
- Draw what you have. A chunk that isn't there yet fades in later, the frame never waits.
- One read txn per chunk, then drop it.

**Done when** panning across years never drops a frame.

---

## #45 Level of detail

**Why.** Not optional. It's what keeps memory bounded.

**Steps**

1. Choose the level from how many pixels one bucket takes: year, month, week, day.
2. Zoomed out: clusters above a minimum tx count, coarse buckets. Zoomed in: addresses.
3. Merge what's too small to see into one "rest" node per bucket, so totals stay honest.
4. Fade between two levels instead of jumping.

**Traps**

- Different thresholds for going in and out, or it flickers right at the limit.
- Set a hard node budget (say 2 million) and raise the minimum tx count until you're under it.
- Keep y the same across levels, or zooming feels like teleporting.

**Done when** VRAM use stays under the budget at every zoom. Show it in the egui panel.

---

## #46 Time slider

**Why.** Scrubbing from genesis to today is the whole show.

**Steps**

1. The slider sets one number, time T, in a uniform.
2. The shader hides nodes with `first_seen > T` and fades the others by the time since their last activity before T.
3. Last activity at T comes from the rollup buckets: the latest one up to T with a row for that cluster.
4. Add a play button with a speed.

**Traps**

- Rollups only exist for buckets with activity. No row means "still quiet, keep fading", not "gone".
- Scrubbing backward can't reuse the newest activity. Look it up again for the new T.

**Done when** the full scrub works at cluster level.

---

## #47 Spike: one card vs cross-GPU copy cost

**Why.** With two cards in wgpu, data goes card 1 to RAM to card 2. That copy may cost more than the second card saves. Measure before building.

**Steps**

1. Baseline: layout and drawing on one card. Use timestamp queries (`TIMESTAMP_QUERY` feature) for real GPU time.
2. A tiny program: write N MB on card A, read back, upload to card B. Time it for 1, 8, 32 and 128 MB.
3. Compare with what actually crosses per frame. Positions are 4 bytes per node, so 2 million nodes is 8 MB.

**Traps**

- `Instant::now()` around a submit measures nothing, the GPU works later.
- Always `--release`, with vsync off.
- Check the PCIe link of both slots with `nvidia-smi -q`. The second one is often slower.

**Done when** the numbers are in the issue with a clear go or no-go. A no-go is a good result: it saves you #48.

---

## #48 Device split: compute card and render card

**Only if #47 says go.**

**Why.** Layout on one card, drawing on the other, so a heavy layout never slows the picture.

**Steps**

1. List the adapters. The one your monitor is plugged into draws, the other computes.
2. One device and queue per card. Nothing is shared: each has its own buffers and pipelines.
3. The compute card runs on its own thread: layout passes, read back the positions, send them over a channel.
4. The render card uploads the newest positions and blends from the previous ones, so it looks smooth even at 10 updates per second.

**Traps**

- Both cards have the same name. Tell them apart by what can present to the surface, not by name.
- Use two or three readback buffers in rotation. `map_async` on a single one makes you wait.
- Keep the single card path working. Not every machine has two cards.

**Done when** the frame time beats the one card baseline from #47.

---

## #49 Test: smooth scrub at cluster level

**Steps**

1. Script the scrub: genesis to tip in 30 seconds, no mouse.
2. Record every frame time. Report the average, the 99th percentile and the worst one.
3. Do it at three zoom levels, on the mainnet index.

**Target to start from:** 99% of frames under 16.6 ms, none over 50.

**Trap.** The average hides stutter. The worst frames are what you see.

**Done when** it passes, with numbers and hardware noted in the issue.
