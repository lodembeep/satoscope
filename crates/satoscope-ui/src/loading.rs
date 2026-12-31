//! What the window says while something it asked for has not come: a bar where
//! it is known how much there is, and a turning ring where it is not. It stands
//! at the top of the view, and in its middle where the view shows nothing.

use egui::{Align2, Color32, Id, Rect, vec2};

use crate::fold::grouped;
use crate::ui::{Mode, Shown};

/// How wide the bar is, in points.
const BAR: f32 = 180.0;

/// What is being read, and how much of it has come, where that is known.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Loading {
    text: String,
    done: Option<(usize, usize)>,
}

impl Loading {
    fn unknown(text: &str) -> Self {
        Self {
            text: text.to_string(),
            done: None,
        }
    }
}

/// What the view still waits for: `rows` are the addresses on screen.
pub(crate) fn of(shown: &Shown, rows: &[u32]) -> Option<Loading> {
    let blocks = shown.map.blocks();
    if blocks == 0 {
        let why = shown.waiting.as_deref().unwrap_or("reading the index...");
        return Some(shown.reading.map_or_else(
            || Loading::unknown(why),
            |total| Loading {
                text: format!("reading the chain: block 0 of {}", grouped(total.into())),
                done: Some((0, total as usize)),
            },
        ));
    }
    if let Some(total) = shown.reading.map(|total| total as usize)
        && blocks < total
    {
        return Some(Loading {
            text: format!(
                "reading the chain: block {} of {}",
                grouped(blocks as u64),
                grouped(total as u64)
            ),
            done: Some((blocks, total)),
        });
    }
    // The tree says it by itself.
    if shown.tree.is_some() {
        return None;
    }
    let (left, span) = shown.camera?.times();
    match shown.mode {
        // A busy view has its dots at once, and its lines block by block.
        Mode::Transactions if shown.busy => (shown.reads_busy()
            && shown.map.busy_lacks(shown.map.blocks_in(left, left + span)))
        .then(|| Loading::unknown("reading the lines of this view...")),
        Mode::Transactions => shown
            .map
            .lacks(left, left + span)
            .then(|| Loading::unknown("reading this view...")),
        Mode::Addresses => {
            if shown.streams.lacks(shown.map.blocks_in(left, left + span)) {
                return Some(Loading::unknown("reading these addresses..."));
            }
            let come = shown.streams.come(rows);
            (come < rows.len()).then(|| Loading {
                text: format!("reading balances: {come} of {}", rows.len()),
                done: Some((come, rows.len())),
            })
        }
    }
}

/// Whether the view at hand has no block in it, so that nothing is drawn.
fn empty(shown: &Shown) -> bool {
    shown.camera.is_none_or(|camera| {
        let (left, span) = camera.times();
        shown.map.blocks_in(left, left + span).is_empty()
    })
}

/// Shows [`of`] over the view at `area`: in the middle of an empty one, and at
/// the top of any other.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn over(ui: &egui::Ui, shown: &Shown, area: Rect, rows: &[u32]) {
    let Some(loading) = of(shown, rows) else {
        return;
    };
    let (pivot, at) = if empty(shown) {
        (Align2::CENTER_CENTER, area.center())
    } else {
        (Align2::CENTER_TOP, area.center_top() + vec2(0.0, 8.0))
    };
    egui::Area::new(Id::unique("loading"))
        .pivot(pivot)
        .fixed_pos(at)
        .fade_in(false)
        .interactable(false)
        .show(ui.ctx(), |ui| {
            let frame = egui::Frame::new()
                .fill(Color32::from_rgb(27, 29, 35))
                .corner_radius(6)
                .inner_margin(8);
            frame.show(ui, |ui| {
                ui.horizontal(|ui| {
                    if let Some((done, all)) = loading.done {
                        let part = done as f32 / all.max(1) as f32;
                        ui.add(egui::ProgressBar::new(part).desired_width(BAR));
                    } else {
                        ui.spinner();
                    }
                    ui.add(egui::Label::new(loading.text).extend());
                });
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load::{Block, Update};

    fn block(height: u32) -> Block {
        Block {
            height,
            time: 1_000 + height * 600,
            clock: 1_000 + height * 600,
            gap: if height == 0 { 0 } else { 600 },
            txs: 1,
            out: 0,
            coins: Vec::new(),
        }
    }

    #[test]
    fn the_chain_is_told_as_it_comes() {
        let mut shown = Shown::new(1 << 30);
        assert_eq!(
            of(&shown, &[]),
            Some(Loading::unknown("reading the index..."))
        );
        assert!(empty(&shown));

        shown.take(Update::Reading { total: 3 });
        shown.take(Update::Blocks(vec![block(0)]));
        let told = of(&shown, &[]).unwrap();
        assert_eq!(told.done, Some((1, 3)));
        assert_eq!(told.text, "reading the chain: block 1 of 3");

        assert!(!empty(&shown));

        shown.take(Update::Blocks(vec![block(1), block(2)]));
        assert_eq!(of(&shown, &[]), None);
    }

    #[test]
    fn a_view_whose_dots_have_not_come_is_told() {
        let mut shown = Shown::new(1 << 30);
        shown.take(Update::Blocks(vec![block(0), block(1)]));
        // As a frame does.
        let (left, span) = shown.camera.unwrap().times();
        let asked = shown.map.wants(left, left + span).unwrap();
        assert_eq!(
            of(&shown, &[]),
            Some(Loading::unknown("reading this view..."))
        );

        let count = asked.len();
        shown.take(Update::Scope {
            blocks: asked,
            coins: vec![Vec::new(); count],
            outs: vec![vec![0]; count],
        });
        assert_eq!(of(&shown, &[]), None);

        shown.mode = Mode::Addresses;
        let told = of(&shown, &[7, 8]).unwrap();
        assert_eq!(told.done, Some((0, 2)));
    }
}
