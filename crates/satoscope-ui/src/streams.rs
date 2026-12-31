//! The addresses mode: a row through time for each address, and a bar for
//! each transaction that joins the rows of those it spends from and pays.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, pos2, vec2};

use crate::address::{GOLD, MINED};
use crate::axis::{date, ticks};
use crate::camera::{Camera, Size};
use crate::coins::At;
use crate::fold::grouped;
use crate::rows::{self, Flow, Row};
use crate::ui::{self, LABEL_GAP, Shown, ZOOM_PER_POINT};

/// How wide the names are, in points.
const NAMES: f32 = 170.0;

/// How tall one row is, in points.
const ROW: f32 = 56.0;

/// The room for the line that says how to read it, above the rows.
const TOP: f32 = 30.0;

/// The room for the dates and what is left out, under the rows.
const BOTTOM: f32 = 40.0;

/// How near a bar the mouse points at it, in points.
const NEAR: f32 = 4.0;

/// The colour of a stream.
const STREAM: Color32 = Color32::from_rgb(122, 196, 242);

const WHITE: Color32 = Color32::from_rgb(235, 247, 255);

/// Behind the map, so that a hollow end hides its bar.
const HOLLOW: Color32 = Color32::from_rgb(19, 20, 23);

/// What the window holds for the addresses mode.
#[derive(Debug, Default)]
pub struct Streams {
    /// The addresses of the transactions of the blocks `held`, in chain order.
    flows: Vec<Flow>,
    held: Range<u32>,
    asked: Option<Range<u32>>,
    /// The balance of an address after each of its transactions.
    history: HashMap<u32, Vec<(At, u64)>>,
    /// Those of them that were paid newly mined coins.
    miners: HashSet<u32>,
    /// The ids whose history is as new as the blocks.
    fresh: HashSet<u32>,
    /// The ids of the last ask for histories.
    wanted: Vec<u32>,
    /// How far down the rows are scrolled, in points.
    scroll: f32,
}

impl Streams {
    /// Takes in the addresses of the transactions of `blocks`.
    pub(crate) fn take_flows(&mut self, blocks: Range<u32>, txs: Vec<Flow>) {
        if self.asked.as_ref() == Some(&blocks) {
            self.asked = None;
        }
        self.held = blocks;
        self.flows = txs;
    }

    /// Takes in the balances of an address.
    pub(crate) fn take_history(&mut self, id: u32, steps: Vec<(At, u64)>) {
        // A coinbase is the first transaction of its block.
        let befores = std::iter::once(0).chain(steps.iter().map(|&(_, after)| after));
        let mined = befores
            .zip(&steps)
            .any(|(before, &((_, tx), after))| tx == 0 && after > before);
        if mined {
            self.miners.insert(id);
        } else {
            self.miners.remove(&id);
        }
        self.history.insert(id, steps);
        self.fresh.insert(id);
    }

    /// New blocks arrived: the balances are asked for again.
    pub(crate) fn stale(&mut self) {
        self.fresh.clear();
        self.wanted.clear();
    }

    /// The blocks to ask for, so that those of `need` are held, in a chain of
    /// `chain` blocks: half as many more on each side. `None` while what is
    /// held or asked has them.
    fn wants(&mut self, need: Range<u32>, chain: u32) -> Option<Range<u32>> {
        if need.is_empty() {
            return None;
        }
        let has = |held: &Range<u32>| held.start <= need.start && need.end <= held.end;
        if has(&self.held) || self.asked.as_ref().is_some_and(has) {
            return None;
        }
        let half = u32::try_from(need.len() / 2).unwrap_or(u32::MAX);
        let wide = need.start.saturating_sub(half)..need.end.saturating_add(half).min(chain);
        self.asked = Some(wide.clone());

        Some(wide)
    }

    /// True while the addresses asked for, of the blocks `need`, have not
    /// come.
    pub(crate) fn lacks(&self, need: Range<u32>) -> bool {
        let has = self.held.start <= need.start && need.end <= self.held.end;

        !need.is_empty() && self.asked.is_some() && !has
    }

    /// How many of `ids` have their balances.
    pub(crate) fn come(&self, ids: &[u32]) -> usize {
        ids.iter()
            .filter(|id| self.history.contains_key(id))
            .count()
    }

