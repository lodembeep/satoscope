//! What egui draws over and around the map, and what the mouse does on it.

use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, pos2, vec2};

use crate::axis::{date, ticks};
use crate::camera::{Camera, Size};
use crate::fold::{Fold, Level, btc, grouped, short};
use crate::load::Update;
use crate::map::Map;
use crate::syncer::Shared;

/// The nearest two time labels stand, in points.
const LABEL_GAP: f64 = 90.0;

/// The timeline's height, in points.
const TIMELINE_HEIGHT: f32 = 40.0;

/// The width of one bar of the timeline, in points.
const BAR: f32 = 2.0;

/// How far from a dot the mouse still points at it, in points.
const REACH: f64 = 5.0;

/// How much one point of scrolling zooms: a wheel notch of 50 points zooms by
/// about a quarter.
const ZOOM_PER_POINT: f32 = 0.0045;

/// The widest a ring gets, in points.
const MOST_RING: f64 = 46.0;
/// The narrowest, so that a quiet period is still seen.
const LEAST_RING: f64 = 6.0;
/// The least a period is wide to have its count written, in points.
const LABELLED: f64 = 36.0;

/// The colour of dots and ring rims.
const RIM: Color32 = Color32::from_rgb(122, 196, 242);

/// What the window shows.
#[derive(Debug)]
pub struct Shown {
    /// The dots.
    pub map: Map,
    /// Which part of them is on screen, once there is a block.
    pub camera: Option<Camera>,
    /// Why there is nothing to read, if so.
    pub waiting: Option<String>,
    /// What the sync says, or why there is none.
    pub sync: String,
    /// Where the sync writes its status, if one runs.
    pub sync_status: Option<Shared>,
}

impl Shown {
    /// An empty map that holds `most` dots at most.
    #[must_use]
    pub fn new(most: usize) -> Self {
        Self {
            map: Map::new(most),
            camera: None,
            waiting: None,
            sync: String::new(),
            sync_status: None,
        }
    }

    /// Takes in what the loader tells. True if the dots held are forgotten.
    pub fn take(&mut self, update: Update) -> bool {
        match update {
            Update::Waiting(why) => self.waiting = Some(why),
            Update::Reset => {
                self.map.clear();
                return true;
            }
            Update::Blocks(blocks) => {
                self.waiting = None;
                self.map.add(&blocks);
                if let Some((first, last)) = self.map.times() {
                    let (first, last) = (f64::from(first), f64::from(last));
                    match &mut self.camera {
                        Some(camera) => camera.set_chain(first, last),
                        None => self.camera = Some(Camera::new(first, last)),
                    }
                }
            }
        }

        false
    }

    /// The period the map is folded by when it is `width` points across, or
    /// `None` when transactions show one by one.
    #[must_use]
    pub fn fold_level(&self, width: f64) -> Option<Level> {
        let (left, span) = self.camera.as_ref()?.times();
        let count = self.map.count_before(left + span) - self.map.count_before(left);

        Level::of(span, width, count)
    }

    /// The line at the top.
    fn status(&self) -> String {
        if let Some(why) = &self.waiting {
            return why.clone();
        }
        if self.map.blocks() == 0 && !self.map.full() {
            return "Reading the index...".to_string();
        }
        let mut status = format!(
            "{} transactions in {} blocks",
            self.map.dots().len(),
            self.map.blocks()
        );
        if self.map.full() {
            status.push_str(". No more dots fit: the rest is not shown");
        }

        status
    }
}

/// The size of a part of the screen, in points.
fn size(rect: Rect) -> Size {
    Size {
        width: f64::from(rect.width()),
        height: f64::from(rect.height()),
    }
}

/// The panels of one frame. Returns where the map goes, in points.
pub fn panels(ui: &mut egui::Ui, shown: &mut Shown) -> Rect {
    egui::Panel::top("top").show(ui, |ui| {
        ui.label(shown.status());
    });
    egui::Panel::bottom("timeline").show(ui, |ui| {
        if !shown.sync.is_empty() {
            ui.label(&shown.sync);
        }
        timeline(ui, shown);
    });
    let mut area = Rect::NOTHING;
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE)
        .show(ui, |ui| area = map(ui, shown));

    area
}

/// A ring as it stands on screen.
#[derive(Debug, Clone, Copy)]
struct Ring {
    fold: Fold,
    centre: Pos2,
    radius: f32,
}

