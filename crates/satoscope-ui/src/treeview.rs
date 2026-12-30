//! The money tree of a transaction, on the screen: what it spends goes back to
//! the left, what it pays goes on to the right, a step for each transaction.
//! The biggest coin goes straight on and smaller ones branch off. Long straight
//! chains fold into one, which a click unfolds.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use egui::epaint::CubicBezierShape;
use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2, pos2, vec2};

use crate::address::{self, PANEL};
use crate::coins::At;
use crate::fold::grouped;
use crate::tree::{self, Tree};
use crate::ui::Shown;

/// The least transactions a straight chain has for it to fold.
const LEAST_FOLDED: usize = 4;

/// How far apart the steps are, in points.
const STEP: f32 = 170.0;

/// How far apart the rows are, in points.
const ROW: f32 = 76.0;

/// Half the width and height of a folded chain, in points.
const PILL: Vec2 = vec2(58.0, 15.0);

const COIN: Color32 = Color32::from_rgb(112, 175, 214);
const NODE: Color32 = Color32::from_rgb(122, 196, 242);
const WHITE: Color32 = Color32::from_rgb(235, 247, 255);
const BACK: Color32 = Color32::from_rgb(19, 20, 23);

/// The tree that is open.
#[derive(Debug)]
pub struct TreeView {
    /// The transaction it grows from.
    at: At,
    /// Its tree, once it came.
    tree: Option<Tree>,
    /// The chains that were unfolded, by their first transaction.
    unfolded: HashSet<At>,
    /// How far it was dragged.
    pan: Vec2,
    /// The address whose way is lit.
    traced: Option<u32>,
}

impl TreeView {
    fn new(at: At) -> Self {
        Self {
            at,
            tree: None,
            unfolded: HashSet::new(),
            pan: Vec2::ZERO,
            traced: None,
        }
    }

    /// The transaction it grows from.
    #[must_use]
    pub fn at(&self) -> At {
        self.at
    }

    /// The address whose way is lit.
    pub(crate) fn traced(&self) -> Option<u32> {
        self.traced
    }

    /// Lights the way of the address `id`, or lets go of it if it is lit.
    pub(crate) fn trace(&mut self, id: u32) {
        self.traced = (self.traced != Some(id)).then_some(id);
    }
}

impl Shown {
    /// Opens the tree of a transaction, and asks for it.
    pub(crate) fn open_tree(&mut self, at: At) {
        self.tree = Some(TreeView::new(at));
        self.ask_tree = Some(at);
    }

    /// Takes in a tree asked for.
    pub(crate) fn tree_came(&mut self, tree: Tree) {
        if let Some(view) = &mut self.tree
            && view.at == tree.at
        {
            view.tree = Some(tree);
        }
    }
}

/// One thing of the tree that has a place: a transaction, or a folded chain.
#[derive(Debug, Clone, PartialEq)]
struct Unit {
    /// Its first transaction.
    at: At,
    /// Its last: `at` but for a chain.
    last: At,
    /// How many transactions it stands for.
    txs: usize,
    /// What a chain pays beside itself, in satoshis.
    paid_out: u64,
    /// What it pays that nothing has spent.
    unspent: u64,
    /// What it spends that the tree does not show the way of.
    elsewhere: u64,
    more_back: u32,
    more_on: u32,
    /// The step it stands on: below 0 before the tree's transaction.
    step: i32,
    row: f32,
}

/// Where everything of a tree stands.
#[derive(Debug, Default, PartialEq)]
struct Layout {
    /// The tree's transaction first.
    units: Vec<Unit>,
    /// What one pays another: their places in `units`, and the satoshis.
    coins: Vec<(usize, usize, u64)>,
    /// The row of the "not spent" stub of a unit, by its place.
    unspent: HashMap<usize, f32>,
    /// The place in `units` of each transaction.
    place: HashMap<At, usize>,
}

/// The units and coins of a [`Layout`] that a lit way goes through.
#[derive(Debug, Default, PartialEq, Eq)]
struct Lit {
    units: HashSet<usize>,
    coins: HashSet<(usize, usize)>,
}

fn lit(layout: &Layout, way: &tree::Way) -> Lit {
    let place = |at| layout.place.get(at).copied();

    Lit {
        units: way.txs.iter().filter_map(place).collect(),
        coins: way
            .coins
            .iter()
            .filter_map(|(maker, spender)| Some((place(maker)?, place(spender)?)))
            .collect(),
    }
}

