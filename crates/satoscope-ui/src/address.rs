//! The addresses on the map: the panel of a pinned dot, and the search.

use std::collections::{HashMap, HashSet};

use egui::{Align2, Color32, FontId, Id, Key, Pos2, Rect, Sense, pos2, vec2};

use crate::axis::date;
use crate::camera::Camera;
use crate::coins::At;
use crate::fold::{Fold, grouped};
use crate::lines::{self, Gold};
use crate::load::{self, Card, Side};
use crate::map::{Dot, Map};
use crate::treeview::TreeView;
use crate::ui::{Mode, Shown};

/// The colour of a searched address.
pub(crate) const GOLD: Color32 = Color32::from_rgb(255, 196, 92);

/// The tint of newly mined coins, and of who was paid them.
pub(crate) const MINED: Color32 = Color32::from_rgb(140, 214, 150);

/// How wide the panel is, in points, in a window wide enough for it.
pub(crate) const PANEL: f32 = 360.0;

/// How tall one row of the panel is, in points.
const ROW: f32 = 36.0;

/// How thick the thread of a searched address is, in points.
const THREAD: f32 = 1.8;

/// A searched address as the map shows it.
#[derive(Debug)]
struct Trail {
    id: u32,
    /// In satoshis.
    balance: u64,
    /// Its transactions, in chain order.
    txs: Vec<At>,
    /// Where each of them stands, in the same order.
    dots: Vec<Dot>,
}

impl Trail {
    /// Adds those of `txs`, in chain order, that come after what it has.
    fn add(&mut self, map: &Map, txs: &[At]) {
        for &at in txs {
            if self.txs.last().is_none_or(|&last| at > last)
                && let Some(dot) = map.dot(at.0, at.1)
            {
                self.txs.push(at);
                self.dots.push(dot);
            }
        }
    }
}

/// What a search came to.
#[derive(Debug)]
enum Answer {
    /// There is no such address.
    Unknown,
    Trail(Trail),
}

/// What was last searched for.
#[derive(Debug)]
struct Search {
    /// What was asked: an address, or `id 1234`.
    asked: String,
    /// True until the last ask of it is answered.
    waiting: bool,
    /// True while the answer is coming in pieces.
    more: bool,
    /// True until the first whole answer.
    fresh: bool,
    /// The answer, once one came.
    answer: Option<Answer>,
}

impl Search {
    /// Once the first answer is whole with none of its transactions in view,
    /// the view moves to them all.
    fn settle(&mut self, camera: Option<&mut Camera>) {
        if self.more || !self.fresh {
            return;
        }
        self.fresh = false;
        if let Some(Answer::Trail(trail)) = &self.answer
            && let Some(camera) = camera
            && let (Some(&start), Some(&end)) = (trail.dots.first(), trail.dots.last())
        {
            let (left, span) = camera.times();
            let seen = trail
                .dots
                .iter()
                .any(|&dot| (left..=left + span).contains(&when(dot)));
            if !seen {
                // An hour at the least, around one alone.
                let spare = ((when(end) - when(start)) * 0.05).max(1_800.0);
                camera.show(when(start) - spare, when(end) + spare);
            }
        }
    }
}

/// What the window knows of addresses.
#[derive(Debug, Default)]
pub struct Addresses {
    /// What is written in the search box.
    typed: String,
    search: Option<Search>,
    /// The transaction whose addresses the panel is of.
    card_of: Option<At>,
    /// They, once they came.
    card: Option<Card>,
    /// True until the last ask for them is answered.
    card_waiting: bool,
    /// The id of a pinned transaction, once it came.
    txid: Option<(At, String)>,
    /// The written addresses that came, by id: `None` for one with no written
    /// form.
    texts: HashMap<u32, Option<String>>,
    /// Why they are not coming, if something is in the way.
    pub(crate) trouble: Option<&'static str>,
    /// The ids on screen that had no text at the last look.
    wanted: Vec<u32>,
}

