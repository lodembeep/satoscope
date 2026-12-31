//! The play mode: the map draws itself from block 0 in chain order, like a
//! video. How far it has come, how fast it goes and what the view takes in.
//! No graphics card here.

/// The speeds, in seconds of the chain a second, with their names.
const SPEEDS: [(f64, &str); 11] = [
    (HOUR, "1 h/s"),
    (3.0 * HOUR, "3 h/s"),
    (6.0 * HOUR, "6 h/s"),
    (12.0 * HOUR, "12 h/s"),
    (DAY, "1 day/s"),
    (2.0 * DAY, "2 days/s"),
    (4.0 * DAY, "4 days/s"),
    (8.0 * DAY, "8 days/s"),
    (16.0 * DAY, "16 days/s"),
    (32.0 * DAY, "32 days/s"),
    (64.0 * DAY, "64 days/s"),
];
const HOUR: f64 = 3_600.0;
const DAY: f64 = 24.0 * HOUR;

/// The widest and the narrowest the view gets while dots are drawn.
const WIDEST: f64 = 14.0 * DAY;
const NARROWEST: f64 = 2.0 * DAY;
/// Where the newest stands across the view.
const HEAD: f64 = 0.8;
/// The most transactions of a view whose dots are read, with their sizes and
/// coin lines: with more in even the narrowest, they show bare.
pub(crate) const FULL: u64 = 5_000;
/// And how few bring the reading back.
const THINNED: u64 = 4_000;
/// The seconds the zoom in takes at the start.
const ZOOM: f64 = 1.5;

/// The speed, which stays from one play to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Speed(usize);

impl Default for Speed {
    /// One day a second.
    fn default() -> Self {
        Self(4)
    }
}

impl Speed {
    /// The seconds of the chain it goes a second.
    pub(crate) fn of_chain(self) -> f64 {
        SPEEDS[self.0].0
    }

    pub(crate) fn name(self) -> &'static str {
        SPEEDS[self.0].1
    }

    pub(crate) fn faster(&mut self) {
        self.0 = (self.0 + 1).min(SPEEDS.len() - 1);
    }

    pub(crate) fn slower(&mut self) {
        self.0 = self.0.saturating_sub(1);
    }
}

/// A play under way.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Play {
    /// The chain is drawn up to this time.
    pub(crate) at: f64,
    /// The days are too full to be read: dots show bare, with no size and no
    /// coin line.
    pub(crate) full: bool,
    /// The time across the view.
    span: f64,
    /// The view it zooms in from, its middle and the time across, and how much
    /// of the way is done.
    from: (f64, f64),
    zoomed: f64,
}

impl Play {
    /// A play that draws from the time `start` on, begun from a view of
    /// `left` and `span`.
    pub(crate) fn new(start: f64, (left, span): (f64, f64)) -> Self {
        Self {
            at: start,
            full: false,
            span: WIDEST,
            from: (left + span / 2.0, span),
            zoomed: 0.0,
        }
    }

    /// A play that goes on from `at`, on the view of `left` and `span` that
    /// one left: nothing moves before it does. A view that does not have it
    /// where a play does, stopped while zooming in, is zoomed in from.
    pub(crate) fn resume(at: f64, (left, span): (f64, f64), full: bool) -> Self {
        let mut play = Self {
            full,
            ..Self::new(at, (left, span))
        };
        if (left + HEAD * span - at).abs() < span * 1e-3 {
            play.span = span;
            play.zoomed = 1.0;
        }
        play
    }

    /// The left edge of the view and the time across.
    pub(crate) fn view(&self) -> (f64, f64) {
        let middle = self.at + (0.5 - HEAD) * self.span;
        if self.zoomed >= 1.0 {
            return (middle - self.span / 2.0, self.span);
        }
        // Eased at both ends, and even in the ratio of the spans.
        let part = self.zoomed * self.zoomed * (3.0 - 2.0 * self.zoomed);
        let span = self.from.1 * (self.span / self.from.1).powf(part);
        // The middle moves with the span, so that the start stays in view.
        let left_to_go = if (self.from.1 - self.span).abs() > 1.0 {
            (span - self.span) / (self.from.1 - self.span)
        } else {
            1.0 - part
        };
        let middle = middle + (self.from.0 - middle) * left_to_go;

        (middle - span / 2.0, span)
    }

    /// True while it is still zooming in.
    pub(crate) fn zooming(&self) -> bool {
        self.zoomed < 1.0
    }

    /// The view whose dots are to be held: the one on screen, or while it
    /// zooms in the one it goes to.
    pub(crate) fn held(&self) -> (f64, f64) {
        if self.zooming() {
            (self.at - HEAD * self.span, self.span)
        } else {
            self.view()
        }
    }