/// The rings in view. Their size depends on the zoom alone, not on where the
/// view stands.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn rings(map: &Map, camera: &Camera, level: Level, area: Rect) -> Vec<Ring> {
    let size = size(area);
    let (left, span) = camera.times();
    let Some((first, last)) = map.times() else {
        return Vec::new();
    };
    let (first, last) = (f64::from(first), f64::from(last));
    let widest = (level.nominal() / span * size.width * 0.9).min(MOST_RING);
    let most = map.folds().most(level).max(1) as f64;
    // A ring just outside still shows in part.
    let spare = span / size.width * MOST_RING;
    let y = area.min.y + camera.y(0.5, size) as f32;

    map.folds()
        .between(level, left - spare, left + span + spare)
        .iter()
        .map(|&fold| {
            // The first and newest rings stay inside the chain.
            let time = f64::midpoint(fold.start as f64, fold.end as f64).clamp(first, last);
            let across = (widest * (fold.txs as f64 / most).sqrt()).max(LEAST_RING);
            Ring {
                fold,
                centre: pos2(area.min.x + camera.x(time, size) as f32, y),
                radius: (across / 2.0) as f32,
            }
        })
        .collect()
}

/// The ring under the mouse, the nearest if two are.
fn ring_at(rings: &[Ring], mouse: Pos2) -> Option<Ring> {
    rings
        .iter()
        .filter(|ring| ring.centre.distance(mouse) <= ring.radius + 2.0)
        .min_by(|a, b| {
            let (a, b) = (a.centre.distance(mouse), b.centre.distance(mouse));
            a.total_cmp(&b)
        })
        .copied()
}

/// Draws the middle line and the rings on it, with their counts when there is
/// room.
fn draw_rings(
    painter: &egui::Painter,
    rings: &[Ring],
    line: f32,
    labelled: bool,
    hovered: Option<Ring>,
) {
    painter.hline(
        painter.clip_rect().x_range(),
        line,
        Stroke::new(1.0, Color32::from_white_alpha(26)),
    );
    for ring in rings {
        let hovered = hovered.is_some_and(|other| other.fold.start == ring.fold.start);
        let (alpha, rim, width, text) = if hovered {
            (110, Color32::from_rgb(235, 247, 255), 2.0, Color32::WHITE)
        } else {
            (56, RIM, 1.5, Color32::from_rgb(160, 166, 176))
        };
        let fill = Color32::from_rgba_unmultiplied(122, 196, 242, alpha);
        painter.circle(ring.centre, ring.radius, fill, Stroke::new(width, rim));
        if labelled {
            painter.text(
                pos2(ring.centre.x, ring.centre.y - ring.radius - 7.0),
                Align2::CENTER_BOTTOM,
                short(ring.fold.txs),
                FontId::proportional(11.0),
                text,
            );
        }
    }
}

/// What is told of a ring that is pointed at.
fn about(level: Level, fold: &Fold) -> String {
    let transactions = if fold.txs == 1 {
        "transaction"
    } else {
        "transactions"
    };
    let first = grouped(u64::from(fold.first));
    let blocks = if fold.first == fold.last {
        format!("block {first}")
    } else {
        format!("blocks {first} to {}", grouped(u64::from(fold.last)))
    };

    format!(
        "{}\n{} {transactions}\n{blocks}\n{} in outputs, change included\nclick: open its {}",
        level.title(fold.start),
        grouped(fold.txs),
        btc(fold.out),
        level.opens()
    )
}

/// The map itself: drag, wheel, time labels, the rings and what is pointed at.
/// Single dots are drawn under it.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn map(ui: &mut egui::Ui, shown: &mut Shown) -> Rect {
    let area = ui.available_rect_before_wrap();
    let response = ui.allocate_rect(area, Sense::click_and_drag());
    let size = size(area);
    if let Some(camera) = &mut shown.camera {
        let drag = response.drag_delta();
        camera.pan(f64::from(drag.x), f64::from(drag.y), size);
        if let Some(mouse) = response.hover_pos() {
            let scroll = ui.input(|input| input.smooth_scroll_delta.y);
            if scroll != 0.0 {
                let across = f64::from((scroll * ZOOM_PER_POINT).exp());
                let at = mouse - area.min;
                camera.zoom(across, 1.0, f64::from(at.x), f64::from(at.y), size);
            }
        }
    }
    // Before anything is drawn, so that the frame shows where a click leads.
    let clicked = response.clicked().then(|| response.interact_pointer_pos());
    if let Some(mouse) = clicked.flatten()
        && let Some(level) = shown.fold_level(size.width)
        && let Some(camera) = &mut shown.camera
        && let Some(ring) = ring_at(&rings(&shown.map, camera, level, area), mouse)
    {
        camera.show(ring.fold.start as f64, ring.fold.end as f64);
    }

    let level = shown.fold_level(size.width);
    let Some(camera) = &shown.camera else {
        return area;
    };
    let (left, span) = camera.times();
    let painter = ui.painter_at(area);
    for tick in ticks(left, span, size.width, LABEL_GAP) {
        let x = area.min.x + camera.x(tick.time as f64, size) as f32;
        painter.vline(
            x,
            area.y_range(),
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

    let pointed = if let Some(level) = level {
        let rings = rings(&shown.map, camera, level, area);
        let hovered = response
            .hover_pos()
            .and_then(|mouse| ring_at(&rings, mouse));
        let line = area.min.y + camera.y(0.5, size) as f32;
        let labelled = level.nominal() / span * size.width >= LABELLED;
        draw_rings(&painter, &rings, line, labelled, hovered);
        // A ring takes a click.
        if hovered.is_some() && !response.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }

        hovered.map(|ring| about(level, &ring.fold))
    } else {
        let found = response.hover_pos().and_then(|mouse| {
            let at = mouse - area.min;
            let reach = (
                REACH / size.width * span,
                REACH / size.height * camera.heights().1,
            );
            shown.map.at(
                camera.time_at(f64::from(at.x), size),
                camera.height_at(f64::from(at.y), size),
                reach,
            )
        });

        found.map(|found| {
            format!(
                "{}\nblock {}, transaction {}",
                date(i64::from(found.time)),
                found.block,
                found.tx
            )
        })
    };
    if let Some(text) = pointed {
        response.on_hover_text_at_pointer(text);
    }

    area
}