/// An amount with four decimals, or all eight for one that would show as none.
pub(crate) fn amount(satoshis: u64) -> String {
    if (1..10_000).contains(&satoshis) {
        return format!("0.{satoshis:08} BTC");
    }
    let parts = satoshis.saturating_add(5_000) / 10_000;

    format!("{}.{:04} BTC", grouped(parts / 10_000), parts % 10_000)
}

/// What stands for something a peer has yet to give.
fn missing(trouble: Option<&'static str>) -> &'static str {
    trouble.unwrap_or("fetching...")
}

/// What an address is called: its written form once it came, and until then
/// its id and why.
fn name(texts: &HashMap<u32, Option<String>>, id: u32, trouble: Option<&'static str>) -> String {
    match texts.get(&id) {
        Some(Some(text)) => match (text.get(..10), text.get(text.len().saturating_sub(4)..)) {
            (Some(start), Some(end)) if text.len() > 20 => format!("{start}...{end}"),
            _ => text.clone(),
        },
        Some(None) => "public key, no address".to_string(),
        None => format!("id {id}: {}", missing(trouble)),
    }
}

/// When a dot is, in seconds.
fn when(dot: Dot) -> f64 {
    f64::from(dot.time) + f64::from(dot.offset)
}

/// The places in `dots`, which are in time order, of those between two times,
/// with one more on each side so that the thread runs on past the view.
fn between(dots: &[Dot], from: f64, to: f64) -> std::ops::Range<usize> {
    let start = dots.partition_point(|&dot| when(dot) < from);
    let end = dots.partition_point(|&dot| when(dot) <= to);

    start.saturating_sub(1)..(end + 1).min(dots.len())
}

/// The time of the nearest dot before the middle of the view, or after it.
fn next(dots: &[Dot], middle: f64, later: bool) -> Option<f64> {
    let at = if later {
        dots.partition_point(|&dot| when(dot) <= middle + 1e-3)
    } else {
        dots.partition_point(|&dot| when(dot) < middle - 1e-3)
            .checked_sub(1)?
    };

    dots.get(at).map(|&dot| when(dot))
}

impl Addresses {
    /// Starts a search for `asked`, shown in the box as `typed`.
    fn start(&mut self, asked: String, typed: String) -> String {
        self.typed = typed;
        self.search = Some(Search {
            asked: asked.clone(),
            waiting: true,
            more: false,
            fresh: true,
            answer: None,
        });

        asked
    }

    /// What an address is called.
    pub(crate) fn name(&self, id: u32) -> String {
        name(&self.texts, id, self.trouble)
    }

    /// The id of the searched address, once it was found.
    pub(crate) fn searched(&self) -> Option<u32> {
        self.trail().map(|trail| trail.id)
    }

    /// The ids of the pinned transaction: those it spends from, then those
    /// it pays.
    pub(crate) fn card_ids(&self) -> impl Iterator<Item = u32> {
        self.card
            .iter()
            .flat_map(|card| card.inputs.iter().chain(&card.outputs))
            .map(|side| side.id)
    }

    fn trail(&self) -> Option<&Trail> {
        match self.search.as_ref()?.answer.as_ref()? {
            Answer::Trail(trail) => Some(trail),
            Answer::Unknown => None,
        }
    }

    /// The search that `text` was asked for: none if it was typed over.
    fn asked(&mut self, text: &str) -> Option<&mut Search> {
        self.search.as_mut().filter(|search| search.asked == text)
    }

    /// Takes in the answer to a search, or its first piece.
    pub(crate) fn found(
        &mut self,
        map: &Map,
        camera: Option<&mut Camera>,
        text: &str,
        found: Option<load::Found>,
    ) {
        let Some(search) = self.asked(text) else {
            return;
        };
        search.more = found.as_ref().is_some_and(|found| found.more);
        search.waiting = search.more;
        search.answer = Some(found.map_or(Answer::Unknown, |found| {
            let mut trail = Trail {
                id: found.id,
                balance: found.balance,
                txs: Vec::new(),
                dots: Vec::new(),
            };
            trail.add(map, &found.txs);

            Answer::Trail(trail)
        }));
        search.settle(camera);
    }

    /// Takes in the transactions that follow those it has.
    pub(crate) fn add(
        &mut self,
        map: &Map,
        camera: Option<&mut Camera>,
        text: &str,
        (balance, txs, more): (u64, &[At], bool),
    ) {
        let Some(search) = self.asked(text) else {
            return;
        };
        let Some(Answer::Trail(trail)) = &mut search.answer else {
            return;
        };
        trail.balance = balance;
        trail.add(map, txs);
        search.more = more;
        search.waiting = more;
        search.settle(camera);
    }

    /// Takes in the addresses of a transaction.
    pub(crate) fn take_card(&mut self, card: Card) {
        if self.card_of == Some(card.at) {
            self.card = Some(card);
            self.card_waiting = false;
        }
    }

    /// Takes in the written form of an address.
    pub(crate) fn take_text(&mut self, id: u32, text: Option<String>) {
        self.texts.insert(id, text);
    }

    /// Takes in a transaction id: only the pinned one is shown.
    pub(crate) fn take_txid(&mut self, at: At, txid: String) {
        if self.card_of == Some(at) {
            self.txid = Some((at, txid));
        }
    }

    /// True if the searched address has a transaction in the blocks of the
    /// fold.
    pub(crate) fn holds(&self, fold: &Fold) -> bool {
        self.trail().is_some_and(|trail| {
            let at = trail.txs.partition_point(|at| at.0 < fold.first);
            trail.txs.get(at).is_some_and(|at| at.0 <= fold.last)
        })
    }

    /// Where the transactions of the searched address stand, in time order.
    pub(crate) fn dots(&self) -> &[Dot] {
        self.trail().map_or(&[], |trail| &trail.dots)
    }

    /// The dots of the searched address between two times, and one more on
    /// each side.
    pub(crate) fn dots_between(&self, from: f64, to: f64) -> &[Dot] {
        let dots = self.dots();

        &dots[between(dots, from, to)]
    }

    /// True if any of them is from one time up to another.
    pub(crate) fn any_between(&self, from: f64, to: f64) -> bool {
        let dots = self.dots();
        let at = dots.partition_point(|&dot| when(dot) < from);

        dots.get(at).is_some_and(|&dot| when(dot) < to)
    }

    /// The addresses have to be read again, as the chain changed: the search
    /// to ask for, if there is one.
    pub(crate) fn reset(&mut self) -> Option<String> {
        self.card_of = None;
        self.card = None;
        self.card_waiting = false;
        self.txid = None;
        self.texts.clear();
        self.wanted.clear();
        let search = self.search.as_mut()?;
        search.waiting = true;
        search.more = false;
        search.fresh = true;
        search.answer = None;

        Some(search.asked.clone())
    }
}

impl Shown {
    /// Searches the address of an id, as a click on it does.
    pub(crate) fn search_id(&mut self, id: u32) {
        let asked = format!("id {id}");
        let typed = match self.addresses.texts.get(&id) {
            Some(Some(text)) => text.clone(),
            _ => asked.clone(),
        };
        self.ask_search = Some(self.addresses.start(asked, typed));
        self.ask_newer = None;
        // What it finds shows on the map.
        self.tree = None;
    }

    /// Asks again for what may have changed with new blocks: the balance of
    /// the searched address and its transactions after those it has, and who
    /// spent what the pinned one paid.
    pub(crate) fn look_up_again(&mut self) {
        if let Some(search) = &mut self.addresses.search
            && !search.waiting
        {
            search.waiting = true;
            let last = match &search.answer {
                Some(Answer::Trail(trail)) => trail.txs.last(),
                _ => None,
            };
            match last {
                Some(&last) => self.ask_newer = Some((search.asked.clone(), last)),
                None => self.ask_search = Some(search.asked.clone()),
            }
        }
        if self.addresses.card.is_some() && !self.addresses.card_waiting {
            self.addresses.card_waiting = true;
            self.ask_card = self.addresses.card_of;
        }
    }

    /// Asks for the addresses of the pinned dot when it is another one.
    pub(crate) fn look_up_pin(&mut self) {
        let at = self.pin.as_ref().map(|pin| pin.seen().0);
        if at != self.addresses.card_of {
            self.addresses.card_of = at;
            self.addresses.card = None;
            self.addresses.card_waiting = at.is_some();
            self.ask_card = at;
            self.ask_txid = at;
        }
    }
}

/// The search box and what it found. True while the box has the keyboard.
pub(crate) fn search_bar(ui: &mut egui::Ui, shown: &mut Shown) -> bool {
    let addresses = &mut shown.addresses;
    let written = ui.add(
        egui::TextEdit::singleline(&mut addresses.typed)
            .id(Id::unique("search"))
            .hint_text("search an address...")
            .desired_width(280.0),
    );
    let text = addresses.typed.trim().to_string();
    if written.lost_focus() && ui.input(|input| input.key_pressed(Key::Enter)) && !text.is_empty() {
        shown.ask_search = Some(addresses.start(text.clone(), text));
        shown.ask_newer = None;
        shown.tree = None;
    }
    let typing = written.has_focus() || written.lost_focus();
    if !addresses.typed.is_empty() && ui.button("x").clicked() {
        addresses.typed.clear();
        addresses.search = None;
        // An empty one stops what is still coming.
        shown.ask_search = Some(String::new());
        shown.ask_newer = None;
    }
    let Some(search) = &addresses.search else {
        return typing;
    };
    let Some(answer) = &search.answer else {
        ui.weak("searching...");
        return typing;
    };
    let Answer::Trail(trail) = answer else {
        ui.weak("no such address");
        return typing;
    };
    let count = trail.txs.len() as u64;
    let plural = if count == 1 { "" } else { "s" };
    let so_far = if search.more { " so far..." } else { "" };
    ui.colored_label(GOLD, format!("{} tx{plural}{so_far}", grouped(count)));
    ui.weak(format!("balance {}", amount(trail.balance)));
    let Some(camera) = &mut shown.camera else {
        return typing;
    };
    for (label, later) in [("< earlier", false), ("later >", true)] {
        let (left, span) = camera.times();
        let time = next(&trail.dots, left + span / 2.0, later);
        let button = egui::Button::new(label).frame(false);
        if ui.add_enabled(time.is_some(), button).clicked()
            && let Some(time) = time
        {
            camera.go_to(time);
            shown.tree = None;
        }
    }

    typing
}

/// One row of the panel.
#[derive(Clone, Copy)]
enum Row<'a> {
    Title(&'static str),
    /// An address the coins came from.
    From(&'a Side),
    /// An address they went to.
    To(&'a Side),
    /// Nothing was spent: the coins are new.
    Mined,
}

fn rows(card: &Card) -> Vec<Row<'_>> {
    let mut rows = vec![Row::Title("came from")];
    if card.inputs.is_empty() {
        rows.push(Row::Mined);
    }
    rows.extend(card.inputs.iter().map(Row::From));
    rows.push(Row::Title("went to"));
    rows.extend(card.outputs.iter().map(Row::To));

    rows
}

/// The lines between the pinned dot and those its address row is about.
fn ties(map: &Map, at: Dot, row: Row) -> Vec<Gold> {
    let (side, from_them) = match row {
        Row::From(side) => (side, true),
        Row::To(side) => (side, false),
        Row::Title(_) | Row::Mined => return Vec::new(),
    };

    side.ties
        .iter()
        .filter_map(|&(block, tx)| map.dot(block, tx))
        .map(|other| {
            let (from, to) = if from_them { (other, at) } else { (at, other) };
            Gold {
                from,
                to,
                width: lines::width(side.amount),
            }
        })
        .collect()
}

/// What a row of the panel says, as painted.
fn paint(ui: &egui::Ui, rect: Rect, title: &str, under: &str, value: &str, colour: Color32) {
    let painter = ui.painter();
    let mono = FontId::monospace(13.0);
    painter.text(
        pos2(rect.min.x + 6.0, rect.min.y + 3.0),
        Align2::LEFT_TOP,
        title,
        mono.clone(),
        colour,
    );
    painter.text(
        pos2(rect.max.x - 6.0, rect.min.y + 3.0),
        Align2::RIGHT_TOP,
        value,
        mono,
        colour,
    );
    painter.text(
        pos2(rect.min.x + 6.0, rect.max.y - 3.0),
        Align2::LEFT_BOTTOM,
        under,
        FontId::proportional(11.0),
        Color32::from_gray(140),
    );
}

/// The rows of the card that are on screen. Returns the one pointed at, the
/// id of the one clicked, and the ids on screen.
fn list<'a>(
    ui: &mut egui::Ui,
    addresses: &Addresses,
    tree: Option<&TreeView>,
    card: &'a Card,
) -> (Option<Row<'a>>, Option<u32>, Vec<u32>) {
    let rows = rows(card);
    let from: HashSet<u32> = card.inputs.iter().map(|side| side.id).collect();
    // With a tree open it is the address whose way is lit.
    let marked = match tree {
        Some(view) => view.traced(),
        None => addresses.trail().map(|trail| trail.id),
    };
    let (mut pointed, mut clicked, mut seen) = (None, None, Vec::new());

    // Room is left under the rows for the hint.
    egui::ScrollArea::vertical()
        .max_height(ui.available_height() - 24.0)
        .auto_shrink(false)
        .show_rows(ui, ROW, rows.len(), |ui, range| {
            for (index, &row) in rows.iter().enumerate().take(range.end).skip(range.start) {
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
                let side = match row {
                    Row::Title(title) => {
                        ui.painter().text(
                            pos2(rect.min.x + 6.0, rect.max.y - 4.0),
                            Align2::LEFT_BOTTOM,
                            title,
                            FontId::proportional(12.0),
                            Color32::from_gray(140),
                        );
                        continue;
                    }
                    Row::Mined => {
                        paint(
                            ui,
                            rect,
                            "new coins",
                            "mined in this block",
                            "",
                            Color32::GRAY,
                        );
                        continue;
                    }
                    Row::From(side) | Row::To(side) => side,
                };
                seen.push(side.id);
                let response = ui.interact(rect, Id::unique(("row", index)), Sense::click());
                let gold = marked == Some(side.id);
                if gold {
                    ui.painter()
                        .rect_filled(rect, 4.0, GOLD.gamma_multiply(0.16));
                }
                if response.hovered() {
                    ui.painter()
                        .rect_filled(rect, 4.0, Color32::from_white_alpha(14));
                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    pointed = Some(row);
                }
                if response.clicked() {
                    clicked = Some(side.id);
                }
                let under = if matches!(row, Row::To(_)) && from.contains(&side.id) {
                    "change: back to an address it came from".to_string()
                } else {
                    let plural = if side.txs == 1 { "" } else { "s" };
                    format!("{} transaction{plural}", grouped(side.txs))
                };
                let colour = if gold { GOLD } else { Color32::from_gray(230) };
                paint(
                    ui,
                    rect,
                    &name(&addresses.texts, side.id, addresses.trouble),
                    &under,
                    &amount(side.amount),
                    colour,
                );
                if response.contains_pointer() {
                    let text = addresses.texts.get(&side.id).and_then(Option::as_deref);
                    copy_words(ui, rect, index, side.amount, text);
                }
            }
        });

    (pointed, clicked, seen)
}

/// The id of the pinned transaction, with a button that copies it, and what
/// it pays in all, `OP_RETURN` excluded.
fn id_and_total(ui: &mut egui::Ui, addresses: &Addresses, at: At) {
    ui.horizontal(|ui| {
        let txid = addresses.txid.as_ref().filter(|(of, _)| *of == at);
        let Some((_, txid)) = txid else {
            ui.weak(format!("tx id: {}", missing(addresses.trouble)));
            return;
        };
        let start = txid.get(..10).unwrap_or(txid);
        let end = txid.get(txid.len().saturating_sub(10)..).unwrap_or("");
        ui.weak("tx id");
        ui.monospace(format!("{start}...{end}"));
        if ui.small_button("copy").clicked() {
            ui.ctx().copy_text(txid.clone());
        }
    });
    if let Some(card) = addresses.card.as_ref().filter(|card| card.at == at) {
        let total = card
            .outputs
            .iter()
            .fold(0u64, |sum, side| sum.saturating_add(side.amount));
        ui.horizontal(|ui| {
            ui.label(format!("total {}", amount(total)));
            if ui.small_button("copy").clicked() {
                ui.ctx().copy_text(exact(total));
            }
        });
    }
}

/// An amount as it is copied: all eight decimals, and nothing else.
pub(crate) fn exact(satoshis: u64) -> String {
    format!("{}.{:08}", satoshis / 100_000_000, satoshis % 100_000_000)
}

/// The words at the bottom right of a row pointed at, which copy its amount
/// and, once it came, its address in full.
fn copy_words(ui: &egui::Ui, row: Rect, index: usize, satoshis: u64, address: Option<&str>) {
    let mut right = pos2(row.max.x - 6.0, row.max.y - 3.0);
    let id = Id::unique(("amount", index));
    right.x = copy_word(ui, right, id, "amount", &exact(satoshis)) - 8.0;
    if let Some(text) = address {
        let id = Id::unique(("copy", index));
        right.x = copy_word(ui, right, id, "address", text) - 8.0;
    }
    ui.painter().text(
        right,
        Align2::RIGHT_BOTTOM,
        "copy:",
        FontId::proportional(11.0),
        Color32::from_gray(140),
    );
}

/// A word that ends at `corner` and copies `text` when clicked. It reads
/// "copied" once it did. Returns where it starts.
fn copy_word(ui: &egui::Ui, corner: Pos2, id: Id, word: &str, text: &str) -> f32 {
    let last = Id::unique("copied");
    let done = ui.data(|data| data.get_temp::<(Id, String)>(last)) == Some((id, text.to_string()));
    let word = if done { "copied" } else { word };
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(word.to_string(), font, Color32::PLACEHOLDER);
    let spot = Align2::RIGHT_BOTTOM.anchor_size(corner, galley.size());
    let response = ui
        .interact(spot.expand(3.0), id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.clicked() {
        ui.ctx().copy_text(text.to_string());
        ui.data_mut(|data| data.insert_temp(last, (id, text.to_string())));
    }
    let colour = if response.hovered() {
        Color32::WHITE
    } else {
        Color32::from_gray(190)
    };
    ui.painter().galley(spot.min, galley, colour);

    spot.min.x
}

/// The panel of the pinned dot, over the right side of the map at `area`, and
/// the gold lines: the thread of the searched address as far as it is on
/// screen, and the ties of the row pointed at. `folded` when the map has no
/// single dots. `wanted` are the other ids on screen, whose texts are wanted
/// too.
pub(crate) fn over(
    ui: &egui::Ui,
    shown: &mut Shown,
    area: Rect,
    folded: bool,
    mut wanted: Vec<u32>,
) {
    let mut gold = Vec::new();
    if !folded && let Some(camera) = &shown.camera {
        let (left, span) = camera.times();
        let near = shown.lay.reach();
        let dots = shown
            .addresses
            .dots_between(left - near, left + span + near);
        gold.extend(dots.windows(2).map(|pair| Gold {
            from: pair[0],
            to: pair[1],
            width: THREAD,
        }));
    }

    if let Some(pin) = &shown.pin {
        let width = PANEL.min(area.width() / 2.0);
        let corner = pos2(area.max.x - width, area.min.y);
        let mut clicked = None;
        let (addresses, tree) = (&shown.addresses, shown.tree.as_ref());
        let (at, dot) = pin.seen();
        egui::Area::new(Id::unique("card"))
            .fixed_pos(corner)
            .fade_in(false)
            .show(ui.ctx(), |ui| {
                let frame = egui::Frame::new()
                    .fill(Color32::from_rgb(27, 29, 35))
                    .inner_margin(12);
                frame.show(ui, |ui| {
                    let inside = vec2(width - 24.0, area.height() - 24.0);
                    ui.set_min_size(inside);
                    ui.set_max_size(inside);
                    let when = date(i64::from(shown.map.header_time(at.0))).replace(" UTC", "");
                    ui.heading(egui::RichText::new(when).color(Color32::from_gray(235)));
                    ui.horizontal(|ui| {
                        ui.weak(format!(
                            "block {}, transaction {}",
                            grouped(u64::from(at.0)),
                            at.1
                        ));
                        if ui.small_button("copy block").clicked() {
                            ui.ctx().copy_text(at.0.to_string());
                        }
                    });
                    id_and_total(ui, addresses, at);
                    ui.add_space(8.0);
                    let Some(card) = &addresses.card else {
                        ui.weak("reading...");
                        return;
                    };
                    let (pointed, row, seen) = list(ui, addresses, tree, card);
                    ui.weak(if tree.is_some() {
                        "click a row: its way lights. again or Esc: let go"
                    } else {
                        "point at a row: its line lights. click: search it"
                    });
                    // The addresses mode has no dots to tie.
                    if let Some(pointed) = pointed
                        && shown.mode == Mode::Transactions
                        && shown.tree.is_none()
                    {
                        gold.extend(ties(&shown.map, dot, pointed));
                    }
                    clicked = row;
                    wanted.extend(seen);
                });
            });
        if let Some(id) = clicked {
            match &mut shown.tree {
                Some(view) => view.trace(id),
                None => shown.search_id(id),
            }
        }
    }

    // The loader is told which texts to fetch, when that changes.
    wanted.retain(|id| !shown.addresses.texts.contains_key(id));
    wanted.sort_unstable();
    wanted.dedup();
    if wanted != shown.addresses.wanted {
        shown.addresses.wanted.clone_from(&wanted);
        shown.ask_texts = Some(wanted);
    }
    shown.gold = gold;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dot(time: u32) -> Dot {
        Dot {
            clock: time,
            time,
            offset: 0.0,
            order: 0.5,
            big: 1.0,
            mined: 0,
        }
    }

    #[test]
    fn amounts_are_written_with_four_decimals_and_dust_in_full() {
        assert_eq!(amount(0), "0.0000 BTC");
        assert_eq!(amount(546), "0.00000546 BTC");
        assert_eq!(amount(231_000_000), "2.3100 BTC");
        assert_eq!(amount(123_456_789_000_000), "1,234,567.8900 BTC");
    }

    #[test]
    fn an_address_is_its_id_until_the_text_comes() {
        let mut texts = HashMap::new();
        assert_eq!(name(&texts, 7, None), "id 7: fetching...");
        assert_eq!(name(&texts, 7, Some("no peer yet")), "id 7: no peer yet");

        texts.insert(7, Some("1BoatSLRHtKNngkdXEeobR76b53LETtpyT".to_string()));
        assert_eq!(name(&texts, 7, None), "1BoatSLRHt...tpyT");
        texts.insert(7, None);
        assert_eq!(name(&texts, 7, None), "public key, no address");
    }

    #[test]
    fn the_thread_runs_one_past_each_side_of_the_view() {
        let dots = [dot(10), dot(20), dot(30), dot(40), dot(50)];

        assert_eq!(between(&dots, 25.0, 35.0), 1..4);
        assert_eq!(between(&dots, 0.0, 100.0), 0..5);
        assert_eq!(between(&dots, 60.0, 70.0), 4..5);
    }

    #[test]
    fn earlier_and_later_step_from_the_middle() {
        let dots = [dot(10), dot(20), dot(30)];

        assert_eq!(next(&dots, 20.0, false), Some(10.0));
        assert_eq!(next(&dots, 20.0, true), Some(30.0));
        assert_eq!(next(&dots, 10.0, false), None);
        assert_eq!(next(&dots, 30.0, true), None);
    }
}