    /// Takes the view `part` of the way, in ratio, to the widest that holds
    /// few enough transactions to be read, or to the narrowest where none
    /// does. What is ahead of the head counts too: its dots are read as well.
    fn fit(&mut self, part: f64, count: impl Fn(f64, f64) -> u64) {
        let held = |span: f64| count(self.at - HEAD * span, self.at + (1.0 - HEAD) * span);
        let most = if self.full { THINNED } else { FULL };
        self.full = held(NARROWEST) > most;
        let mut target = if self.full { NARROWEST } else { WIDEST };
        if !self.full && held(WIDEST) > FULL {
            let (mut low, mut high) = (NARROWEST, WIDEST);
            for _ in 0..20 {
                let wide = f64::midpoint(low, high);
                if held(wide) > FULL {
                    high = wide;
                } else {
                    low = wide;
                }
            }
            target = low;
        }
        self.span *= (target / self.span).powf(part);
    }

    /// Goes on by `dt` seconds at `speed`, on a chain that ends at `last` and
    /// has `count` transactions between two times. True once all is drawn.
    pub(crate) fn step(
        &mut self,
        dt: f64,
        speed: Speed,
        last: f64,
        count: impl Fn(f64, f64) -> u64,
    ) -> bool {
        if self.zooming() {
            self.fit(1.0, count);
            self.zoomed = (self.zoomed + dt / ZOOM).min(1.0);
            return false;
        }
        self.at = (self.at + dt * speed.of_chain()).min(last);
        // It moves to the new width over some half a second.
        self.fit((dt * 4.0).min(1.0), count);

        self.at >= last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `per_day` transactions a day, at any time.
    fn steady(per_day: f64) -> impl Fn(f64, f64) -> u64 {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        move |from, to| ((to - from) / DAY * per_day) as u64
    }

    /// A play zoomed in, at the time `at`.
    fn under_way(at: f64) -> Play {
        let mut play = Play::new(at, (0.0, 100.0 * DAY));
        while play.zoomed < 1.0 {
            play.step(0.1, Speed::default(), 1e12, steady(1.0));
        }
        play
    }

    #[test]
    fn it_zooms_in_and_then_goes_a_day_a_second() {
        let mut play = Play::new(1_000.0 * DAY, (0.0, 100.0 * DAY));
        assert_eq!(play.view(), (0.0, 100.0 * DAY));
        for _ in 0..16 {
            assert!(!play.step(0.1, Speed::default(), 1e12, steady(1.0)));
        }
        assert!((play.at - 1_000.0 * DAY).abs() < 1.0);
        let (left, span) = play.view();
        assert!((span - WIDEST).abs() < 1.0);
        assert!((left - (play.at - HEAD * WIDEST)).abs() < 1.0);

        for _ in 0..10 {
            play.step(0.1, Speed::default(), 1e12, steady(1.0));
        }
        assert!((play.at - 1_001.0 * DAY).abs() < 1.0);
    }

    #[test]
    fn faster_and_slower_stop_at_the_ends() {
        let mut speed = Speed::default();
        assert_eq!(speed.name(), "1 day/s");
        speed.faster();
        assert_eq!(speed.name(), "2 days/s");
        for _ in 0..20 {
            speed.faster();
        }
        assert_eq!(speed.name(), "64 days/s");
        for _ in 0..20 {
            speed.slower();
        }
        assert_eq!(speed.name(), "1 h/s");
    }

    #[test]
    fn busier_days_narrow_the_view_and_then_show_bare_dots() {
        let mut play = under_way(1_000.0 * DAY);
        for _ in 0..100 {
            play.step(0.1, Speed::default(), 1e12, steady(1_000.0));
        }
        assert!(!play.full);
        // 5,000 of them in the view.
        assert!((play.view().1 - 5.0 * DAY).abs() < 0.1 * DAY);

        for _ in 0..100 {
            play.step(0.1, Speed::default(), 1e12, steady(10_000.0));
        }
        assert!(play.full);
        // It stays at its narrowest: columns of days go no further.
        assert!((play.view().1 - NARROWEST).abs() < 0.1 * DAY);
        // A little thinner does not flicker back.
        play.step(0.1, Speed::default(), 1e12, steady(3_000.0));
        assert!(play.full);
        // Thin enough, they are read again.
        play.step(0.1, Speed::default(), 1e12, steady(1_900.0));
        assert!(!play.full);
    }

    #[test]
    fn its_width_never_jumps() {
        let mut play = under_way(1_000.0 * DAY);
        let mut span = play.view().1;
        // Far more in a day than any view can read, all at once.
        for per_day in [100.0, 1_000_000.0, 100.0] {
            for _ in 0..100 {
                play.step(1.0 / 60.0, Speed::default(), 1e12, steady(per_day));
                let now = play.view().1;
                assert!(now / span < 1.2 && span / now < 1.2);
                assert!(now >= NARROWEST - 1.0);
                span = now;
            }
        }
    }

    #[test]
    fn it_ends_at_the_last_block() {
        let mut play = under_way(10.0 * DAY);
        let last = play.at + 0.25 * DAY;
        assert!(!play.step(0.1, Speed::default(), last, steady(1.0)));
        assert!(!play.step(0.1, Speed::default(), last, steady(1.0)));
        assert!(play.step(0.1, Speed::default(), last, steady(1.0)));
        assert!((play.at - last).abs() < 1e-6);
    }
}
