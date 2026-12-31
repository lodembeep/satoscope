//! The map in a window: what `satoscope-ui` draws and how it is driven.

pub mod address;
mod app;
pub mod axes;
pub mod axis;
mod budget;
pub mod camera;
pub mod coins;
pub mod dots;
pub mod draw;
pub mod fold;
mod follow;
mod kept;
pub mod lines;
pub mod load;
pub mod loading;
mod machine;
pub mod map;
pub mod rows;
pub mod saved;
mod settings;
pub mod status;
pub mod streams;
pub mod syncer;
pub mod texts;
pub mod tree;
pub mod treeview;
pub mod ui;
mod warp;

pub use app::{Source, run};
pub use settings::{NAME as SETTINGS_NAME, Settings};