/// `colour` while a way is lit: gold on it, faint off it. As it is while
/// none is, when `on` is `None`.
fn mark(colour: Color32, on: Option<bool>) -> Color32 {
    match on {
        None => colour,
        Some(true) => address::GOLD,
        Some(false) => colour.gamma_multiply(0.35),
    }
}

/// The units of a tree and what goes between them: each chain of `folds` that
/// is not unfolded is one.
fn units(tree: &Tree, unfolded: &HashSet<At>) -> Layout {
    let folds: Vec<tree::Fold> = tree::folds(tree, LEAST_FOLDED)
        .into_iter()
        .filter(|fold| !unfolded.contains(&fold.txs[0]))
        .collect();
    let folded: HashMap<At, usize> = folds
        .iter()
        .enumerate()
        .flat_map(|(index, fold)| fold.txs.iter().map(move |&at| (at, index)))
        .collect();
    let mut into: HashMap<At, u64> = HashMap::new();
    for coin in &tree.coins {
        *into.entry(coin.spender).or_default() += coin.amount;
    }

    let mut layout = Layout::default();
    let mut place: HashMap<At, usize> = HashMap::new();
    for node in &tree.nodes {
        let fold = folded.get(&node.at).map(|&index| &folds[index]);
        let first = fold.map_or(node.at, |fold| fold.txs[0]);
        let index = *place.entry(first).or_insert_with(|| {
            layout.units.push(Unit {
                at: first,
                last: fold.map_or(node.at, |fold| fold.txs[fold.txs.len() - 1]),
                txs: fold.map_or(1, |fold| fold.txs.len()),
                paid_out: fold.map_or(0, |fold| fold.paid_out),
                unspent: 0,
                elsewhere: 0,
                more_back: 0,
                more_on: 0,
                step: 0,
                row: 0.0,
            });
            layout.units.len() - 1
        });
        place.insert(node.at, index);
        let unit = &mut layout.units[index];
        unit.more_back += node.more_back;
        unit.more_on += node.more_on;
        if fold.is_none() {
            unit.unspent = node.unspent;
            unit.elsewhere = node
                .spent
                .saturating_sub(into.get(&node.at).copied().unwrap_or(0));
        }
    }

    let mut coins: HashMap<(usize, usize), u64> = HashMap::new();
    for coin in &tree.coins {
        let (Some(&from), Some(&to)) = (place.get(&coin.maker), place.get(&coin.spender)) else {
            continue;
        };
        if from != to {
            *coins.entry((from, to)).or_default() += coin.amount;
        }
    }
    layout.coins = coins
        .into_iter()
        .map(|((from, to), amount)| (from, to, amount))
        .collect();
    layout.coins.sort_unstable();
    layout.place = place;

    layout
}

/// The units next to each one on a side, the biggest coin first.
fn next(layout: &Layout, on: bool) -> Vec<Vec<usize>> {
    let mut next = vec![Vec::new(); layout.units.len()];
    let mut coins = layout.coins.clone();
    coins.sort_by_key(|&(from, to, amount)| (Reverse(amount), from, to));
    for (from, to, _) in coins {
        if on {
            next[from].push(to);
        } else {
            next[to].push(from);
        }
    }

    next
}

/// The units that the ways of one side reach from the first one, it included.
fn reached(next: &[Vec<usize>]) -> Vec<bool> {
    let mut reached = vec![false; next.len()];
    let mut stack = vec![0];
    while let Some(unit) = stack.pop() {
        if reached.get(unit) == Some(&false) {
            reached[unit] = true;
            stack.extend(&next[unit]);
        }
    }

    reached
}

