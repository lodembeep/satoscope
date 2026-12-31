# M6 A better map (phase 4)

> How-to notes, not decisions. `CLAUDE.md`, `docs/Phase 4.md` and the GitHub issues win over this file. `OP_RETURN` is never indexed.

Goal of the milestone: a map that is easier to read and to follow. What each step does is in its issue: #88, #87, #80, #89, #90, #83, #84, built in that order.

The code is in `crates/satoscope-ui/src`.

---

## #88 Zoom on Y

Built: `CHANGELOG.md`, 0.6.0.

---

## #87 Follow a transaction

Built: `CHANGELOG.md`, 0.6.0.

---

## #80 Lock the scope

`fold_level` in `ui.rs` picks rings or dots, and their period. Today the lock holds the two axes of the dots (`lock`), and keeps dots only while a scope has room for them (`SCOPE_TXS`).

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
