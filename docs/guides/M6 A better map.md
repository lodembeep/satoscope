# M6 A better map (phase 4)

> How-to notes, not decisions. `CLAUDE.md`, `docs/Phase 4.md` and the GitHub issues win over this file. `OP_RETURN` is never indexed.

Goal of the milestone: a map that is easier to read and to follow. What each step does is in its issue: #88, #87, #89, #90, #83, #84, built in that order.

The code is in `crates/satoscope-ui/src`.

---

## #88 Zoom on Y

`Camera::zoom` already takes a factor across and one down. `map` in `ui.rs` passes 1.0 for down.

**Traps**

- egui turns Ctrl + wheel into `zoom_delta` and leaves the scroll delta at zero. Read both.
- The labels up the side come from `axes.rs`. They have to hold for any part of the height, not only the whole.

---

## #87 Follow a transaction

The walk through the whole chain exists: `ask_path` in `load.rs`, 500 transactions at most. `click` in `ui.rs` decides what a click does.

**Traps**

- `dots.wgsl`, `lines.wgsl` and `axes.rs` work out a dot's place the same way. A change in one goes in all three.
- A header's clock can be earlier than that of the block before. A path that never goes left cannot go by the clock alone.

---

## #89 Play mode

**Traps**

- The window draws again only when something happens. Ask for the next frame while it plays, and for a wake-up while it waits for the idle time.
- Move by the time the frame took, not by a step per frame.
- Read ahead of the camera. A frame never waits for the loader.

---

## #90 Rings

`ring_of` in `ui.rs` makes the width follow the fourth root of the count. For the area to follow the count, the width follows the square root.

---

## #83 Busy hours

The lines are drawn by `lines.rs` and `lines.wgsl`.

**Trap.** On an 8-bit surface a very faint line can round to nothing.

**Check** with pictures of three busy hours of 2013, before and after.

---

## #84 Dot sizes

With `a` in satoshi and `s` the smallest size: `s * (1 + 0.5 * clamp(log10(a / 100_000), 0, 6))`. That is `s` up to 0.001 BTC and `4 s` from 1,000 BTC.