/// The rows of one side: the units in the order a walk by the biggest coins
/// meets them, each on the row of the first one after it, and each end on a
/// row of its own. Returns the row of each unit it reaches, and of each "not
/// spent" stub.
fn rows(
    layout: &Layout,
    next: &[Vec<usize>],
    on: bool,
) -> (HashMap<usize, f32>, HashMap<usize, f32>) {
    let (mut rows, mut stubs) = (HashMap::new(), HashMap::new());
    let mut seen = vec![false; next.len()];
    let mut free = 0.0;
    // A unit, and how many of those after it have been walked.
    let mut stack: Vec<(usize, usize, Option<f32>)> = vec![(0, 0, None)];
    if let Some(first) = seen.first_mut() {
        *first = true;
    }
    while let Some(&(unit, walked, straight)) = stack.last() {
        if let Some(&after) = next[unit].get(walked) {
            if let Some(top) = stack.last_mut() {
                top.1 += 1;
            }
            if !seen[after] {
                seen[after] = true;
                stack.push((after, 0, None));
            }
            continue;
        }
        stack.pop();
        let mut take = || {
            free += 1.0;
            free - 1.0
        };
        let mut row = straight;
        // What is not spent ends on a row, as any other way does.
        if on && layout.units[unit].unspent > 0 {
            let stub = take();
            stubs.insert(unit, stub);
            row = row.or(Some(stub));
        }
        let row = row.unwrap_or_else(take);
        rows.insert(unit, row);
        // The one before stands level with the first walked from it.
        if let Some(before) = stack.last_mut() {
            before.2 = before.2.or(Some(row));
        }
    }

    (rows, stubs)
}

/// Where everything of the tree of `tree` stands, the tree's transaction on
/// step 0 and row 0.
#[allow(clippy::cast_precision_loss)]
fn layout(tree: &Tree, unfolded: &HashSet<At>) -> Layout {
    let mut layout = units(tree, unfolded);
    if layout.units.is_empty() {
        return layout;
    }
    for on in [true, false] {
        let next = next(&layout, on);
        let side = reached(&next);
        // A coin is spent after it is made, so chain order is a walk order.
        let mut order: Vec<usize> = (1..layout.units.len()).filter(|&unit| side[unit]).collect();
        order.sort_unstable_by_key(|&unit| layout.units[unit].at);
        if !on {
            order.reverse();
        }
        for unit in order {
            let steps = layout.coins.iter().filter_map(|&(from, to, _)| {
                let (before, this) = if on { (from, to) } else { (to, from) };
                (this == unit && side[before]).then(|| layout.units[before].step)
            });
            layout.units[unit].step = if on {
                steps.max().unwrap_or(0) + 1
            } else {
                steps.min().unwrap_or(0) - 1
            };
        }
        let (rows, stubs) = rows(&layout, &next, on);
        let level = rows.get(&0).copied().unwrap_or(0.0);
        for (unit, row) in rows {
            if unit != 0 {
                layout.units[unit].row = row - level;
            }
        }
        for (unit, row) in stubs {
            layout.unspent.insert(unit, row - level);
        }
    }

    layout
}

/// The time between two transactions, in a few letters.
fn gap(seconds: i64) -> String {
    let plural = |count: i64, unit: &str| {
        let s = if count == 1 { "" } else { "s" };
        format!("{count} {unit}{s}")
    };
    match seconds {
        ..60 => "under a minute".to_string(),
        60..3_600 => format!("{} min", seconds / 60),
        3_600..86_400 => format!("{} h", seconds / 3_600),
        86_400..1_209_600 => plural(seconds / 86_400, "day"),
        1_209_600..5_184_000 => plural(seconds / 604_800, "week"),
        5_184_000..63_072_000 => plural(seconds / 2_592_000, "month"),
        _ => plural(seconds / 31_536_000, "year"),
    }
}

/// How thick the line of a coin is, in points.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn thickness(amount: u64) -> f32 {
    (1.5 + 2.0 * (1.0 + amount as f64 / 1e8).log10()).min(8.0) as f32
}

/// What a frame draws with.
struct Draw<'a> {
    painter: egui::Painter,
    shown: &'a Shown,
    /// Where step 0, row 0 stands.
    middle: Pos2,
    /// Where each amount was written, and the satoshis: a click copies it.
    amounts: RefCell<Vec<(Rect, u64)>>,
}

