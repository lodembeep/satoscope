//! How many coin lines a busy view draws: as many as the frames stay quick
//! with, found while running.

use std::time::Duration;

/// The lines it starts with, the fewest it goes down to and the most: what
/// the card is sure to hold.
// Tests start smaller: their blocks are made to overflow it.
const FIRST: usize = if cfg!(test) { 30_000 } else { 100_000 };
const FEWEST: usize = 10_000;
const MOST: usize = crate::lines::MOST;
/// Frames slower than this draw fewer, and quicker ones than that draw more.
const SLOW: Duration = Duration::from_millis(25);
const QUICK: Duration = Duration::from_millis(18);

/// The lines a busy view may draw.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Budget {
    lines: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self { lines: FIRST }
    }
}

impl Budget {
    /// Takes the time a frame of a busy view took.
    pub(crate) fn frame(&mut self, took: Duration) {
        // A pause is no frame: nothing was to be drawn.
        if took > 8 * SLOW {
            return;
        }
        if took > SLOW {
            self.lines = (self.lines - self.lines / 10).max(FEWEST);
        } else if took < QUICK {
            self.lines = (self.lines + self.lines / 100).min(MOST);
        }
    }

    /// The lines a frame may draw in all.
    pub(crate) fn lines(self) -> usize {
        self.lines
    }

    /// The most lines of each block, when `blocks` are in view. It holds for
    /// blocks read from now on, so that none on screen changes.
    pub(crate) fn per_block(self, blocks: u32) -> usize {
        (self.lines / blocks.max(1) as usize).max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_frames_draw_fewer_lines_and_quick_ones_more() {
        let mut budget = Budget::default();
        assert_eq!(budget.per_block(100), FIRST / 100);
        budget.frame(Duration::from_millis(40));
        assert_eq!(budget.per_block(1), FIRST / 10 * 9);
        budget.frame(Duration::from_millis(5));
        assert!(budget.per_block(1) > FIRST / 10 * 9);
        let held = budget.per_block(1);
        budget.frame(Duration::from_millis(20));
        budget.frame(Duration::from_secs(3));
        assert_eq!(budget.per_block(1), held);
        for _ in 0..1_000 {
            budget.frame(Duration::from_millis(40));
        }
        assert_eq!(budget.per_block(1), FEWEST);
        assert_eq!(budget.per_block(u32::MAX), 1);
    }
}