/// How busy each period is, as bars along the timeline. The square root
/// keeps the quiet first year visible beside the busy months.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn bars(painter: &egui::Painter, rect: Rect, map: &Map) {
    let parts = (rect.width() / BAR) as usize;
    for (part, share) in map.activity(parts).into_iter().enumerate() {
        if share == 0.0 {
            continue;
        }
        let x = rect.min.x + part as f32 * rect.width() / parts as f32;
        let tall = (share.sqrt() * rect.height()).max(1.0);
        painter.rect_filled(
            Rect::from_min_max(pos2(x, rect.max.y - tall), pos2(x + BAR, rect.max.y)),
            0.0,
            Color32::from_rgb(45, 90, 140),
        );
    }
}

/// The whole chain in a strip, with what is on screen marked. A click or a
/// drag on it moves there.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn timeline(ui: &mut egui::Ui, shown: &mut Shown) {
    let (rect, response) = ui.allocate_exact_size(
        vec2(ui.available_width(), TIMELINE_HEIGHT),
        Sense::click_and_drag(),
    );
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 2.0, Color32::from_gray(24));
    let (Some(camera), Some((first, last))) = (&mut shown.camera, shown.map.times()) else {
        return;
    };
    let width = f64::from(rect.width());
    if let Some(mouse) = response.interact_pointer_pos() {
        camera.jump(f64::from(mouse.x - rect.min.x), width);
    }
    bars(&painter, rect, &shown.map);
    let (first, length) = (f64::from(first), f64::from(last - first).max(1.0));
    for tick in ticks(first, length, width, LABEL_GAP) {
        let x = rect.min.x + ((tick.time as f64 - first) / length * width) as f32;
        painter.text(
            pos2(x + 3.0, rect.center().y),
            Align2::LEFT_CENTER,
            tick.label,
            FontId::proportional(11.0),
            Color32::from_gray(220),
        );
    }
    let (from, to) = camera.mark(width);
    let mark = Rect::from_x_y_ranges(
        rect.min.x + from as f32..=rect.min.x + to as f32,
        rect.y_range(),
    );
    painter.rect_stroke(
        mark,
        2.0,
        Stroke::new(1.5, Color32::from_rgb(120, 180, 240)),
        egui::StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::draw::lay_out;
    use crate::load::Block;

    fn blocks() -> Vec<Block> {
        vec![Block {
            height: 0,
            time: 1000,
            gap: 0,
            txs: 2,
            out: 0,
        }]
    }

    /// Two years of a block a day, the newest with many transactions.
    fn years() -> Shown {
        let blocks: Vec<Block> = (0..730)
            .map(|height| Block {
                height,
                time: 1_231_006_505 + height * 86_400,
                gap: if height == 0 { 0 } else { 86_400 },
                txs: if height == 729 { 900 } else { 1 },
                out: 5_000_000_000,
            })
            .collect();
        let mut shown = Shown::new(10_000);
        shown.take(Update::Blocks(blocks));

        shown
    }

    const AREA: Rect = Rect {
        min: pos2(0.0, 0.0),
        max: pos2(1280.0, 600.0),
    };

    #[test]
    fn the_whole_chain_is_rings_of_months_on_one_line() {
        let shown = years();
        assert_eq!(shown.fold_level(1280.0), Some(Level::Month));

        let camera = shown.camera.unwrap();
        let rings = rings(&shown.map, &camera, Level::Month, AREA);

        // 3 January 2009 to 1 January 2011 touches 25 months.
        assert_eq!(rings.len(), 25);
        assert!(rings.iter().all(|ring| (ring.centre.y - 300.0).abs() < 0.1));
        assert!(rings[24].radius > rings[0].radius);
        assert!(rings.iter().all(|ring| ring.radius >= 3.0));
    }

    #[test]
    fn a_rings_size_stays_as_the_view_moves() {
        let shown = years();
        let mut camera = shown.camera.unwrap();
        let before = rings(&shown.map, &camera, Level::Month, AREA);
        camera.pan(300.0, 0.0, size(AREA));
        let after = rings(&shown.map, &camera, Level::Month, AREA);

        let same = after
            .iter()
            .find(|ring| ring.fold.start == before[0].fold.start)
            .unwrap();
        assert!((same.radius - before[0].radius).abs() < 1e-6);
    }

    #[test]
    fn a_ring_shows_its_period_then_single_dots() {
        let mut shown = years();
        let camera = shown.camera.as_mut().unwrap();
        let month = rings(&shown.map, camera, Level::Month, AREA)[5];
        assert_eq!(ring_at(&[month], month.centre).unwrap().fold, month.fold);
        assert!(ring_at(&[month], month.centre + vec2(30.0, 0.0)).is_none());

        #[allow(clippy::cast_precision_loss)]
        let (from, to) = (month.fold.start as f64, month.fold.end as f64);
        camera.show(from, to);

        assert_eq!(camera.times(), (from, to - from));
        assert_eq!(shown.fold_level(1280.0), Some(Level::Day));
        shown.camera.as_mut().unwrap().show(from, from + 3_600.0);
        assert_eq!(shown.fold_level(1280.0), None);
    }

    #[test]
    fn one_transaction_and_one_block_are_told_as_one() {
        let one = Fold {
            start: 1_231_006_505,
            end: 1_231_010_105,
            txs: 1,
            out: 5_000_000_000,
            first: 5,
            last: 5,
        };
        let told = about(Level::Hour, &one);
        assert!(told.contains("\n1 transaction\nblock 5\n"), "{told}");

        let two = Fold {
            txs: 2,
            last: 6,
            ..one
        };
        let told = about(Level::Hour, &two);
        assert!(told.contains("\n2 transactions\nblocks 5 to 6\n"), "{told}");
    }

    /// Lays out one frame of a window 1280 points by 720 after `events`.
    /// Returns where the map goes and the cursor asked for.
    fn frame(
        context: &egui::Context,
        shown: &mut Shown,
        events: Vec<egui::Event>,
    ) -> (Rect, egui::CursorIcon) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))),
            events,
            ..Default::default()
        };
        let (mut laid, output) = lay_out(context, input, shown);
        laid.textures.clear();

        (laid.map, output.cursor_icon)
    }

    #[test]
    fn a_ring_takes_the_hand_and_a_click_opens_it() {
        let mut shown = years();
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        let (area, _) = frame(&context, &mut shown, Vec::new());
        let camera = shown.camera.unwrap();
        let ring = rings(&shown.map, &camera, Level::Month, area)[5];
        let button = |pressed| egui::Event::PointerButton {
            pos: ring.centre,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };

        let beside = ring.centre + vec2(0.0, 100.0);
        let moved = vec![egui::Event::PointerMoved(beside)];
        assert_eq!(
            frame(&context, &mut shown, moved).1,
            egui::CursorIcon::Default
        );
        let moved = vec![egui::Event::PointerMoved(ring.centre)];
        assert_eq!(
            frame(&context, &mut shown, moved).1,
            egui::CursorIcon::PointingHand
        );

        frame(&context, &mut shown, vec![button(true)]);
        frame(&context, &mut shown, vec![button(false)]);

        #[allow(clippy::cast_precision_loss)]
        let period = (ring.fold.start as f64, ring.fold.end as f64);
        let (left, span) = shown.camera.unwrap().times();
        assert_eq!((left, left + span), period);
    }

    #[test]
    fn blocks_end_a_wait_and_start_the_view() {
        let mut shown = Shown::new(10);
        assert!(!shown.take(Update::Waiting("no index".to_string())));
        assert_eq!(shown.status(), "no index");

        assert!(!shown.take(Update::Blocks(blocks())));

        assert_eq!(shown.status(), "2 transactions in 1 blocks");
        assert!(shown.camera.is_some());
    }

    #[test]
    fn a_reset_forgets_the_dots() {
        let mut shown = Shown::new(10);
        shown.take(Update::Blocks(blocks()));

        assert!(shown.take(Update::Reset));

        assert_eq!(shown.map.dots(), []);
    }

    #[test]
    fn a_map_too_small_says_so() {
        let mut shown = Shown::new(1);
        shown.take(Update::Blocks(blocks()));

        assert!(shown.status().contains("not shown"));
    }
}