impl Draw<'_> {
    #[allow(clippy::cast_precision_loss)]
    fn place(&self, step: i32, row: f32) -> Pos2 {
        self.middle + vec2(step as f32 * STEP, row * ROW)
    }

    fn time(&self, at: At) -> i64 {
        self.shown
            .map
            .dot(at.0, at.1)
            .map_or(0, |dot| i64::from(dot.time))
    }

    /// A line that leaves and arrives level.
    fn curve(&self, from: Pos2, to: Pos2, width: f32, colour: Color32) {
        let middle = f32::midpoint(from.x, to.x);
        self.painter.add(CubicBezierShape::from_points_stroke(
            [from, pos2(middle, from.y), pos2(middle, to.y), to],
            false,
            Color32::TRANSPARENT,
            Stroke::new(width, colour),
        ));
    }

    /// Copies the amount that is clicked, and says that a click does.
    fn copy(&self, ui: &egui::Ui, response: &egui::Response) {
        let Some(mouse) = response.hover_pos() else {
            return;
        };
        let amounts = self.amounts.borrow();
        let Some(&(rect, satoshis)) = amounts.iter().find(|(rect, _)| rect.contains(mouse)) else {
            return;
        };
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        let text = address::exact(satoshis);
        // Where the last one was copied from, which reads "copied".
        let last = egui::Id::unique("tree amount");
        if response.clicked() {
            ui.ctx().copy_text(text.clone());
            ui.data_mut(|data| data.insert_temp(last, (rect.min.x, rect.min.y)));
        }
        let done = ui.data(|data| data.get_temp::<(f32, f32)>(last));
        let done = done == Some((rect.min.x, rect.min.y));
        let hint = if done { "copied" } else { "click to copy" };
        response.clone().on_hover_text_at_pointer(hint);
    }

    /// Everything of a tree: coins first, those of the lit `way` last of
    /// them.
    fn all(&self, layout: &Layout, root: At, pointed: Option<usize>, way: Option<tree::Way>) {
        let lit = way.map(|way| lit(layout, &way));
        let mut coins: Vec<_> = layout
            .coins
            .iter()
            .map(|&(from, to, amount)| {
                let on = lit.as_ref().map(|lit| lit.coins.contains(&(from, to)));
                (on, from, to, amount)
            })
            .collect();
        coins.sort_by_key(|coin| coin.0);
        for (on, from, to, amount) in coins {
            self.coin(&layout.units[from], &layout.units[to], amount, on);
        }
        for (index, unit) in layout.units.iter().enumerate() {
            // A stub is what many addresses hold: it is no part of one's way.
            let off = lit.as_ref().map(|_| false);
            self.stubs(unit, layout.unspent.get(&index).copied(), off);
            let on = lit.as_ref().map(|lit| lit.units.contains(&index));
            self.unit(unit, unit.at == root, pointed == Some(index), on);
        }
    }

    fn text(
        &self,
        at: Pos2,
        align: Align2,
        text: impl ToString,
        size: f32,
        colour: Color32,
    ) -> Rect {
        self.painter
            .text(at, align, text, FontId::proportional(size), colour)
    }

    /// Notes that the amount `satoshis` is written at `rect`.
    fn amount(&self, rect: Rect, satoshis: u64) {
        self.amounts.borrow_mut().push((rect, satoshis));
    }

    /// The line of a coin, with its amount and how long it waited.
    fn coin(&self, from: &Unit, to: &Unit, amount: u64, on: Option<bool>) {
        let (a, b) = (self.place(from.step, from.row), self.place(to.step, to.row));
        let start = if from.txs > 1 {
            vec2(PILL.x, 0.0)
        } else {
            Vec2::ZERO
        };
        let end = if to.txs > 1 {
            vec2(PILL.x, 0.0)
        } else {
            Vec2::ZERO
        };
        let (a, b) = (a + start, b - end);
        let more = if on == Some(true) { 2.0 } else { 0.0 };
        self.curve(a, b, thickness(amount) + more, mark(COIN, on));
        // Written near the end away from the tree's transaction, where the
        // lines of a fan are apart.
        let near = if to.step > 0 {
            pos2(b.x - (b.x - a.x).min(STEP) * 0.3, b.y)
        } else {
            pos2(a.x + (b.x - a.x).min(STEP) * 0.3, a.y)
        };
        let written = self.text(
            near - vec2(0.0, 8.0),
            Align2::CENTER_BOTTOM,
            address::amount(amount),
            12.0,
            mark(Color32::from_gray(225), on),
        );
        self.amount(written, amount);
        self.text(
            near + vec2(0.0, 8.0),
            Align2::CENTER_TOP,
            gap(self.time(to.at) - self.time(from.last)),
            11.0,
            mark(Color32::from_gray(130), on.filter(|&on| !on)),
        );
    }

    /// The stubs of a unit: what is not spent, what comes from elsewhere and
    /// what the tree leaves out.
    fn stubs(&self, unit: &Unit, unspent: Option<f32>, on: Option<bool>) {
        let at = self.place(unit.step, unit.row);
        let grey = mark(Color32::from_gray(150), on);
        let node = mark(NODE, on);
        if let Some(row) = unspent {
            let end = self.place(unit.step + 1, row);
            let faint = mark(COIN.gamma_multiply(0.6), on);
            self.curve(at, end, thickness(unit.unspent), faint);
            self.painter.circle(end, 5.0, BACK, Stroke::new(2.0, node));
            let text = format!("{} not spent", address::amount(unit.unspent));
            let written = self.text(end + vec2(10.0, 0.0), Align2::LEFT_CENTER, text, 12.0, grey);
            self.amount(written, unit.unspent);
        }
        if unit.elsewhere > 0 && unit.step > 0 {
            let start = at + vec2(-56.0, 30.0);
            let faint = mark(COIN.gamma_multiply(0.45), on);
            self.curve(start, at, thickness(unit.elsewhere), faint);
            self.painter
                .circle_filled(start, 3.0, mark(COIN.gamma_multiply(0.7), on));
            let text = format!("{} from elsewhere", address::amount(unit.elsewhere));
            let written = self.text(start + vec2(0.0, 6.0), Align2::CENTER_TOP, text, 11.0, grey);
            self.amount(written, unit.elsewhere);
        }
        let below = at + vec2(0.0, 14.0);
        if unit.more_back > 0 {
            let text = format!("+{} more before", grouped(u64::from(unit.more_back)));
            self.text(below, Align2::RIGHT_TOP, text, 12.0, node);
        }
        if unit.more_on > 0 {
            let text = format!("+{} more after", grouped(u64::from(unit.more_on)));
            self.text(below, Align2::LEFT_TOP, text, 12.0, node);
        }
    }

    /// A transaction or a folded chain. `root` for the tree's own.
    fn unit(&self, unit: &Unit, root: bool, pointed: bool, on: Option<bool>) {
        let at = self.place(unit.step, unit.row);
        let rim = if pointed { WHITE } else { mark(NODE, on) };
        let white = mark(WHITE, on);
        if unit.txs > 1 {
            let pill = Rect::from_center_size(at, PILL * 2.0);
            self.painter.rect(
                pill,
                PILL.y,
                Color32::from_rgb(34, 54, 72),
                Stroke::new(if on == Some(true) { 3.0 } else { 1.5 }, rim),
                egui::StrokeKind::Middle,
            );
            let text = format!("{} payments", grouped(unit.txs as u64));
            self.text(at, Align2::CENTER_CENTER, text, 13.0, white);
            let paid = format!("{} paid out", address::amount(unit.paid_out));
            let over = gap(self.time(unit.last) - self.time(unit.at));
            let grey = mark(Color32::from_gray(150), on.filter(|&on| !on));
            let written = self.text(
                at - vec2(0.0, PILL.y + 4.0),
                Align2::CENTER_BOTTOM,
                paid,
                11.0,
                grey,
            );
            self.amount(written, unit.paid_out);
            let text = format!("over {over}, click to unfold");
            self.text(
                at + vec2(0.0, PILL.y + 4.0),
                Align2::CENTER_TOP,
                text,
                11.0,
                grey,
            );
        } else if unit.at.1 == 0 && unit.step < 0 {
            // New coins: the transaction that was mined.
            let points = [
                vec2(0.0, -7.0),
                vec2(7.0, 0.0),
                vec2(0.0, 7.0),
                vec2(-7.0, 0.0),
            ]
            .map(|corner| at + corner);
            self.painter.add(egui::Shape::convex_polygon(
                points.to_vec(),
                BACK,
                Stroke::new(2.0, rim),
            ));
            let beside = at - vec2(12.0, 0.0);
            let grey = mark(Color32::from_gray(160), on.filter(|&on| !on));
            self.text(beside, Align2::RIGHT_CENTER, "mined", 12.0, grey);
        } else if root {
            self.painter.circle_filled(at, 8.0, white);
            self.painter
                .circle_stroke(at, 12.0, Stroke::new(1.5, white));
        } else {
            self.painter
                .circle_filled(at, if pointed { 8.0 } else { 6.0 }, rim);
        }
    }
}

