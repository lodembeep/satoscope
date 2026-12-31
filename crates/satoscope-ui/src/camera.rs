//! Where the map looks: pan, zoom and the timeline. No screen is needed, so
//! all of it is tested.
//!
//! Time is in seconds since 1970. Up and down, the map is 0 to 1. Screen
//! places are in pixels from the top left of the map.

/// The least time across the view, in seconds.
pub const LEAST_SPAN: f64 = 60.0;
/// The least part of the height in the view.
pub const LEAST_HEIGHT: f64 = 0.001;
/// What is left free around the whole chain, as a factor of its size.
const MARGIN: f64 = 1.04;
/// The narrowest the mark on the timeline gets, so that it stays seen.
const LEAST_MARK: f64 = 2.0;

/// The size of the map on screen, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Size {
    /// Across.
    pub width: f64,
    /// Down.
    pub height: f64,
}

/// What of the map is on screen. It shows the whole chain until it is first
/// moved, and then stays put as the chain grows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera {
    /// The times of the first and the last block.
    chain: (f64, f64),
    /// The time in the middle.
    time: f64,
    /// The time across.
    span: f64,
    /// The height in the middle.
    middle: f64,
    /// The part of the height in the view.
    height: f64,
    /// Whether the view was moved by hand.
    moved: bool,
}

impl Camera {
    /// A view of the whole of a chain whose blocks go from `first` to `last`.
    #[must_use]
    pub fn new(first: f64, last: f64) -> Self {
        let mut camera = Self {
            chain: (first, last.max(first)),
            time: 0.0,
            span: LEAST_SPAN,
            middle: 0.5,
            height: MARGIN,
            moved: false,
        };
        camera.fit();
        camera
    }

    /// Takes in a chain that has grown or been reorganized.
    pub fn set_chain(&mut self, first: f64, last: f64) {
        self.chain = (first, last.max(first));
        if !self.moved {
            self.fit();
        }
    }

    /// Shows the whole chain again, and follows its growth.
    pub fn fit(&mut self) {
        let (first, last) = self.chain;
        self.time = f64::midpoint(first, last);
        self.span = self.most_span();
        self.middle = 0.5;
        self.height = MARGIN;
        self.moved = false;
    }

    fn most_span(&self) -> f64 {
        ((self.chain.1 - self.chain.0) * MARGIN).max(LEAST_SPAN)
    }

    /// The time at the left edge and the time across.
    #[must_use]
    pub fn times(&self) -> (f64, f64) {
        (self.time - self.span / 2.0, self.span)
    }

    /// The height at the top edge and the part of the height in the view.
    #[must_use]
    pub fn heights(&self) -> (f64, f64) {
        (self.middle - self.height / 2.0, self.height)
    }

    /// Where a time is across the screen.
    #[must_use]
    pub fn x(&self, time: f64, size: Size) -> f64 {
        let (left, span) = self.times();
        (time - left) / span * size.width
    }

    /// Where a height is down the screen.
    #[must_use]
    pub fn y(&self, at: f64, size: Size) -> f64 {
        let (top, height) = self.heights();
        (at - top) / height * size.height
    }

    /// The time under a place across the screen.
    #[must_use]
    pub fn time_at(&self, x: f64, size: Size) -> f64 {
        let (left, span) = self.times();
        left + x / size.width * span
    }

    /// The height under a place down the screen.
    #[must_use]
    pub fn height_at(&self, y: f64, size: Size) -> f64 {
        let (top, height) = self.heights();
        top + y / size.height * height
    }

    /// Drags the map by so many pixels.
    pub fn pan(&mut self, dx: f64, dy: f64, size: Size) {
        // A frame with no drag must not stop the view from following.
        if !drawable(size) || (dx == 0.0 && dy == 0.0) {
            return;
        }
        let was = self.time;
        self.time -= dx / size.width * self.span;
        self.middle -= dy / size.height * self.height;
        self.moved = true;
        self.hold(was);
    }

    /// Zooms in by `across` and `down` (under 1 zooms out). What is under
    /// `(x, y)` stays there, as far as the ends of the chain allow.
    pub fn zoom(&mut self, across: f64, down: f64, x: f64, y: f64, size: Size) {
        if !(drawable(size) && across > 0.0 && down > 0.0) {
            return;
        }
        let (time, at) = (self.time_at(x, size), self.height_at(y, size));
        let was = self.time;
        self.span = (self.span / across).clamp(LEAST_SPAN, self.most_span());
        self.height = (self.height / down).clamp(LEAST_HEIGHT, MARGIN);
        self.time = time - (x / size.width - 0.5) * self.span;
        self.middle = at - (y / size.height - 0.5) * self.height;
        // Zoomed all the way out, the whole height is in view again.
        if down < 1.0 && self.height >= MARGIN {
            self.middle = 0.5;
        }
        self.moved = true;
        self.hold(was);
    }

