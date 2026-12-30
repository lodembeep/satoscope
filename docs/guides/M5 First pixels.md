# M5 First pixels (phase 4)

> How-to notes, not decisions. `CLAUDE.md`, `docs/Phase 4.md` and the GitHub issues win over this file. `OP_RETURN` is never indexed.

Goal of the milestone: the 2D map of the whole chain in `satoscope-ui`. What it shows and the order of its steps are in `docs/Phase 4.md`.

The GPU guides (M5 to M7) are written from design, not from tested code. Adjust them when reality disagrees.

**Versions.** egui-wgpu 0.38 is built on wgpu **30**, while the newest wgpu is 31. Use `wgpu = "30"`, `winit = "0.30"` and 0.38 for `egui`, `egui-wgpu` and `egui-winit`. Mixing versions gives type errors that make no sense ("expected `Device`, found `Device`").

---

## #38 The window

**Why.** The empty shell that everything else draws into.

**Steps**

1. Implement winit's `ApplicationHandler` on an `App` struct. Create the window in `resumed`, not in `main`.
2. Put everything GPU in one `Gpu` struct: surface, device, queue, config. `App` holds an `Option<Gpu>`, because it doesn't exist before `resumed`.
3. Wrap the window in `Arc`, so the surface can be `'static`.
4. wgpu setup is async. `pollster::block_on` is enough, no tokio here.
5. Each frame: clear the screen, draw, then draw egui on top.
6. Handle resize: reconfigure the surface.

**Traps**

- A window of size 0 (minimised) crashes the surface config. Skip it.
- Give egui the events first. If it used a click, the map must not.
- Nothing redraws unless you ask with `request_redraw()`.

---

## #39 Every transaction as a dot

**Why.** First real data on screen.

**Steps**

1. A loader thread owns the `Reader`, reads block by block and sends the dots over a channel.
2. Turn each transaction into a `#[repr(C)]` instance. x is its block's time, never earlier than the block before; y is a hash of its place (later replaced by the two time axes of `docs/Phase 4.md`, section 4).
3. Append to the vertex buffer. Keep the dots already there.
4. Draw with instancing: 4 corners per dot, rounded off in the fragment shader.

**Traps**

- Don't use the point primitive. Points are always 1 pixel.
- The window draws what has arrived and never waits for the loader.
- After a reorg the `Reader` gives an error until it is refreshed: load again.

---

## #40 Time axis, zoom and timeline

**Why.** x is time. Without pan and zoom it's just a picture.

**Steps**

1. Camera = centre and zoom, separate for x and y. Build a matrix with `glam`, put it in a uniform buffer.
2. Drag pans, wheel zooms.
3. Draw the axis labels with egui, from years down to hours, depending on the zoom.
4. The timeline at the bottom marks the part on screen and jumps where clicked.

**Traps**

- Zoom around the mouse, not the centre. Compute the world position under the cursor before and after, then correct.
- `f32` gets imprecise with big numbers such as timestamps. Send x relative to the view.
- Multiply by frame time for anything animated.

---

## #50 Click a dot

Picking is the nearest dot to the mouse, worked out on the processor (`Map::at`). The id buffer in the `#50` section of `M7 Click to trace.md` was not needed.

---

## #41 Size and colour

**Why.** Size is how you spot whales, colour is how you spot miners.

**Steps** (addresses mode)

1. Upload the tx count per dot, as `f32`.
2. Make the size grow with `log2(1 + value)`, between a min and a max.
3. Colour a dot by whether it was paid newly mined coins.

Sizing by link count, with its switch, was dropped (2026-12-30).

**Traps**

- Keep a minimum size of about 2 pixels, or small dots flicker.
- Draw big ones first, or they hide everything.

---

## #42 Saved map

**Why.** Opening the window should add only what is new, not work everything out again.

**Steps**

1. File = header (magic, format version, the last block held and its hash, counts), then the prepared data.
2. Load at start. If the header doesn't match the index, throw it away and rebuild.
3. Write to a temp file, then rename it over the old one. A crash never leaves half a file.

**Traps**

- Never key anything by GPU slot. Slots change.
- Leave the newest 100 blocks out: a reorg can change them.
