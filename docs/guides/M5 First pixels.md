# M5 First pixels (phase 4)

> How-to notes, not decisions. `CLAUDE.md`, `docs/database-schema.md` and the GitHub issues win over this file. `OP_RETURN` is never indexed. Amounts and balances are stored from schema v4 on (approved on 2026-12-22, built on `m3`), see `CLAUDE.md`.

Goal of the milestone: a native window showing clusters on a time axis, on one card.

The GPU guides (M5 to M7) are written from design, not from tested code. Adjust them when reality disagrees.

**Versions.** egui-wgpu 0.38 is built on wgpu **30**, while the newest wgpu is 31. Use `wgpu = "30"`, `winit = "0.30"` and 0.38 for `egui`, `egui-wgpu` and `egui-winit`. Mixing versions gives type errors that make no sense ("expected `Device`, found `Device`").

---

## #37 Decision: WGSL only, or CUDA for heavy kernels

**Suggestion:** WGSL only.

- The 1080 Ti is a Pascal card. Nvidia's current guidance for Pascal is driver branch 580 and CUDA Toolkit 12.9, so CUDA would be a dead end from day one.
- One language and one API for compute and drawing. No copies between CUDA and Vulkan.
- Runs on any GPU, so your cousins don't need Nvidia.

**Check now:** that the render machine is on the 580 driver branch and stays there. Newer branches don't support the card.

**Done when** the choice is in the docs.

---

## #38 wgpu window with egui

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

**Done when** the window opens, resizes cleanly and shows an egui panel with the frame time.

---

## #39 Draw nodes from the rollup DBs

**Why.** First real data on screen.

**Steps**

1. Read one month of cluster rollups (key starts with the bucket, so it's one scan).
2. Turn each into a `#[repr(C)]` instance: x, y, size, flags. For now y is a hash of the id, spread over the height.
3. Upload it once into a vertex buffer.
4. Draw with instancing: 4 corners per node, one instance per cluster. Round it off in the fragment shader.

**Traps**

- Don't use the point primitive. Points are always 1 pixel.
- A cluster that did nothing this month has no rollup row, and a sleeping whale is exactly what you want to see. Find it by its first seen and last active blocks (#23).
- Load the data before the first frame or on another thread, never inside the frame.

**Done when** a month of clusters is on screen.

---

## #40 Time axis and camera

**Why.** x is time. Without pan and zoom it's just a picture.

**Steps**

1. Camera = centre and zoom, separate for x and y. Build a matrix with `glam`, put it in a uniform buffer.
2. Drag pans, wheel zooms.
3. Draw the axis labels with egui: years, months or days, depending on the zoom.

**Traps**

- Zoom around the mouse, not the centre. Compute the world position under the cursor before and after, then correct.
- `f32` gets imprecise with big numbers such as timestamps. Store x relative to the window's first bucket.
- Multiply by frame time for anything animated.

**Done when** pan and zoom feel smooth and the labels are right at every zoom.

---

## #41 Node sizing and miner tint

**Why.** Size is how you spot whales, colour is how you spot miners.

**Steps**

1. Upload tx count and link count per node, as `f32`.
2. A uniform says which one to use. The shader computes the size: `log2(1 + value)`, scaled between a min and a max.
3. Use the miner bit (#26) to pick the colour.
4. An egui toggle changes the uniform only.

**Traps**

- Do the log in the shader. Then switching is instant, with no new upload.
- Keep a minimum size of about 2 pixels, or small nodes flicker.
- Draw big ones first, or they hide everything.

**Done when** the toggle switches live without a hiccup.

---

## #42 Position cache on disk

**Why.** Layout takes time, and a map that changes at every launch is useless: you can't learn where things are.

**Steps**

1. File = header (magic, format version, fingerprint of the cluster data, count), then `(cluster_id, y)` pairs.
2. Load at start. If the header doesn't match, throw it away and recompute.
3. Write to a temp file, then rename it over the old one. A crash never leaves half a file.

**Traps**

- Key by cluster id, never by GPU slot. Slots change.
- After reclustering some ids vanish. Keep the positions that still exist, and place new clusters near their neighbours.

**Done when** a relaunch shows the same map at once.