    /// Takes back a zoom or a drag up or down, as rings stand on the middle
    /// line and that is to stay in view.
    pub fn whole_height(&mut self) {
        self.height = MARGIN;
        self.middle = 0.5;
    }

    /// Shows exactly the time from `from` to `to`, even where that reaches past
    /// an end of the chain, as far as the zoom limits allow.
    pub fn show(&mut self, from: f64, to: f64) {
        self.span = (to - from).clamp(LEAST_SPAN, self.most_span());
        self.time = f64::midpoint(from, to);
        self.moved = true;
    }

    /// Shows exactly the heights from `from` to `to`, as far as the zoom
    /// limits allow.
    pub fn show_heights(&mut self, from: f64, to: f64) {
        self.height = (to - from).clamp(LEAST_HEIGHT, MARGIN);
        self.middle = f64::midpoint(from, to).clamp(0.0, 1.0);
        self.moved = true;
    }

    /// Puts a time in the middle.
    pub fn go_to(&mut self, time: f64) {
        self.time = time;
        self.moved = true;
        // A place asked for is inside the chain.
        self.hold(self.chain.0);
    }

    /// A move never takes the middle out of the chain. Where [`Camera::show`]
    /// left it outside, at `was`, it may come back but goes no further, and
    /// does not jump.
    fn hold(&mut self, was: f64) {
        let (first, last) = self.chain;
        self.time = self.time.clamp(first.min(was), last.max(was));
        self.middle = self.middle.clamp(0.0, 1.0);
    }

    /// The left and right ends of the part on screen, on a timeline `width`
    /// pixels wide that covers the whole chain.
    #[must_use]
    pub fn mark(&self, width: f64) -> (f64, f64) {
        let (first, last) = self.chain;
        let length = (last - first).max(1.0);
        let (left, span) = self.times();
        let place = |time: f64| ((time - first) / length * width).clamp(0.0, width);
        let (from, to) = (place(left), place(left + span));
        let wide = (to - from).max(LEAST_MARK.min(width));
        let start = (from - (wide - (to - from)) / 2.0).clamp(0.0, (width - wide).max(0.0));
        (start, start + wide)
    }

    /// Jumps to where the timeline was clicked.
    pub fn jump(&mut self, x: f64, width: f64) {
        if width > 0.0 {
            let (first, last) = self.chain;
            self.go_to(first + x / width * (last - first));
        }
    }
}

