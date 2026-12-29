//! What egui draws over and around the map.

/// What the panels say.
#[derive(Debug, Default)]
pub struct Shown {
    /// The line at the top.
    pub status: String,
}

/// The panels of one frame.
pub fn panels(ui: &mut egui::Ui, shown: &Shown) {
    egui::Panel::top("top").show(ui, |ui| {
        ui.label(&shown.status);
    });
}
