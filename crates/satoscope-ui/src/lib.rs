//! The map in a window: what `satoscope-ui` draws and how it is driven.

mod app;
pub mod axis;
pub mod camera;
pub mod draw;
pub mod load;
pub mod ui;

pub use app::run;
