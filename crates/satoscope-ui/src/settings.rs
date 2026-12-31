//! The switches of the settings panel, and the file they are kept in: a file of
//! the window's own, beside the config file, which it never writes.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::ops::RangeInclusive;
use std::path::Path;

/// The file's name, in the folder of the config file.
pub const NAME: &str = "window.toml";

/// The minutes without input that can be asked for before a warp.
pub(crate) const IDLE_MINUTES: RangeInclusive<u32> = 1..=120;

/// What can be switched in the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Each is a switch of its own.
pub struct Settings {
    /// Coin lines show. A followed thread shows either way.
    pub lines: bool,
    /// Dots show. They are pointed at and clicked either way, and a followed
    /// path shows its points.
    pub dots: bool,
    /// A dot's size shows what its transaction pays.
    pub sizes: bool,
    pub warp_at_opening: bool,
    pub warp_when_idle: bool,
    /// The minutes without input before that warp.
    pub idle_minutes: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            lines: true,
            dots: true,
            sizes: true,
            warp_at_opening: true,
            warp_when_idle: true,
            idle_minutes: 5,
        }
    }
}

impl Settings {
    /// What the file at `path` says, or the defaults where it is not there.
    pub(crate) fn read(path: &Path) -> Self {
        Self::parse(&fs::read_to_string(path).unwrap_or_default())
    }

    /// Lines of `name = value`. One with a name or a value it does not know
    /// changes nothing.
    fn parse(text: &str) -> Self {
        let mut settings = Self::default();
        for (name, value) in text.lines().filter_map(|line| line.split_once('=')) {
            let value = value.trim();
            let switch = match name.trim() {
                "coin_lines" => &mut settings.lines,
                "dots" => &mut settings.dots,
                "dot_sizes" => &mut settings.sizes,
                "warp_at_opening" => &mut settings.warp_at_opening,
                "warp_when_idle" => &mut settings.warp_when_idle,
                "idle_minutes" => {
                    if let Ok(minutes) = value.parse::<u32>() {
                        settings.idle_minutes =
                            minutes.clamp(*IDLE_MINUTES.start(), *IDLE_MINUTES.end());
                    }
                    continue;
                }
                _ => continue,
            };
            if let Ok(on) = value.parse() {
                *switch = on;
            }
        }

        settings
    }

    fn text(self) -> String {
        let mut text = String::from("# Written by the settings panel of the window.\n");
        for (name, on) in [
            ("coin_lines", self.lines),
            ("dots", self.dots),
            ("dot_sizes", self.sizes),
            ("warp_at_opening", self.warp_at_opening),
            ("warp_when_idle", self.warp_when_idle),
        ] {
            // Writing to a String cannot fail.
            let _ = writeln!(text, "{name} = {on}");
        }
        let _ = writeln!(text, "idle_minutes = {}", self.idle_minutes);

        text
    }

    /// Writes the file at `path`, making its folder if there is none.
    pub(crate) fn write(self, path: &Path) -> io::Result<()> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        // Whole or not at all.
        let new = path.with_extension("toml.new");
        fs::write(&new, self.text())?;
        fs::rename(new, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_written_is_read_back() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("satoscope").join(NAME);
        assert_eq!(Settings::read(&path), Settings::default());

        let settings = Settings {
            lines: false,
            dots: false,
            sizes: false,
            warp_at_opening: false,
            warp_when_idle: false,
            idle_minutes: 17,
        };
        settings.write(&path).unwrap();
        assert_eq!(Settings::read(&path), settings);
    }

    #[test]
    fn what_cannot_be_read_changes_nothing() {
        let settings = Settings::parse("dot_sizes = no\nfolder = false\nidle_minutes = x\n");
        assert_eq!(settings, Settings::default());
        assert_eq!(Settings::parse("idle_minutes = 0").idle_minutes, 1);
        assert!(!Settings::parse("coin_lines = false").lines);
    }
}
