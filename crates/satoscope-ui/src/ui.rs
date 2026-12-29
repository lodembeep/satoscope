//! What egui draws over and around the map, and what the mouse does on it.

use egui::{Align2, Color32, FontId, Rect, Sense, Stroke, pos2, vec2};

use crate::axis::{date, ticks};
use crate::camera::{Camera, Size};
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

/// The map itself: drag, wheel, time labels and what is pointed at. The dots
/// are drawn under it.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn map(ui: &mut egui::Ui, shown: &mut Shown) -> Rect {
    let area = ui.available_rect_before_wrap();
    let response = ui.allocate_rect(area, Sense::click_and_drag());
    let Some(camera) = &mut shown.camera else {
        return area;
    };
    let size = size(area);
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

    let pointed = response.hover_pos().and_then(|mouse| {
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
    if let Some(found) = pointed {
        response.on_hover_text_at_pointer(format!(
            "{}\nblock {}, transaction {}",
            date(i64::from(found.time)),
            found.block,
            found.tx
        ));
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
    use crate::load::Block;

    fn blocks() -> Vec<Block> {
        vec![Block {
            height: 0,
            time: 1000,
            gap: 0,
            txs: 2,
        }]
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