    /// The ids of `shown` to ask the history of, when one is not asked for
    /// yet: all that have none, as an ask replaces the one before.
    fn missing(&mut self, shown: &[u32]) -> Option<Vec<u32>> {
        let missing: Vec<u32> = shown
            .iter()
            .copied()
            .filter(|id| !self.fresh.contains(id))
            .collect();
        if missing.iter().all(|id| self.wanted.contains(id)) {
            return None;
        }
        self.wanted.clone_from(&missing);

        Some(missing)
    }
}

/// A part of a stream: from a time to a time it holds this much.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Part {
    from: f64,
    to: f64,
    balance: u64,
}

/// The most transactions to a column for each to have a part of its own.
const EACH: usize = 4;

/// The parts of a stream between two times, from the balance after each of its
/// transactions, in chain order. `when` tells the time of one. With many more
/// of them than the `columns` it is drawn over, a part is a column.
fn parts(
    steps: &[(At, u64)],
    when: impl Fn(At) -> f64,
    (from, to): (f64, f64),
    columns: usize,
) -> Vec<Part> {
    let first = steps.partition_point(|&(at, _)| when(at) < from);
    let end = steps.partition_point(|&(at, _)| when(at) <= to);
    if end - first > EACH * columns {
        return sampled(steps, when, (from, to), columns, first..end);
    }
    let mut balance = first.checked_sub(1).map_or(0, |before| steps[before].1);
    let mut start = from;
    let mut parts = Vec::new();
    for &(at, after) in &steps[first..end] {
        let time = when(at);
        parts.push(Part {
            from: start,
            to: time,
            balance,
        });
        (start, balance) = (time, after);
    }
    parts.push(Part {
        from: start,
        to,
        balance,
    });
    parts.retain(|part| part.balance > 0);

    parts
}

/// The parts of a very busy stream, a column each, without walking through its
/// transactions `within` the view. A column holds the most seen on the way
/// into it, after its first few and after its last.
#[allow(clippy::cast_precision_loss)]
fn sampled(
    steps: &[(At, u64)],
    when: impl Fn(At) -> f64,
    (from, to): (f64, f64),
    columns: usize,
    within: Range<usize>,
) -> Vec<Part> {
    let wide = (to - from) / columns as f64;
    let mut low = within.start;
    let mut parts = Vec::new();
    for column in 0..columns {
        let start = from + wide * column as f64;
        let until = if column + 1 == columns {
            to
        } else {
            start + wide
        };
        let high = low + steps[low..within.end].partition_point(|&(at, _)| when(at) <= until);
        let mut balance = low.checked_sub(1).map_or(0, |before| steps[before].1);
        // Neighbours, as what comes and goes at once takes turns.
        let ends = steps[low..high].iter().take(EACH);
        for &(_, after) in ends.chain(steps[low..high].last()) {
            balance = balance.max(after);
        }
        parts.push(Part {
            from: start,
            to: until,
            balance,
        });
        low = high;
    }
    parts.retain(|part| part.balance > 0);

    parts
}

/// Where the parts of a stream are drawn across, with `x` telling where a
/// time is: from, to and the balance. One under a point wide joins the next,
/// unless nothing was held for a while between them.
fn runs(parts: &[Part], x: impl Fn(f64) -> f32) -> Vec<(f32, f32, u64)> {
    let mut runs = Vec::new();
    let (mut start, mut reached) = (0.0, f32::NEG_INFINITY);
    for part in parts {
        let (from, to) = (x(part.from), x(part.to));
        if from - reached >= 1.0 {
            start = from;
        }
        if to - start >= 1.0 {
            runs.push((start, to, part.balance));
            start = to;
        }
        reached = to;
    }

    runs
}

/// How thick a stream that holds `balance` satoshis is, in points.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn thickness(balance: u64) -> f32 {
    let bitcoins = balance as f64 / 1e8;

    (2.0 + 2.5 * (1.0 + bitcoins).log10()).min(16.0) as f32
}

/// A transaction as a bar: the places of the rows it joins.
struct Bar {
    at: At,
    x: f32,
    /// For each row, in order: whether it paid, and whether it was paid.
    ends: Vec<(usize, bool, bool)>,
}