/// A minimised window has no size.
fn drawable(size: Size) -> bool {
    size.width >= 1.0 && size.height >= 1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = Size {
        width: 1000.0,
        height: 500.0,
    };
    const FIRST: f64 = 1_231_006_505.0;
    const LAST: f64 = 1_293_623_863.0;

    fn near(got: f64, want: f64) {
        assert!((got - want).abs() < 1e-3, "{got} is not {want}");
    }

    #[test]
    fn a_period_past_the_newest_block_is_shown_exactly() {
        let mut camera = Camera::new(FIRST, LAST);

        camera.show(LAST - 100.0, LAST + 900.0);

        assert_eq!(camera.times(), (LAST - 100.0, 1000.0));
    }

    #[test]
    fn a_drag_after_showing_past_an_end_does_not_jump() {
        let mut camera = Camera::new(FIRST, LAST);
        camera.show(LAST - 100.0, LAST + 900.0);

        camera.pan(10.0, 0.0, SIZE);
        near(camera.times().0, LAST - 110.0);

        // Further out is refused.
        camera.pan(-500.0, 0.0, SIZE);
        near(camera.times().0, LAST - 110.0);
    }

    #[test]
    fn it_opens_on_the_whole_chain() {
        let camera = Camera::new(FIRST, LAST);
        let x = |time| camera.x(time, SIZE);
        assert!(x(FIRST) > 0.0 && x(FIRST) < 30.0);
        assert!(x(LAST) < 1000.0 && x(LAST) > 970.0);
        assert!(camera.y(0.0, SIZE) > 0.0 && camera.y(1.0, SIZE) < 500.0);
    }

    #[test]
    fn it_follows_the_chain_until_it_is_moved() {
        let mut camera = Camera::new(FIRST, FIRST + 1000.0);
        camera.set_chain(FIRST, LAST);
        assert_eq!(camera, Camera::new(FIRST, LAST));
        camera.pan(10.0, 0.0, SIZE);
        let seen = camera.times();
        camera.set_chain(FIRST, LAST + 1e7);
        assert_eq!(camera.times(), seen);
        camera.fit();
        assert_eq!(camera, Camera::new(FIRST, LAST + 1e7));
    }

    #[test]
    fn a_zoom_keeps_what_is_under_the_pointer() {
        let mut camera = Camera::new(FIRST, LAST);
        let (time, at) = (camera.time_at(700.0, SIZE), camera.height_at(100.0, SIZE));
        camera.zoom(8.0, 2.0, 700.0, 100.0, SIZE);
        near(camera.x(time, SIZE), 700.0);
        near(camera.y(at, SIZE), 100.0);
    }

    #[test]
    fn the_height_zooms_alone_and_comes_back_whole() {
        let mut camera = Camera::new(FIRST, LAST);
        let times = camera.times();
        camera.zoom(1.0, 4.0, 500.0, 0.0, SIZE);
        assert_eq!(camera.times(), times);
        near(camera.heights().1, MARGIN / 4.0);

        camera.whole_height();
        assert_eq!(camera.heights(), Camera::new(FIRST, LAST).heights());

        camera.zoom(1.0, 4.0, 500.0, 0.0, SIZE);
        camera.zoom(1.0, 1e-3, 500.0, 0.0, SIZE);
        assert_eq!(camera.heights(), Camera::new(FIRST, LAST).heights());

        // A drag alone, at the whole height.
        camera.pan(0.0, 200.0, SIZE);
        camera.whole_height();
        assert_eq!(camera.heights(), Camera::new(FIRST, LAST).heights());
    }

    #[test]
    fn a_frame_with_no_drag_keeps_the_view_following() {
        let mut camera = Camera::new(FIRST, FIRST);
        camera.pan(0.0, 0.0, SIZE);
        camera.set_chain(FIRST, LAST);

        near(
            camera.times().0 + camera.times().1 / 2.0,
            f64::midpoint(FIRST, LAST),
        );
    }

    #[test]
    fn zoom_and_pan_have_ends() {
        let mut camera = Camera::new(FIRST, LAST);
        camera.zoom(1e30, 1e30, 500.0, 250.0, SIZE);
        near(camera.times().1, LEAST_SPAN);
        near(camera.heights().1, LEAST_HEIGHT);
        camera.zoom(1e-30, 1e-30, 500.0, 250.0, SIZE);
        near(camera.times().1, (LAST - FIRST) * MARGIN);
        camera.pan(1e12, -1e12, SIZE);
        near(camera.time_at(500.0, SIZE), FIRST);
        near(camera.height_at(250.0, SIZE), 1.0);
    }

    #[test]
    fn nothing_moves_in_a_window_with_no_size() {
        let mut camera = Camera::new(FIRST, LAST);
        let none = Size {
            width: 0.0,
            height: 0.0,
        };
        camera.pan(5.0, 5.0, none);
        camera.zoom(2.0, 2.0, 0.0, 0.0, none);
        camera.zoom(0.0, f64::NAN, 1.0, 1.0, SIZE);
        camera.jump(5.0, 0.0);
        assert_eq!(camera, Camera::new(FIRST, LAST));
    }

    #[test]
    fn a_chain_of_one_block_has_a_view() {
        let camera = Camera::new(FIRST, FIRST);
        near(camera.times().1, LEAST_SPAN);
        near(camera.x(FIRST, SIZE), 500.0);
        let (from, to) = camera.mark(800.0);
        assert!(from >= 0.0 && to <= 800.0 && to - from >= LEAST_MARK);
    }

    #[test]
    fn the_timeline_marks_the_view_and_jumps() {
        let mut camera = Camera::new(FIRST, LAST);
        assert_eq!(camera.mark(800.0), (0.0, 800.0));
        camera.zoom(1e30, 1.0, 500.0, 250.0, SIZE);
        camera.jump(800.0, 800.0);
        near(camera.time_at(500.0, SIZE), LAST);
        let (from, to) = camera.mark(800.0);
        near(to - from, LEAST_MARK);
        near(to, 800.0);
    }
}