/// The unit under the mouse.
fn unit_at(draw: &Draw<'_>, layout: &Layout, mouse: Pos2) -> Option<usize> {
    layout.units.iter().position(|unit| {
        let at = draw.place(unit.step, unit.row);
        if unit.txs > 1 {
            Rect::from_center_size(at, PILL * 2.0).contains(mouse)
        } else {
            at.distance(mouse) <= 10.0
        }
    })
}

/// The row halfway between the highest and the lowest.
fn middle_row(layout: &Layout) -> f32 {
    let rows = layout
        .units
        .iter()
        .map(|unit| unit.row)
        .chain(layout.unspent.values().copied());
    let (top, bottom) = rows.fold((0.0_f32, 0.0_f32), |(top, bottom), row| {
        (top.min(row), bottom.max(row))
    });

    f32::midpoint(top, bottom)
}

/// The tree in the room of the map, with room left at the right for the panel
/// of its transaction. A drag moves it, Esc or "map" goes back.
pub(crate) fn show(ui: &mut egui::Ui, shown: &mut Shown, typing: bool) -> Rect {
    let area = ui.available_rect_before_wrap();
    let response = ui.allocate_rect(area, Sense::click_and_drag());
    shown.map.drop_scope();
    shown.lit.clear();
    shown.look_up_pin();
    let Some(mut view) = shown.tree.take() else {
        return area;
    };
    view.pan += response.drag_delta();
    let room = Rect::from_min_max(
        area.min,
        pos2(area.max.x - PANEL.min(area.width() / 2.0), area.max.y),
    );
    let layout = view.tree.as_ref().map(|tree| layout(tree, &view.unfolded));
    let level = layout.as_ref().map_or(0.0, middle_row);
    let draw = Draw {
        amounts: RefCell::default(),
        painter: ui.painter_at(room),
        shown,
        middle: room.center() - vec2(0.0, level * ROW) + view.pan,
    };
    let mut clicked = None;
    if let Some(layout) = &layout {
        let pointed = response
            .hover_pos()
            .and_then(|mouse| unit_at(&draw, layout, mouse));
        let traced = view.traced.zip(view.tree.as_ref());
        draw.all(
            layout,
            view.at,
            pointed,
            traced.map(|(id, tree)| tree.way(id)),
        );
        if pointed.is_none() {
            draw.copy(ui, &response);
        }
        if let Some(index) = pointed {
            let unit = &layout.units[index];
            if !response.dragged() {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if response.clicked() {
                clicked = Some(unit.clone());
            }
        }
    } else {
        let grey = Color32::from_gray(140);
        draw.text(
            room.center(),
            Align2::CENTER_CENTER,
            "reading...",
            14.0,
            grey,
        );
    }
    let grey = Color32::from_gray(120);
    let bottom = room.max.y - 10.0;
    let back = pos2(room.min.x + 16.0, bottom);
    draw.text(
        back,
        Align2::LEFT_BOTTOM,
        "\u{2039} where it came from",
        12.0,
        grey,
    );
    let on = pos2(room.max.x - 16.0, bottom);
    draw.text(
        on,
        Align2::RIGHT_BOTTOM,
        "where it went \u{203a}",
        12.0,
        grey,
    );

    let button = Rect::from_min_size(room.min + vec2(10.0, 10.0), vec2(64.0, 24.0));
    let escaped = !typing && ui.input(|input| input.key_pressed(egui::Key::Escape));
    // Esc lets go of a lit way first.
    if ui.put(button, egui::Button::new("\u{2039} map")).clicked()
        || (escaped && view.traced.take().is_none())
    {
        return area;
    }
    let traced = view.traced;
    shown.tree = Some(view);
    if let Some(unit) = clicked {
        if unit.txs > 1 {
            if let Some(view) = &mut shown.tree {
                view.unfolded.insert(unit.at);
            }
        } else if shown.tree.as_ref().is_some_and(|view| view.at != unit.at) {
            shown.pin_at(Some(unit.at));
            shown.open_tree(unit.at);
            // The lit way stays in the tree that grows from there.
            if let Some(view) = &mut shown.tree {
                view.traced = traced;
            }
        }
    }

    area
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::Spend;
    use crate::tree::Node;

    fn coin(maker: u32, spender: u32, amount: u64) -> Spend {
        Spend {
            maker: (maker, 1),
            spender: (spender, 1),
            amount,
        }
    }

    /// The tree of the transaction of block `at`, where each block has one.
    fn tree(at: u32, coins: &[Spend]) -> Tree {
        let mut blocks: Vec<u32> = coins
            .iter()
            .flat_map(|coin| [coin.maker.0, coin.spender.0])
            .collect();
        blocks.push(at);
        blocks.sort_unstable();
        blocks.dedup();
        blocks.sort_by_key(|&block| block != at);
        let nodes = blocks
            .into_iter()
            .map(|block| {
                let spent = coins
                    .iter()
                    .filter(|coin| coin.spender.0 == block)
                    .map(|coin| coin.amount)
                    .sum();
                Node {
                    at: (block, 1),
                    spent,
                    out: spent,
                    unspent: 0,
                    more_back: 0,
                    more_on: 0,
                }
            })
            .collect();

        Tree {
            at: (at, 1),
            nodes,
            coins: coins.to_vec(),
            spends: Vec::new(),
            pays: Vec::new(),
        }
    }

    fn spot(layout: &Layout, block: u32) -> (i32, f32) {
        let unit = layout
            .units
            .iter()
            .find(|unit| unit.at.0 == block)
            .expect("the unit is there");

        (unit.step, unit.row)
    }

    #[test]
    fn the_biggest_coin_goes_straight_on_both_ways() {
        // 1 and 2 pay 3, which pays 4 and 5.
        let tree = tree(
            3,
            &[
                coin(1, 3, 10),
                coin(2, 3, 50),
                coin(3, 4, 5),
                coin(3, 5, 40),
            ],
        );

        let layout = layout(&tree, &HashSet::new());

        assert_eq!(spot(&layout, 3), (0, 0.0));
        assert_eq!(spot(&layout, 2), (-1, 0.0));
        assert_eq!(spot(&layout, 1), (-1, 1.0));
        assert_eq!(spot(&layout, 5), (1, 0.0));
        assert_eq!(spot(&layout, 4), (1, 1.0));
    }

    #[test]
    fn a_join_stands_after_the_longer_of_its_ways() {
        // 1 pays 2 and 3; 2 pays 3.
        let tree = tree(1, &[coin(1, 2, 50), coin(1, 3, 10), coin(2, 3, 40)]);

        let layout = layout(&tree, &HashSet::new());

        assert_eq!(spot(&layout, 2), (1, 0.0));
        assert_eq!(spot(&layout, 3), (2, 0.0));
    }

    #[test]
    fn a_long_chain_is_one_until_it_is_unfolded() {
        let coins: Vec<Spend> = (1..8).map(|block| coin(block, block + 1, 100)).collect();
        let tree = tree(1, &coins);

        let folded = layout(&tree, &HashSet::new());
        let chain = folded.units.iter().find(|unit| unit.txs > 1).unwrap();
        assert_eq!((chain.at, chain.txs, chain.step), ((2, 1), 6, 1));
        assert_eq!(folded.units.len(), 3);

        let unfolded = layout(&tree, &HashSet::from([(2, 1)]));
        assert_eq!(unfolded.units.len(), 8);
        assert_eq!(spot(&unfolded, 8), (7, 0.0));
    }

    #[test]
    fn what_is_not_spent_has_a_row_of_its_own() {
        let mut tree = tree(1, &[coin(1, 2, 30)]);
        tree.nodes[0].unspent = 20;

        let layout = layout(&tree, &HashSet::new());

        assert_eq!(spot(&layout, 2), (1, 0.0));
        assert_eq!(layout.unspent.get(&0), Some(&1.0));
    }

    #[test]
    fn a_time_between_is_told_in_a_few_letters() {
        assert_eq!(gap(30), "under a minute");
        assert_eq!(gap(200), "3 min");
        assert_eq!(gap(7_300), "2 h");
        assert_eq!(gap(86_400), "1 day");
        assert_eq!(gap(3_000_000), "4 weeks");
        assert_eq!(gap(8_000_000), "3 months");
    }
}