impl Bar {
    fn new(flow: &Flow, x: f32, places: &HashMap<u32, usize>) -> Option<Self> {
        let paid = flow
            .inputs
            .iter()
            .map(|&(id, _)| (id, true, false))
            .chain(flow.outputs.iter().map(|&(id, _)| (id, false, true)));
        let mut ends: Vec<(usize, bool, bool)> = paid
            .filter_map(|(id, from, to)| Some((*places.get(&id)?, from, to)))
            .collect();
        ends.sort_unstable();
        // One end for each row.
        ends.dedup_by(|next, kept| {
            if next.0 != kept.0 {
                return false;
            }
            kept.1 |= next.1;
            kept.2 |= next.2;
            true
        });

        (!ends.is_empty()).then_some(Self {
            at: flow.at,
            x,
            ends,
        })
    }

    /// The places of its top and bottom rows.
    fn span(&self) -> (usize, usize) {
        let place = |end: Option<&(usize, bool, bool)>| end.map_or(0, |end| end.0);

        (place(self.ends.first()), place(self.ends.last()))
    }
}

/// The frame's measures: where the rows stand.
#[derive(Clone, Copy)]
struct Grid {
    /// Where streams and bars go.
    plot: Rect,
    scroll: f32,
}

impl Grid {
    #[allow(clippy::cast_precision_loss)]
    fn y(self, row: usize) -> f32 {
        self.plot.min.y + row as f32 * ROW + ROW / 2.0 - self.scroll
    }

    /// The rows on screen, of `rows`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn seen(self, rows: usize) -> Range<usize> {
        let first = (self.scroll / ROW) as usize;
        let end = ((self.scroll + self.plot.height()) / ROW).ceil() as usize;

        first.min(rows)..end.min(rows)
    }

    /// The row at a height on screen.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn row(self, y: f32, rows: usize) -> Option<usize> {
        let row = ((y - self.plot.min.y + self.scroll) / ROW) as usize;

        (self.plot.y_range().contains(y) && row < rows).then_some(row)
    }
}

/// Where a time is across the plot.
#[allow(clippy::cast_possible_truncation)]
fn across(camera: &Camera, plot: Rect, time: f64) -> f32 {
    let size = Size {
        width: f64::from(plot.width()),
        height: f64::from(plot.height()),
    };

    plot.min.x + camera.x(time, size) as f32
}

/// The ids that have a row before the others: the searched address, then those
/// of the pinned transaction.
fn kept(shown: &Shown) -> Vec<u32> {
    let mut kept: Vec<u32> = shown.addresses.searched().into_iter().collect();
    kept.extend(shown.addresses.card_ids());

    kept
}

/// The rows, and a bar for each transaction between the two times. With
/// `folded` there are too many to read, and only the kept addresses have rows.
fn lay(shown: &Shown, left: f64, span: f64, folded: bool) -> (Vec<Row>, &[Flow]) {
    let kept = kept(shown);
    if folded {
        return (rows::rows(&[], &kept), &[]);
    }
    let flows = &shown.streams.flows;
    let when = |at: At| {
        shown.map.dot(at.0, at.1).map_or(f64::INFINITY, |dot| {
            f64::from(dot.time) + f64::from(dot.offset)
        })
    };
    let first = flows.partition_point(|flow| when(flow.at) < left);
    let end = flows.partition_point(|flow| when(flow.at) <= left + span);
    let flows = &flows[first..end];

    (rows::rows(flows, &kept), flows)
}

/// The streams of the rows on screen.
#[allow(clippy::cast_possible_truncation)]
fn streams(painter: &egui::Painter, shown: &Shown, camera: &Camera, grid: Grid, rows: &[Row]) {
    let (left, span) = camera.times();
    let searched = shown.addresses.searched();
    let when = |at: At| {
        shown.map.dot(at.0, at.1).map_or(f64::INFINITY, |dot| {
            f64::from(dot.time) + f64::from(dot.offset)
        })
    };
    for place in grid.seen(rows.len()) {
        let y = grid.y(place);
        painter.hline(
            grid.plot.x_range(),
            y,
            Stroke::new(1.0, Color32::from_white_alpha(16)),
        );
        let id = rows[place].id;
        let Some(steps) = shown.streams.history.get(&id) else {
            continue;
        };
        let colour = if searched == Some(id) {
            GOLD.gamma_multiply(0.6)
        } else {
            STREAM.gamma_multiply(0.4)
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let columns = grid.plot.width().max(1.0) as usize;
        let parts = parts(steps, when, (left, left + span), columns);
        for (from, to, balance) in runs(&parts, |time| across(camera, grid.plot, time)) {
            let half = thickness(balance) / 2.0;
            painter.rect_filled(
                Rect::from_x_y_ranges(from..=to, y - half..=y + half),
                0.0,
                colour,
            );
        }
    }
}

/// The ends of a bar, on the rows that are on screen.
fn ends(painter: &egui::Painter, grid: Grid, bar: &Bar, seen: &Range<usize>) {
    for &(place, paid, got) in &bar.ends {
        if !seen.contains(&place) {
            continue;
        }
        let at = pos2(bar.x, grid.y(place));
        if paid {
            painter.circle(at, 4.0, HOLLOW, Stroke::new(1.5, WHITE));
        } else {
            painter.circle_filled(at, 4.0, WHITE);
        }
        if paid && got {
            // It came back to the same address.
            painter.circle_filled(at, 1.5, WHITE);
            let back = [
                at + vec2(-12.0, 0.0),
                at + vec2(-12.0, -20.0),
                at + vec2(12.0, -20.0),
                at + vec2(12.0, 0.0),
            ];
            painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
                back,
                false,
                Color32::TRANSPARENT,
                Stroke::new(1.2, Color32::from_white_alpha(120)),
            ));
        }
    }
}

/// The bar under the mouse.
fn bar_at(bars: &[Bar], grid: Grid, mouse: Pos2) -> Option<&Bar> {
    bars.iter()
        .filter(|bar| {
            let (top, bottom) = bar.span();
            let tall = grid.y(top) - NEAR * 2.0..=grid.y(bottom) + NEAR * 2.0;
            (bar.x - mouse.x).abs() <= NEAR && tall.contains(&mouse.y)
        })
        .min_by(|a, b| (a.x - mouse.x).abs().total_cmp(&(b.x - mouse.x).abs()))
}

/// The bars that cross the rows on screen.
fn joins(
    painter: &egui::Painter,
    grid: Grid,
    bars: &[Bar],
    seen: &Range<usize>,
    pinned: Option<At>,
    pointed: Option<At>,
) {
    for bar in bars {
        let (top, bottom) = bar.span();
        if top >= seen.end || bottom < seen.start {
            continue;
        }
        let stroke = if pinned == Some(bar.at) {
            Stroke::new(2.5, GOLD)
        } else if pointed == Some(bar.at) {
            Stroke::new(2.5, WHITE)
        } else {
            Stroke::new(1.5, Color32::from_white_alpha(70))
        };
        if bottom > top {
            painter.vline(bar.x, grid.y(top)..=grid.y(bottom), stroke);
        }
        ends(painter, grid, bar, seen);
    }
}

/// The written addresses of the rows on screen, from `left`.
fn names(
    painter: &egui::Painter,
    shown: &Shown,
    grid: Grid,
    left: f32,
    rows: &[Row],
    pointed: Option<usize>,
) {
    let searched = shown.addresses.searched();
    for place in grid.seen(rows.len()) {
        let id = rows[place].id;
        let colour = if searched == Some(id) {
            GOLD
        } else if pointed == Some(place) {
            Color32::WHITE
        } else {
            Color32::from_gray(200)
        };
        if let Some(count) = shown.streams.history.get(&id).map(Vec::len) {
            let tint = if shown.streams.miners.contains(&id) {
                MINED
            } else {
                STREAM
            };
            painter.circle_filled(pos2(left + 14.0, grid.y(place)), size(count), tint);
        }
        painter.text(
            pos2(left + 28.0, grid.y(place)),
            Align2::LEFT_CENTER,
            shown.addresses.name(id),
            FontId::monospace(13.0),
            colour,
        );
    }
}

/// How big the dot by a name is, in points: by how many transactions the
/// address has.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn size(count: usize) -> f32 {
    (3.0 + 1.5 * (count.max(1) as f64).log10()).min(9.0) as f32
}

/// What is told of the name of the address `id`.
fn who(shown: &Shown, id: u32) -> Option<String> {
    let count = shown.streams.history.get(&id)?.len() as u64;
    let plural = if count == 1 { "" } else { "s" };
    let mined = if shown.streams.miners.contains(&id) {
        "\nwas paid newly mined coins"
    } else {
        ""
    };

    Some(format!("{} transaction{plural}{mined}", grouped(count)))
}

/// Dates along the bottom, and a faint line up from each.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn dates(painter: &egui::Painter, camera: &Camera, area: Rect, plot: Rect) {
    let (left, span) = camera.times();
    for tick in ticks(left, span, f64::from(plot.width()), LABEL_GAP) {
        let x = across(camera, plot, tick.time as f64);
        if x < plot.min.x {
            continue;
        }
        painter.vline(
            x,
            plot.y_range(),
            Stroke::new(1.0, Color32::from_white_alpha(12)),
        );
        painter.text(
            pos2(x + 4.0, area.max.y - 4.0),
            Align2::LEFT_BOTTOM,
            tick.label,
            FontId::proportional(12.0),
            Color32::GRAY,
        );
    }
}

/// What is said instead of rows, or under them. `read` once all the view
/// needs is here.
fn say(painter: &egui::Painter, area: Rect, rows: usize, below: usize, folded: bool, read: bool) {
    let small = FontId::proportional(12.0);
    let grey = Color32::from_gray(140);
    painter.text(
        pos2(area.min.x + NAMES, area.min.y + 8.0),
        Align2::LEFT_TOP,
        "a bar is one transaction: hollow end = paid from, full end = paid to. \
         A thicker stream holds more.",
        small.clone(),
        grey,
    );
    if rows == 0 {
        let why = if folded {
            "zoom in to see the addresses, or search one"
        } else if read {
            "no transactions in view"
        } else {
            "reading..."
        };
        painter.text(
            area.center(),
            Align2::CENTER_CENTER,
            why,
            FontId::proportional(14.0),
            grey,
        );
        return;
    }
    let more = if folded {
        "zoom in to see every address in view".to_string()
    } else if below > 0 {
        let plural = if below == 1 { "" } else { "es" };
        format!("+ {below} more address{plural} in view: drag up")
    } else {
        return;
    };
    painter.text(
        pos2(area.min.x + 12.0, area.max.y - 22.0),
        Align2::LEFT_BOTTOM,
        more,
        small,
        grey,
    );
}

/// Moves the view with the mouse and the keys: a drag moves in time and
/// scrolls the rows, the wheel zooms, Esc lets the pin go or goes a step out.
#[allow(clippy::cast_possible_truncation)]
fn steer(ui: &egui::Ui, shown: &mut Shown, response: &egui::Response, plot: Rect, typing: bool) {
    let size = Size {
        width: f64::from(plot.width()),
        height: f64::from(plot.height()),
    };
    let drag = response.drag_delta();
    shown.streams.scroll -= drag.y;
    let Some(camera) = &mut shown.camera else {
        return;
    };
    camera.pan(f64::from(drag.x), 0.0, size);
    if let Some(mouse) = response.hover_pos() {
        let scroll = ui.input(|input| input.smooth_scroll_delta.y);
        if scroll != 0.0 {
            let zoom = f64::from((scroll * ZOOM_PER_POINT).exp());
            let at = mouse - plot.min;
            camera.zoom(zoom, 1.0, f64::from(at.x), f64::from(at.y), size);
        }
    }
    if !typing
        && ui.input(|input| input.key_pressed(egui::Key::Escape))
        && shown.pin.take().is_none()
    {
        ui::step_out(camera);
    }
}

/// What is told of the bar of the transaction at `at`.
fn about(shown: &Shown, at: At) -> String {
    let when = shown.map.dot(at.0, at.1).map_or(0, |dot| dot.clock);
    let pinned = shown.pin.as_ref().map(|pin| (pin.block, pin.tx));
    let click = if pinned == Some(at) {
        "click again: its money tree"
    } else {
        "click: pin it"
    };

    format!(
        "{}\nblock {}, transaction {}\n{click}",
        date(i64::from(when)),
        at.0,
        at.1
    )
}

/// The addresses mode in the room left for the map. Returns where it is, and
/// the ids of the rows on screen, whose written addresses are wanted.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn show(ui: &mut egui::Ui, shown: &mut Shown, typing: bool) -> (Rect, Vec<u32>) {
    let area = ui.available_rect_before_wrap();
    let response = ui.allocate_rect(area, Sense::click_and_drag());
    let plot = Rect::from_min_max(
        pos2(area.min.x + NAMES.min(area.width() / 3.0), area.min.y + TOP),
        pos2(area.max.x, (area.max.y - BOTTOM).max(area.min.y + TOP)),
    );
    steer(ui, shown, &response, plot, typing);
    // No dots or coins are drawn here.
    shown.map.drop_scope();
    shown.lit.clear();
    let Some(camera) = shown.camera else {
        return (area, Vec::new());
    };
    let (left, span) = camera.times();
    let folded = shown.fold_level(f64::from(plot.width())).is_some();
    if !folded {
        let need = shown.map.blocks_in(left, left + span);
        let chain = u32::try_from(shown.map.blocks()).unwrap_or(u32::MAX);
        if let Some(blocks) = shown.streams.wants(need, chain) {
            shown.ask_flows = Some(blocks);
        }
    }

    let (rows, flows) = lay(shown, left, span, folded);
    let most = (rows.len() as f32 * ROW - plot.height()).max(0.0);
    let grid = Grid {
        plot,
        scroll: shown.streams.scroll.clamp(0.0, most),
    };
    let places: HashMap<u32, usize> = rows.iter().map(|row| row.id).zip(0..).collect();
    let bars: Vec<Bar> = flows
        .iter()
        .filter_map(|flow| {
            let dot = shown.map.dot(flow.at.0, flow.at.1)?;
            let time = f64::from(dot.time) + f64::from(dot.offset);
            Bar::new(flow, across(&camera, plot, time), &places)
        })
        .collect();

    // What the mouse does, before anything is drawn.
    let seen = grid.seen(rows.len());
    let mouse = response.hover_pos();
    let named = mouse
        .filter(|mouse| mouse.x < plot.min.x)
        .and_then(|mouse| grid.row(mouse.y, rows.len()));
    let pointed = mouse
        .filter(|mouse| plot.contains(*mouse))
        .and_then(|mouse| bar_at(&bars, grid, mouse));
    let pointed_at = pointed.map(|bar| bar.at);
    if response.clicked() {
        if let Some(row) = named {
            shown.search_id(rows[row].id);
        } else if response
            .interact_pointer_pos()
            .is_some_and(|mouse| mouse.x >= plot.min.x)
        {
            shown.pin_at(pointed_at);
        }
    }
    if (named.is_some() || pointed.is_some()) && !response.dragged() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    shown.look_up_pin();

    let painter = ui.painter_at(area);
    dates(&painter, &camera, area, plot);
    let inside = ui.painter_at(plot);
    streams(&inside, shown, &camera, grid, &rows);
    let pinned = shown.pin.as_ref().map(|pin| (pin.block, pin.tx));
    joins(&inside, grid, &bars, &seen, pinned, pointed_at);
    let column = ui.painter_at(Rect::from_min_max(
        pos2(area.min.x, plot.min.y),
        pos2(plot.min.x, plot.max.y),
    ));
    names(&column, shown, grid, area.min.x, &rows, named);
    let need = shown.map.blocks_in(left, left + span);
    let held = &shown.streams.held;
    let read = need.is_empty() || (held.start <= need.start && need.end <= held.end);
    say(
        &painter,
        area,
        rows.len(),
        rows.len() - seen.end,
        folded,
        read,
    );

    let ids: Vec<u32> = seen.map(|place| rows[place].id).collect();
    let tip = match pointed {
        Some(bar) => Some(about(shown, bar.at)),
        None => named.and_then(|row| who(shown, rows[row].id)),
    };
    shown.streams.scroll = grid.scroll;
    if let Some(missing) = shown.streams.missing(&ids) {
        shown.ask_history = Some(missing);
    }
    if let Some(tip) = tip {
        response.on_hover_text_at_pointer(tip);
    }

    (area, ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn when(at: At) -> f64 {
        f64::from(at.0)
    }

    fn part(from: f64, to: f64, balance: u64) -> Part {
        Part { from, to, balance }
    }

    #[test]
    fn a_stream_holds_the_balance_of_the_step_before() {
        let steps = [((10, 0), 5), ((20, 0), 0), ((30, 0), 7), ((40, 0), 2)];

        assert_eq!(
            parts(&steps, when, (15.0, 35.0), 1_000),
            [part(15.0, 20.0, 5), part(30.0, 35.0, 7)]
        );
        assert_eq!(parts(&steps, when, (0.0, 5.0), 1_000), []);
        assert_eq!(
            parts(&steps, when, (50.0, 60.0), 1_000),
            [part(50.0, 60.0, 2)]
        );
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn short_parts_join_and_a_gap_stays_a_gap() {
        // A transaction every half point, all the way.
        let parts: Vec<Part> = (0..200)
            .map(|at| part(f64::from(at) * 0.5, f64::from(at + 1) * 0.5, 5))
            .collect();
        let drawn = runs(&parts, |time| time as f32);
        assert!(drawn.windows(2).all(|pair| pair[0].1 >= pair[1].0));
        assert!((drawn[0].0).abs() < 1e-6 && (drawn[drawn.len() - 1].1 - 100.0).abs() < 1e-6);

        let held = [part(0.0, 0.25, 5), part(10.0, 20.0, 5)];
        assert_eq!(runs(&held, |time| time as f32), [(10.0, 20.0, 5)]);
    }

    #[test]
    fn more_money_makes_a_thicker_stream() {
        assert!(thickness(100_000_000) < thickness(5_000_000_000));
        assert!(thickness(1) >= 2.0);
        assert!(thickness(u64::MAX) <= 16.0);
    }

    #[test]
    fn a_bar_has_one_end_for_each_row() {
        let flow = Flow {
            at: (3, 1),
            inputs: vec![(7, 10), (8, 1), (7, 2)],
            outputs: vec![(9, 4), (7, 3)],
        };
        let places = HashMap::from([(9, 0), (7, 1)]);
        let bar = Bar::new(&flow, 0.0, &places).unwrap();

        assert_eq!(bar.ends, [(0, false, true), (1, true, true)]);
        assert_eq!(bar.span(), (0, 1));
        assert!(Bar::new(&flow, 0.0, &HashMap::new()).is_none());
    }

    #[test]
    fn flows_are_asked_once_and_with_room_on_both_sides() {
        let mut streams = Streams::default();

        assert_eq!(streams.wants(100..120, 1_000), Some(90..130));
        assert_eq!(streams.wants(95..125, 1_000), None);
        streams.take_flows(90..130, Vec::new());
        assert_eq!(streams.wants(100..120, 1_000), None);
        assert_eq!(streams.wants(125..135, 132), Some(120..132));
    }

    #[test]
    fn histories_are_asked_for_the_rows_that_have_none() {
        let mut streams = Streams::default();

        assert_eq!(streams.missing(&[1, 2]), Some(vec![1, 2]));
        assert_eq!(streams.missing(&[1, 2]), None);
        streams.take_history(1, Vec::new());
        assert_eq!(streams.missing(&[1, 2]), None);
        assert_eq!(streams.missing(&[2, 3]), Some(vec![2, 3]));
        streams.take_history(2, Vec::new());
        streams.stale();
        assert_eq!(streams.missing(&[1, 2]), Some(vec![1, 2]));
    }

    #[test]
    fn a_very_busy_stream_is_sampled_a_column_each() {
        // A transaction every second, holding 5 or nothing by turns.
        let steps: Vec<(At, u64)> = (0..10_000)
            .map(|tx| ((0, tx), u64::from(tx % 2) * 5))
            .collect();
        let when = |at: At| f64::from(at.1);

        let parts = parts(&steps, when, (0.0, 10_000.0), 10);

        assert_eq!(parts.len(), 10);
        assert!(parts.iter().all(|part| part.balance == 5));
        assert!((parts[9].to - 10_000.0).abs() < 1e-6);
    }

    #[test]
    fn an_address_paid_by_a_coinbase_is_a_miner() {
        let mut streams = Streams::default();
        streams.take_history(1, vec![((0, 0), 50), ((1, 2), 0)]);
        // It spends in the first transaction of no block.
        streams.take_history(2, vec![((0, 1), 50), ((1, 0), 40)]);

        assert!(streams.miners.contains(&1));
        assert!(!streams.miners.contains(&2));
        assert!(size(1) < size(10) && size(1_000_000) <= 9.0);
    }
}
