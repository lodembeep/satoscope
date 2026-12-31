//! What egui draws over and around the map, and what the mouse does on it.

use std::fmt::Write as _;
use std::ops::Range;
use std::path::PathBuf;

use egui::epaint::CubicBezierShape;
use egui::{Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, pos2, vec2};

use crate::address::{self, Addresses, GOLD};
use crate::axes::{Axes, Lay};
use crate::axis::{civil, date, days, ticks};
use crate::camera::{Camera, LEAST_SPAN, Size};
use crate::coins::{At, Coin};
use crate::dots;
use crate::fold::{Fold, Folds, Level, Link, btc, grouped, short};
use crate::follow;
use crate::lines::Gold;
use crate::load::PATH_TXS;
use crate::load::Update;
use crate::loading;
use crate::map::{Dot, Found, Map, RADIUS, REACH};
use crate::settings::{IDLE_MINUTES, Settings};
use crate::streams::{self, Streams};
use crate::syncer::Shared;
use crate::treeview::{self, TreeView};
use crate::warp::{FULL, Speed, Warp};

/// The nearest two time labels stand, in points.
pub(crate) const LABEL_GAP: f64 = 90.0;

/// The timeline's height, in points.
const TIMELINE_HEIGHT: f32 = 40.0;

/// The width of one bar of the timeline, in points.
const BAR: f32 = 2.0;

/// How long the dots take to slide from one pair of axes to another, in
/// seconds.
const SLIDE: f64 = 0.3;

/// How much one point of scrolling zooms: a wheel notch of 50 points zooms by
/// about a quarter.
pub(crate) const ZOOM_PER_POINT: f32 = 0.0045;

/// The widest a ring gets, in points.
const MOST_RING: f64 = 46.0;
/// The narrowest, so that a quiet period is still seen.
const LEAST_RING: f64 = 6.0;
/// The least a period is wide to have its count written, in points.
const LABELLED: f64 = 36.0;

/// The most rings a view locked on them takes in: more would be a solid band,
/// and each is drawn in every frame.
const MOST_RINGS: f64 = 1_500.0;

/// What the middle of the map says with all that draws transactions off.
const NOTHING_SHOWS: &str = "dots and coin lines are off: see settings";

/// The window as it was before a warp that started by itself.
#[derive(Debug)]
struct Away {
    camera: Camera,
    mode: Mode,
    kept: Option<Kept>,
    tree: Option<TreeView>,
}

/// The most dots a lit path goes through.
const MOST_LIT: usize = 500;

/// The colour of dots and ring rims.
const RIM: Color32 = Color32::from_rgb(122, 196, 242);

/// The colour of the ring on a pinned dot.
const PINNED: Color32 = GOLD;

/// A transaction that was clicked: its ways stay lit until it is let go.
#[derive(Debug, Clone)]
pub struct Pin {
    /// The block it is in.
    pub block: u32,
    /// Its place in the block.
    pub tx: u32,
    /// Where it stands.
    dot: Dot,
    /// The coins on its ways, as far as they have been seen. They hold their
    /// own ends, so they stay when the map lets the scope go.
    coins: Vec<Coin>,
    /// How many transactions its ways stop short of at their limit, at least.
    left_out: u32,
    /// The point of its path looked at, where that is another than itself.
    chosen: Option<(At, Dot)>,
}

impl Pin {
    /// The transaction looked at and its dot: a point of the path that was
    /// clicked, or else the pinned one.
    pub(crate) fn seen(&self) -> (At, Dot) {
        self.chosen.unwrap_or(((self.block, self.tx), self.dot))
    }

    /// The pin of the dot found.
    fn new(map: &Map, found: Found) -> Self {
        let mut pin = Self {
            block: found.block,
            tx: found.tx,
            dot: found.dot,
            coins: Vec::new(),
            left_out: 0,
            chosen: None,
        };
        pin.look(map);

        pin
    }

    /// Whether a transaction is on its path.
    fn holds(&self, at: At) -> bool {
        (self.block, self.tx) == at
            || self
                .coins
                .iter()
                .any(|coin| coin.maker == at || coin.spender == at)
    }

    /// Adds the coins on its ways that the map now holds. None is taken away,
    /// so a lit way does not shrink as the view moves.
    fn look(&mut self, map: &Map) {
        for coin in map.path(self.block, self.tx, MOST_LIT).unwrap_or_default() {
            if !self.coins.contains(&coin) {
                self.coins.push(coin);
            }
        }
    }
}

/// The places of the dots of a view, read or not: see [`Map::places`]. So
/// dots show without waiting, in a warp and out of one.
#[derive(Debug, Default)]
pub(crate) struct Bare {
    /// The blocks they are of.
    blocks: Range<u32>,
    pub(crate) dots: Vec<Dot>,
    /// Changes whenever they are made anew and not only added to.
    pub(crate) id: u64,
    /// The [`Map::sized`] they were placed at.
    sized: u64,
}

impl Bare {
    /// Has the places of the blocks of `need`, [`dots::MOST`] of them at the
    /// most: see [`Bare::cover_within`].
    fn cover(&mut self, map: &Map, need: Range<u32>) {
        self.cover_within(map, need, dots::MOST as u64);
    }

    /// Has the places of the blocks of `need`: those that follow are added,
    /// and all is made anew where it is not there, holds more behind than is
    /// needed, or would hold more than `most` dots. None where `need` alone
    /// has more.
    fn cover_within(&mut self, map: &Map, need: Range<u32>, most: u64) {
        let anew = need.start < self.blocks.start
            || need.start > self.blocks.end
            || self.blocks.end as usize > map.blocks()
            || map.txs_before(need.start) - map.txs_before(self.blocks.start)
                > map.txs_before(need.end) - map.txs_before(need.start)
            || map.txs_before(need.end.max(self.blocks.end)) - map.txs_before(self.blocks.start)
                > most
            // Sizes came for a busy view, or went.
            || self.sized != map.sized();
        self.sized = map.sized();
        // As many as the card is sure to hold.
        if map.txs_before(need.end) - map.txs_before(need.start) > most {
            self.clear();
            return;
        }
        if anew {
            self.dots.clear();
            self.blocks = need.start..need.start;
            self.id += 1;
        }
        if need.end > self.blocks.end {
            map.places(self.blocks.end..need.end, &mut self.dots);
            self.blocks.end = need.end;
        }
    }

    /// Which of [`Bare::dots`] to draw for the blocks of `need`: all but those
    /// of `read`, whose dots are drawn as read, with their sizes.
    pub(crate) fn around(
        &self,
        map: &Map,
        need: Range<u32>,
        read: Range<u32>,
    ) -> [Range<usize>; 2] {
        let start = need.start.clamp(self.blocks.start, self.blocks.end);
        let end = need.end.clamp(start, self.blocks.end);
        let from = read.start.clamp(start, end);
        let to = read.end.clamp(from, end);
        let first = map.txs_before(self.blocks.start);
        let at = |block: u32| {
            usize::try_from(map.txs_before(block) - first)
                .map_or(self.dots.len(), |at| at.min(self.dots.len()))
        };

        [at(start)..at(from), at(to)..at(end)]
    }

    /// Lets them go.
    fn clear(&mut self) {
        if !self.dots.is_empty() || !self.blocks.is_empty() {
            *self = Self {
                id: self.id + 1,
                ..Self::default()
            };
        }
    }
}

/// What a warp showed when it ended, held on screen until the view is zoomed
/// or changed: ending one changes nothing to look at.
#[derive(Debug, Clone, Copy)]
struct Kept {
    /// The view it ended on, its left edge and the time across.
    view: (f64, f64),
    /// The chain stays drawn up to here until the view moves.
    until: f64,
    /// Too much is in view to read: the dots show bare.
    full: bool,
}

/// What a dot or a row stands for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// A dot is a transaction, a line is a coin.
    #[default]
    Transactions,
    /// A row is an address, a bar is a transaction.
    Addresses,
}

/// What the lock holds, whatever the zoom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    /// Dots, on these axes.
    Dots(Axes),
    /// Rings of this period.
    Rings(Level),
}

/// What the window shows.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)] // Each says a thing of its own.
pub struct Shown {
    /// The dots.
    pub map: Map,
    /// Which part of them is on screen, once there is a block.
    pub camera: Option<Camera>,
    /// Why there is nothing to read, if so.
    pub waiting: Option<String>,
    /// How many blocks the loader has to read, once it said so.
    pub(crate) reading: Option<u32>,
    /// The scope that stays while the scale is locked, whatever the zoom.
    pub lock: Option<Lock>,
    /// The period the map was folded by when it was last drawn: what the lock
    /// takes hold of.
    folded: Option<Level>,
    /// The times the view was stopped at, where the locked scope goes no
    /// further out.
    stopped: Option<(f64, f64)>,
    /// The warp under way, if one is.
    warp: Option<Warp>,
    /// The places of its dots.
    pub(crate) bare: Bare,
    /// What is left of it on screen once it has ended.
    kept: Option<Kept>,
    /// What to come back to, while a warp that started by itself has the
    /// window.
    away: Option<Away>,
    /// How fast a warp goes, kept from one to the next.
    speed: Speed,
    /// Whether a warp starts by itself: at opening, and when no input came for
    /// a while.
    pub screensaver: bool,
    /// Set once the warp of this opening has started, or input came first.
    opened: bool,
    /// When input last came and when the frame before was drawn, in seconds of
    /// the window's clock.
    touched: Option<f64>,
    drawn_at: f64,
    /// Set from the input that stops a warp until it is over, so that it does
    /// nothing else.
    swallow: bool,
    /// Where the warp buttons are.
    controls: Rect,
    /// What is switched in the settings panel.
    pub settings: Settings,
    /// Where that is kept, if anywhere, and why it was not.
    settings_file: Option<PathBuf>,
    settings_error: Option<String>,
    /// Whether the panel is open, and where its button and it are.
    settings_open: bool,
    settings_button: Rect,
    settings_panel: Rect,
    /// What the sync says, or why there is none.
    pub sync: String,
    /// Where the sync writes its status, if one runs.
    pub sync_status: Option<Shared>,
    /// Where the machine is below the least asked of it.
    pub(crate) machine: Option<String>,
    /// The blocks to ask the loader for, as a frame found it has no dots for
    /// them.
    pub ask: Option<Range<u32>>,
    /// Those of a view too busy for that, and the most coin lines of each:
    /// see [`Map::busy_wants`].
    pub ask_busy: Option<(Range<u32>, usize)>,
    /// Whether the view is such a one.
    pub(crate) busy: bool,
    /// The transaction whose whole way to ask the loader for.
    pub ask_path: Option<At>,
    /// The bytes of a copy of the map, for the loader to save.
    pub save: Option<Vec<u8>>,
    /// The transaction whose addresses to ask the loader for.
    pub ask_card: Option<At>,
    /// The search to ask the loader for.
    pub ask_search: Option<String>,
    /// The searched address and its last transaction, to ask the loader for
    /// those after it.
    pub ask_newer: Option<(String, At)>,
    /// The ids whose written addresses the loader is to fetch, in place of
    /// those asked before.
    pub ask_texts: Option<Vec<u32>>,
    /// The transaction whose id is wanted.
    pub ask_txid: Option<At>,
    /// What is known of addresses.
    pub addresses: Addresses,
    /// How the dots are laid out this frame.
    pub lay: Lay,
    /// When the last slide of the dots began, while single dots show.
    slid: Option<f64>,
    /// Which of the two modes is on.
    pub mode: Mode,
    /// What the addresses mode holds.
    pub streams: Streams,
    /// The blocks to ask the loader for, for the addresses of their
    /// transactions.
    pub ask_flows: Option<Range<u32>>,
    /// The ids whose balances to ask the loader for, in place of those asked
    /// before.
    pub ask_history: Option<Vec<u32>>,
    /// The money tree that is open, in place of the map.
    pub tree: Option<TreeView>,
    /// The transaction whose tree to ask the loader for.
    pub ask_tree: Option<At>,
    /// The gold lines of this frame.
    pub gold: Vec<Gold>,
    /// The dot clicked, if one is.
    pub pin: Option<Pin>,
    /// The coins to draw bright: those of the pinned dot, or else of the one
    /// pointed at.
    pub lit: Vec<Coin>,
}

impl Shown {
    /// An empty map that may take `room` bytes.
    #[must_use]
    pub fn new(room: u64) -> Self {
        Self {
            map: Map::new(room),
            camera: None,
            waiting: None,
            reading: None,
            lock: None,
            folded: None,
            stopped: None,
            warp: None,
            bare: Bare::default(),
            kept: None,
            away: None,
            speed: Speed::default(),
            screensaver: false,
            opened: false,
            touched: None,
            drawn_at: 0.0,
            swallow: false,
            controls: Rect::NOTHING,
            settings: Settings::default(),
            settings_file: None,
            settings_error: None,
            settings_open: false,
            settings_button: Rect::NOTHING,
            settings_panel: Rect::NOTHING,
            sync: String::new(),
            sync_status: None,
            machine: None,
            ask: None,
            ask_busy: None,
            busy: false,
            ask_path: None,
            save: None,
            ask_card: None,
            ask_search: None,
            ask_newer: None,
            ask_texts: None,
            ask_txid: None,
            addresses: Addresses::default(),
            lay: Lay::default(),
            slid: None,
            mode: Mode::default(),
            streams: Streams::default(),
            ask_flows: None,
            ask_history: None,
            tree: None,
            ask_tree: None,
            gold: Vec::new(),
            pin: None,
            lit: Vec::new(),
        }
    }

    /// Pins the transaction at `at`, or lets the pin go with none.
    pub(crate) fn pin_at(&mut self, at: Option<At>) {
        let found = at.and_then(|(block, tx)| {
            let dot = self.map.dot(block, tx)?;
            Some(Found {
                block,
                tx,
                time: dot.time,
                dot,
            })
        });
        // Clicked again, its tree opens.
        if let Some(found) = found
            && self
                .pin
                .as_ref()
                .is_some_and(|pin| pin.seen().0 == (found.block, found.tx))
        {
            self.open_tree((found.block, found.tx));
            return;
        }
        self.pin = found.map(|found| Pin::new(&self.map, found));
        // The way beyond the scope is read from the index.
        self.ask_path = at;
    }

    /// Takes in what the loader tells. True if the dots held are forgotten.
    pub fn take(&mut self, update: Update) -> bool {
        match update {
            Update::Waiting(why) => self.waiting = Some(why),
            Update::Reading { total } => self.reading = Some(total),
            Update::Reset => {
                self.map.clear();
                self.away = None;
                self.reading = None;
                self.ask = None;
                self.ask_path = None;
                // Another transaction may stand where it did.
                self.pin = None;
                self.lit.clear();
                self.gold.clear();
                self.ask_card = None;
                self.ask_texts = None;
                self.ask_txid = None;
                self.ask_search = self.addresses.reset();
                self.ask_newer = None;
                self.streams = Streams::default();
                self.ask_flows = None;
                self.ask_history = None;
                // Another transaction may stand where it did.
                self.tree = None;
                self.ask_tree = None;
                return true;
            }
            Update::Restored(saved) => {
                self.map.restore(*saved);
                return self.take(Update::Blocks(Vec::new()));
            }
            Update::Mark { hash } => self.save = Some(self.map.save(hash)),
            Update::Blocks(blocks) => {
                self.waiting = None;
                self.map.add(&blocks);
                if !blocks.is_empty() {
                    self.look_up_again();
                    self.streams.stale();
                    // New blocks may spend what it paid.
                    self.ask_tree = self.tree.as_ref().map(TreeView::at);
                }
                if let Some((first, last)) = self.map.times() {
                    let (first, last) = (f64::from(first), f64::from(last));
                    match &mut self.camera {
                        Some(camera) => camera.set_chain(first, last),
                        None => self.camera = Some(Camera::new(first, last)),
                    }
                }
            }
            Update::Flows { blocks, txs } => self.streams.take_flows(blocks, txs),
            Update::History { id, steps } => self.streams.take_history(id, steps),
            Update::Tree(tree) => self.tree_came(tree),
            Update::Scope {
                blocks,
                coins,
                outs,
            } => {
                self.map.set_scope(blocks, &coins, &outs);
                self.look();
            }
            Update::Outgoing { blocks, coins } => {
                self.map.add_outgoing(blocks, &coins);
                self.look();
            }
            Update::Busy {
                start,
                coins,
                outs,
                all,
            } => self.map.set_busy(start, &coins, &outs, &all),
            Update::Path {
                at,
                coins,
                left_out,
            } => {
                // The pin may have moved on since it was asked.
                if let Some(pin) = &mut self.pin
                    && (pin.block, pin.tx) == at
                {
                    pin.coins = self.map.placed(&coins);
                    pin.left_out = left_out;
                    // Nothing that was lit goes out.
                    pin.look(&self.map);
                }
            }
            Update::Card(card) => self.addresses.take_card(card),
            Update::Search { text, found } => {
                self.addresses
                    .found(&self.map, self.camera.as_mut(), &text, found);
            }
            Update::More {
                text,
                balance,
                txs,
                more,
            } => {
                let piece = (balance, txs.as_slice(), more);
                self.addresses
                    .add(&self.map, self.camera.as_mut(), &text, piece);
            }
            Update::Text { id, text } => self.addresses.take_text(id, text),
            Update::Txid { at, txid } => self.addresses.take_txid(at, txid),
            Update::TextTrouble(why) => self.addresses.trouble = why,
        }

        false
    }

    /// Lays the dots out by `axes` at the time `now`: they slide there from
    /// the axes before. True while they are on the way.
    #[allow(clippy::cast_possible_truncation)]
    fn slide(&mut self, axes: Axes, now: f64) -> bool {
        let since = match self.slid {
            // None showed before: they stand there at once.
            None => {
                self.lay = Lay::still(axes);
                now - SLIDE
            }
            Some(_) if axes != self.lay.to => {
                self.lay = Lay {
                    from: self.lay.to,
                    to: axes,
                    done: 0.0,
                };
                now
            }
            Some(since) => since,
        };
        self.slid = Some(since);
        self.lay.done = ((now - since) / SLIDE).clamp(0.0, 1.0) as f32;

        self.lay.done < 1.0
    }

    /// Adds what the map now holds to the way of the pin.
    fn look(&mut self) {
        if let Some(pin) = &mut self.pin {
            pin.look(&self.map);
        }
    }

    /// Whether dots not read show by their places.
    pub(crate) fn shows_bare(&self) -> bool {
        self.mode == Mode::Transactions && self.tree.is_none() && !self.bare.dots.is_empty()
    }

    /// Whether the dots are a warp's: one under way, or what one left.
    fn warping(&self) -> bool {
        self.warp.is_some() || self.kept.is_some()
    }

    /// Ends the warp where it stands, and keeps what it shows.
    fn stop_warp(&mut self) {
        if let (Some(warp), Some(camera)) = (self.warp.take(), self.camera) {
            self.kept = Some(Kept {
                view: camera.times(),
                until: warp.at,
                full: warp.full,
            });
        }
    }

    /// Lets go of what a warp left once the view is another one. Moved
    /// across, it stays in dots and all the chain is drawn.
    fn let_go(&mut self) {
        let (Some(kept), Some(camera)) = (&mut self.kept, self.camera) else {
            return;
        };
        let (left, span) = camera.times();
        let zoomed = (span - kept.view.1).abs() > kept.view.1 * 1e-9;
        if zoomed || self.mode != Mode::Transactions || self.tree.is_some() {
            self.kept = None;
        } else if (left - kept.view.0).abs() > 1e-3 {
            kept.view.0 = left;
            kept.until = f64::INFINITY;
            kept.full = self.map.count_before(left + span) - self.map.count_before(left) > FULL;
        }
    }

    /// The time the chain is drawn up to: all of it, outside a warp.
    pub(crate) fn until(&self) -> f64 {
        self.warp
            .map(|warp| warp.at)
            .or(self.kept.map(|kept| kept.until))
            .unwrap_or(f64::INFINITY)
    }

    /// A warp that started by itself ends at the first touch, of the mouse or
    /// a key, and the window is as it was left. The touch does nothing else.
    pub(crate) fn come_back(&mut self, input: &mut egui::RawInput) {
        use egui::Event;
        let touched = input.events.iter().any(|event| {
            matches!(
                event,
                Event::PointerMoved(_)
                    | Event::PointerButton { .. }
                    | Event::MouseWheel { .. }
                    | Event::Zoom(_)
                    | Event::Key { pressed: true, .. }
                    | Event::Text(_)
                    | Event::Touch { .. }
            )
        });
        if !touched {
            return;
        }
        let Some(away) = self.away.take() else {
            return;
        };
        self.warp = None;
        self.kept = away.kept;
        self.mode = away.mode;
        self.tree = away.tree;
        let mut camera = away.camera;
        // Blocks may have come in the meantime.
        if let Some((first, last)) = self.map.times() {
            camera.set_chain(first.into(), last.into());
        }
        self.camera = Some(camera);
        // The wait for the next one starts anew.
        self.touched = None;
        input
            .events
            .retain(|event| matches!(event, Event::PointerMoved(_) | Event::PointerGone));
    }

    /// Starts a warp by itself, keeping what the window showed.
    fn start_away(&mut self) {
        if let (None, Some(camera)) = (&self.away, self.camera) {
            self.away = Some(Away {
                camera,
                mode: self.mode,
                kept: self.kept,
                tree: self.tree.take(),
            });
        }
        self.start_warp(None);
    }

    /// Starts a warp at the time `from`, what came before it drawn already,
    /// or at block 0 without one.
    fn start_warp(&mut self, from: Option<f64>) {
        let (Some(camera), Some((first, last))) = (self.camera, self.map.times()) else {
            return;
        };
        let (first, last) = (f64::from(first), f64::from(last));
        let start = from.map_or(first, |from| from.clamp(first, last));
        self.mode = Mode::Transactions;
        self.tree = None;
        self.kept = None;
        self.gold.clear();
        self.warp = Some(Warp::new(start, camera.times()));
    }

    /// Takes the switches from the file at `path`, and keeps them there.
    pub(crate) fn keep_settings_in(&mut self, path: PathBuf) {
        self.settings = Settings::read(&path);
        self.settings_file = Some(path);
    }

    /// The warp button: what a warp left goes on from its newest point, and
    /// any other view warps from its left edge.
    fn warp_from_here(&mut self) {
        let (Some(camera), Some((_, last))) = (self.camera, self.map.times()) else {
            return;
        };
        let view = camera.times();
        // Moved across since, or all drawn, it has nowhere to go on from.
        let left = self.kept.filter(|kept| kept.until < f64::from(last));
        self.start_warp(Some(left.map_or(view.0, |kept| kept.until)));
        if let Some(kept) = left {
            self.warp = Some(Warp::resume(kept.until, view, kept.full));
        }
    }

    /// Whether anything of a busy view shows that is to be read.
    pub(crate) fn reads_busy(&self) -> bool {
        self.settings.lines || (self.settings.dots && self.settings.sizes)
    }

    /// The size a dot `big` times the smallest is drawn at.
    fn seen_big(&self, big: f32) -> f32 {
        if self.settings.sizes { big } else { 1.0 }
    }

    /// The axes the dots are locked on, if they are.
    fn locked_axes(&self) -> Option<Axes> {
        match self.lock {
            Some(Lock::Dots(axes)) => Some(axes),
            _ => None,
        }
    }

    /// Whether the locked scope can take in a view: a scope has room for all
    /// that would be read for its dots, or its rings are few enough. Always so
    /// when nothing is locked.
    fn fits(&self, (left, span): (f64, f64)) -> bool {
        // A warp has a view of its own, and what it left stays until zoomed.
        if self.warping() {
            return true;
        }
        let axes = match self.lock.filter(|_| self.mode == Mode::Transactions) {
            Some(Lock::Dots(axes)) => axes,
            Some(Lock::Rings(level)) => return span <= MOST_RINGS * level.nominal(),
            None => return true,
        };
        let near = f64::from(axes.column());
        let held = self.map.count_before(left + span + near) - self.map.count_before(left - near);
        // A scope takes the blocks of the view alone, however big.
        let alone = axes.column() == 0 && self.map.blocks_in(left, left + span).len() <= 1;

        held <= self.map.scope_txs() || alone
    }

    /// The period the map is folded by when it is `width` points across, or
    /// `None` when transactions show one by one.
    #[must_use]
    pub fn fold_level(&self, width: f64) -> Option<Level> {
        let (left, span) = self.camera.as_ref()?.times();
        // A warp is in dots from its first frame on, and so is what it left.
        if self.warping() {
            return None;
        }
        // Locked, the view stays in its scope. The addresses mode has no lock.
        match self.lock.filter(|_| self.mode == Mode::Transactions) {
            Some(Lock::Rings(level)) => return Some(level),
            Some(Lock::Dots(_)) => return None,
            None => {}
        }
        let count = self.map.count_before(left + span) - self.map.count_before(left);

        let count = usize::try_from(count).unwrap_or(usize::MAX);

        Level::of(span, width, count, self.map.most_dots())
    }

    /// The line at the top.
    fn status(&self) -> String {
        if let Some(why) = &self.waiting {
            return why.clone();
        }
        if self.map.blocks() == 0 {
            return "Reading the index...".to_string();
        }
        let mut status = format!(
            "{} transactions in {} blocks",
            self.map.txs(),
            self.map.blocks()
        );
        if let Some(before) = self.map.left_out() {
            status.push_str(". Arcs of hours and days before ");
            status.push_str(&date(before));
            status.push_str(" do not fit in memory and are left out");
        }
        if let Some(camera) = self
            .camera
            .filter(|_| self.busy && self.mode == Mode::Transactions && self.settings.lines)
        {
            let (left, span) = camera.times();
            let need = self.map.blocks_in(left, left + span);
            let (drawn, all) = self.map.busy_shown(need);
            if drawn < all {
                // Short: the buttons are beside it. Writing to a String cannot fail.
                let (drawn, all) = (short(drawn as u64), short(all as u64));
                let _ = write!(status, ". Lines: the biggest {drawn} of {all}");
            }
        }
        if let Some(pin) = self.pin.as_ref().filter(|pin| pin.left_out > 0) {
            // Writing to a String cannot fail.
            let _ = write!(
                status,
                ". The path stops at {PATH_TXS} transactions: at least {} more are left out",
                grouped(u64::from(pin.left_out))
            );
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

/// A period the view is inside: its name, and when it starts and ends.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Crumb {
    name: String,
    start: i64,
    end: i64,
}

/// The periods that hold the view from `left` that is `span` across, widest
/// first: the year, month, day and hour of its middle, as far as the view is
/// no longer than each.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn crumbs(left: f64, span: f64) -> Vec<Crumb> {
    const DAY: i64 = 86_400;
    let middle = (left + span / 2.0) as i64;
    let (year, ..) = civil(middle.div_euclid(DAY));
    let (day_start, day_end) = Level::Day.period(middle);
    let title = Level::Day.title(day_start);
    // "5 Jul 2012": the day and the month, then the month alone.
    let mut words = title.split(' ');
    let day = words.next().unwrap_or_default();
    let short = words.next().unwrap_or_default();
    let (month_start, month_end) = Level::Month.period(middle);
    let hour = Level::Hour.period(middle);
    let periods = [
        Crumb {
            name: year.to_string(),
            start: days(year, 1, 1) * DAY,
            end: days(year + 1, 1, 1) * DAY,
        },
        Crumb {
            name: short.to_string(),
            start: month_start,
            end: month_end,
        },
        Crumb {
            name: format!("{day} {short}"),
            start: day_start,
            end: day_end,
        },
        Crumb {
            name: format!("{:02}:00", hour.0.rem_euclid(DAY) / 3_600),
            start: hour.0,
            end: hour.1,
        },
    ];

    periods
        .into_iter()
        .take_while(|crumb| span <= (crumb.end - crumb.start) as f64 * 1.01)
        .collect()
}

/// One step out: to the narrowest period around that is wider than the view,
/// or else to the whole chain.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn step_out(camera: &mut Camera) {
    let (left, span) = camera.times();
    let wider = crumbs(left, span)
        .into_iter()
        .rev()
        .find(|crumb| (crumb.end - crumb.start) as f64 > span * 1.01);
    let mut next = *camera;
    if let Some(crumb) = wider {
        next.show(crumb.start as f64, crumb.end as f64);
    }
    // A period longer than the chain changes nothing.
    if next == *camera {
        camera.fit();
    } else {
        *camera = next;
    }
}

/// Where the view is, as periods from the widest down. A click on one goes
/// there.
#[allow(clippy::cast_precision_loss)]
fn trail(ui: &mut egui::Ui, shown: &mut Shown) {
    let Some(camera) = &mut shown.camera else {
        return;
    };
    let (left, span) = camera.times();
    // A way on the map closes the tree that stands over it.
    if ui.add(egui::Button::new("All").frame(false)).clicked() {
        camera.fit();
        shown.tree = None;
    }
    for crumb in crumbs(left, span) {
        ui.label("\u{203a}");
        if ui.add(egui::Button::new(crumb.name).frame(false)).clicked() {
            camera.show(crumb.start as f64, crumb.end as f64);
            shown.tree = None;
        }
    }
}

/// What the input of a frame and its time do to the warp: stop it, start it,
/// or move it on.
fn warp_on(ui: &egui::Ui, shown: &mut Shown) {
    // Escape closes the settings, and does nothing else then.
    if shown.settings_open
        && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        shown.settings_open = false;
    }
    let (now, any, press, held, wheel, escape, pointer) = ui.input(|input| {
        let press = input.events.iter().find_map(|event| match event {
            egui::Event::PointerButton {
                pos, pressed: true, ..
            } => Some(*pos),
            _ => None,
        });
        let wheel = input
            .events
            .iter()
            .any(|event| matches!(event, egui::Event::MouseWheel { .. } | egui::Event::Zoom(_)));
        // What is left of an input in the frames after it.
        let held = input.pointer.any_down()
            || input.pointer.any_released()
            || input.smooth_scroll_delta.y != 0.0
            || (input.zoom_delta() - 1.0).abs() > 0.0;
        let any = !input.events.is_empty() || input.pointer.any_down();
        let escape = input.key_pressed(egui::Key::Escape);
        let pointer = input.pointer.latest_pos();
        (input.time, any, press, held, wheel, escape, pointer)
    });
    let touched = *shown.touched.get_or_insert(now);
    if any {
        shown.touched = Some(now);
    }
    shown.opened |= press.is_some() || wheel;
    shown.swallow &= held;
    // The settings are used without stopping a warp.
    let on_settings = |at: Pos2| {
        shown.settings_button.contains(at)
            || (shown.settings_open && shown.settings_panel.contains(at))
    };
    let outside = press.is_some_and(|press| !shown.controls.contains(press) && !on_settings(press));
    let wheel_on_map = wheel && !pointer.is_some_and(on_settings);
    if shown.warp.is_some() && (outside || wheel_on_map || escape) {
        shown.stop_warp();
        shown.swallow = true;
    }

    let blocks = shown.map.blocks();
    let read = shown.reading.is_none_or(|total| blocks >= total as usize);
    if shown.screensaver && shown.warp.is_none() && blocks > 0 && read {
        let idle = f64::from(shown.settings.idle_minutes) * 60.0;
        let left = idle - (now - touched);
        let first = !shown.opened;
        shown.opened = true;
        if first && shown.settings.warp_at_opening {
            shown.start_warp(None);
        } else if shown.settings.warp_when_idle {
            if left <= 0.0 && !any && !first {
                shown.start_away();
            } else {
                let left = std::time::Duration::from_secs_f64(left.max(1.0));
                ui.ctx().request_repaint_after(left);
            }
        }
    }

    // A stall does not make it jump.
    let dt = (now - shown.drawn_at).clamp(0.0, 0.1);
    shown.drawn_at = now;
    let last = u32::try_from(blocks)
        .ok()
        .and_then(|blocks| shown.map.dot(blocks.checked_sub(1)?, 0));
    let (Some(warp), Some(last)) = (&mut shown.warp, last) else {
        shown.warp = None;
        return;
    };
    let map = &shown.map;
    // It waits for nothing: what is not read yet shows bare.
    let done = warp.step(dt, shown.speed, last.clock.into(), |from, to| {
        map.count_before(to) - map.count_before(from)
    });
    let (left, span) = warp.view();
    if let Some(camera) = &mut shown.camera {
        camera.show(left, left + span);
        camera.whole_height();
    }
    if done {
        // All is drawn: it stays, for as long again before another.
        shown.stop_warp();
        shown.touched = Some(now);
    }
    ui.ctx().request_repaint();
}

/// Warp, or stop and the speed.
fn warp_buttons(ui: &mut egui::Ui, shown: &mut Shown) {
    let buttons = ui.horizontal(|ui| {
        if shown.warp.is_none() {
            if ui.button("warp").clicked() {
                shown.warp_from_here();
            }
            return;
        }
        if ui.button("stop").clicked() {
            shown.stop_warp();
        }
        if ui.button("slower").clicked() {
            shown.speed.slower();
        }
        ui.label(shown.speed.name());
        if ui.button("faster").clicked() {
            shown.speed.faster();
        }
    });
    shown.controls = buttons.response.rect;
}

/// The panels of one frame. Returns where the map goes, in points.
pub fn panels(ui: &mut egui::Ui, shown: &mut Shown) -> Rect {
    warp_on(ui, shown);
    let mut typing = false;
    egui::Panel::top("top").show(ui, |ui| {
        ui.horizontal(|ui| {
            typing = address::search_bar(ui, shown);
            ui.separator();
            for (mode, name) in [
                (Mode::Transactions, "Transactions"),
                (Mode::Addresses, "Addresses"),
            ] {
                if ui.selectable_value(&mut shown.mode, mode, name).clicked() {
                    // Points of a path are looked at on the map alone.
                    if let Some(pin) = &mut shown.pin {
                        pin.chosen = None;
                    }
                    shown.tree = None;
                }
            }
            if shown.mode == Mode::Transactions {
                lock_button(ui, shown);
            }
            warp_buttons(ui, shown);
            ui.separator();
            trail(ui, shown);
            let right = egui::Layout::right_to_left(egui::Align::Center);
            ui.with_layout(right, |ui| {
                let button = ui.selectable_label(shown.settings_open, "settings");
                if button.clicked() {
                    shown.settings_open = !shown.settings_open;
                }
                shown.settings_button = button.rect;
                ui.label(shown.status());
            });
        });
    });
    egui::Panel::bottom("timeline").show(ui, |ui| {
        // On a line of its own: the one at the top has no room for it.
        if let Some(machine) = &shown.machine {
            ui.label(machine);
        }
        if !shown.sync.is_empty() {
            ui.label(&shown.sync);
        }
        timeline(ui, shown);
    });
    let mut area = Rect::NOTHING;
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE)
        .show(ui, |ui| {
            // The tree stands in place of either mode.
            let (folded, rows) = if shown.tree.is_some() {
                area = treeview::show(ui, shown, typing);
                (true, Vec::new())
            } else {
                match shown.mode {
                    Mode::Transactions => {
                        area = map(ui, shown, typing);
                        let folded = shown.fold_level(f64::from(area.width())).is_some();
                        (folded, Vec::new())
                    }
                    // It has no thread lines: the searched address has a row.
                    Mode::Addresses => {
                        let (all, rows) = streams::show(ui, shown, typing);
                        area = all;
                        (true, rows)
                    }
                }
            };
            loading::over(ui, shown, area, &rows);
            // A warp draws the chain alone.
            if shown.warp.is_none() {
                address::over(ui, shown, area, folded, rows);
            }
            settings_panel(ui, shown, area);
        });

    area
}

/// A ring as it stands on screen.
#[derive(Debug, Clone, Copy)]
struct Ring {
    fold: Fold,
    centre: Pos2,
    radius: f32,
}

/// The ring of one period, in view or not.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn ring_of(map: &Map, camera: &Camera, level: Level, area: Rect, fold: Fold) -> Ring {
    let size = size(area);
    let (first, last) = map.times().unwrap_or_default();
    // The first and newest rings stay inside the chain.
    let time =
        f64::midpoint(fold.start as f64, fold.end as f64).clamp(f64::from(first), f64::from(last));
    let widest = (level.nominal() / camera.times().1 * size.width * 0.9).min(MOST_RING);
    let most = map.folds().most(level).max(1) as f64;
    // The area follows the count, against the busiest period of this level in
    // the whole chain: the view moving changes no size.
    let across = (widest * (fold.txs as f64 / most).sqrt()).max(LEAST_RING);
    let y = area.min.y + camera.y(0.5, size) as f32;

    Ring {
        fold,
        centre: pos2(area.min.x + camera.x(time, size) as f32, y),
        radius: (across / 2.0) as f32,
    }
}

/// The rings in view. Their size depends on the zoom alone, not on where the
/// view stands.
#[allow(clippy::cast_precision_loss)]
fn rings(map: &Map, camera: &Camera, level: Level, area: Rect) -> Vec<Ring> {
    let (left, span) = camera.times();
    // A ring just outside still shows in part.
    let spare = span / size(area).width * MOST_RING;

    map.folds()
        .between(level, left - spare, left + span + spare)
        .iter()
        .map(|&fold| ring_of(map, camera, level, area, fold))
        .collect()
}

/// The links shown as arcs. First the faint ones: the biggest out of each ring
/// in view. Then the lit ones: all those of the ring pointed at.
fn arcs(
    folds: &Folds,
    level: Level,
    rings: &[Ring],
    hovered: Option<Ring>,
) -> (Vec<Link>, Vec<Link>) {
    let faint = rings
        .iter()
        .filter_map(|ring| {
            folds
                .links_from(level, ring.fold.start)
                .max_by_key(|link| link.amount)
        })
        .collect();
    let lit = hovered.map_or_else(Vec::new, |ring| {
        folds
            .links_to(level, ring.fold.start)
            .chain(folds.links_from(level, ring.fold.start))
            .collect()
    });

    (faint, lit)
}

/// How thick the arc of a link is, in points: more money, thicker. `most` is
/// the biggest link of its level.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn arc_width(amount: u64, most: u64) -> f32 {
    1.0 + 5.0 * (amount as f64 / most.max(1) as f64).sqrt() as f32
}

/// Draws the arcs of the links over the middle line.
#[allow(clippy::cast_precision_loss)]
fn draw_arcs(
    painter: &egui::Painter,
    map: &Map,
    camera: &Camera,
    level: Level,
    area: Rect,
    links: &[Link],
    colour: Color32,
) {
    let most = map.folds().most_link(level);
    // The ring at an end of a link, which may be out of view.
    let end = |start: i64| {
        let fold = map
            .folds()
            .between(level, start as f64, start as f64 + 1.0)
            .first()?;

        Some(ring_of(map, camera, level, area, *fold))
    };
    for link in links {
        let (Some(from), Some(to)) = (end(link.from), end(link.to)) else {
            continue;
        };
        let ceiling = ((from.centre.y - area.min.y) * 0.6).max(0.0);
        let rise = (14.0 + 0.34 * (to.centre.x - from.centre.x).abs()).min(ceiling) * 1.25;
        let a = from.centre - vec2(0.0, from.radius);
        let b = to.centre - vec2(0.0, to.radius);
        painter.add(CubicBezierShape::from_points_stroke(
            [a, a - vec2(0.0, rise), b - vec2(0.0, rise), b],
            false,
            Color32::TRANSPARENT,
            Stroke::new(arc_width(link.amount, most), colour),
        ));
    }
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
            // Under the ring: the arcs are over it.
            painter.text(
                pos2(ring.centre.x, ring.centre.y + ring.radius + 7.0),
                Align2::CENTER_TOP,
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

/// Where a dot is on screen.
#[allow(clippy::cast_possible_truncation)]
fn place(camera: &Camera, area: Rect, lay: Lay, dot: Dot) -> Pos2 {
    let size = size(area);
    let (time, height) = lay.spot(dot);

    area.min
        + vec2(
            camera.x(time, size) as f32,
            camera.y(f64::from(height), size) as f32,
        )
}

/// The radius of a ring around a dot `big` times the smallest.
fn around(big: f32) -> f32 {
    (RADIUS * big + 2.0).max(6.0)
}

/// Marks a dot `big` times the smallest, with a ring in `colour`.
fn mark(painter: &egui::Painter, centre: Pos2, big: f32, colour: Color32) {
    painter.circle_filled(centre, 3.0, colour);
    painter.circle_stroke(centre, around(big), Stroke::new(1.5, colour));
}

/// The dot under the mouse, when transactions show one by one.
fn dot_at(shown: &Shown, camera: &Camera, area: Rect, mouse: Pos2) -> Option<Found> {
    let size = size(area);
    let at = mouse - area.min;
    let reach = (
        REACH / size.width * camera.times().1,
        REACH / size.height * camera.heights().1,
    );

    shown.map.at(
        camera.time_at(f64::from(at.x), size),
        camera.height_at(f64::from(at.y), size),
        reach,
        shown.lay,
        shown.settings.sizes,
    )
}

/// A click: on a ring it zooms to the ring's period, and on a dot it follows
/// the dot. Of a path already followed, a dot is only looked at: the path
/// stays as it is. Empty space keeps it too.
#[allow(clippy::cast_precision_loss)]
fn click(shown: &mut Shown, area: Rect, mouse: Pos2) {
    let level = shown.fold_level(f64::from(area.width()));
    let Some(camera) = &mut shown.camera else {
        return;
    };
    if let Some(level) = level {
        if let Some(ring) = ring_at(&rings(&shown.map, camera, level, area), mouse) {
            camera.show(ring.fold.start as f64, ring.fold.end as f64);
        }
        return;
    }
    let camera = *camera;
    let Some(found) = dot_at(shown, &camera, area, mouse) else {
        return;
    };
    let at = (found.block, found.tx);
    match &mut shown.pin {
        // Clicked again, its tree opens.
        Some(pin) if pin.seen().0 == at => shown.open_tree(at),
        Some(pin) if pin.holds(at) => {
            pin.chosen = (at != (pin.block, pin.tx)).then_some((at, found.dot));
        }
        _ => {
            shown.pin = Some(Pin::new(&shown.map, found));
            // The way beyond the scope is read from the index.
            shown.ask_path = Some(at);
        }
    }
}

/// What is under the mouse when transactions show one by one: lights its ways,
/// unless a dot is pinned, marks the ends of what is lit and the dot, and
/// returns what to tell of it.
fn point(
    painter: &egui::Painter,
    response: &egui::Response,
    shown: &mut Shown,
    camera: &Camera,
    area: Rect,
) -> Option<String> {
    let found = response
        .hover_pos()
        .and_then(|mouse| dot_at(shown, camera, area, mouse));
    // While one is pinned, the one pointed at is only told of.
    if let Some(found) = found
        && shown.pin.is_none()
    {
        shown.lit = shown
            .map
            .path(found.block, found.tx, MOST_LIT)
            .unwrap_or_default();
    }
    let white = Color32::from_rgb(235, 247, 255);
    for coin in &shown.lit {
        for dot in [coin.from, coin.to] {
            painter.circle_filled(place(camera, area, shown.lay, dot), 2.5, white);
        }
    }
    let found = found?;
    if !response.dragged() {
        response.ctx.set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    mark(
        painter,
        place(camera, area, shown.lay, found.dot),
        shown.seen_big(found.dot.big),
        white,
    );
    let at = (found.block, found.tx);
    let click = match &shown.pin {
        Some(pin) if pin.seen().0 == at => "click again: its money tree. Esc lets go",
        Some(pin) if pin.holds(at) => "click: its details",
        _ => "click: follow it",
    };

    Some(format!(
        "{}\nblock {}, transaction {}\n{click}",
        date(i64::from(shown.map.header_time(found.block))),
        found.block,
        found.tx
    ))
}

/// What across and up stand for, while dots show, and what the lock holds.
fn scale(
    painter: &egui::Painter,
    camera: &Camera,
    area: Rect,
    shown: &Shown,
    level: Option<Level>,
) {
    let view = camera.times();
    let locked = shown.lock.is_some() && shown.warp.is_none();
    if let Some(level) = level {
        if locked {
            let ring = match level {
                Level::Month => "a month",
                Level::Week => "a week",
                Level::Day => "a day",
                Level::Hour => "an hour",
            };
            let stopped = if shown.stopped == Some(view) {
                ", the rings go no further out"
            } else {
                ""
            };
            corner(
                painter,
                area,
                format!("locked: one ring is {ring}{stopped}"),
            );
        }
    } else {
        let note = if !locked {
            ""
        } else if !shown.fits(view) {
            " (locked: only the biggest coin lines here)"
        } else if shown.stopped == Some(view) {
            " (locked: the dots go no further out)"
        } else {
            " (locked)"
        };
        heights(painter, camera, area, shown.lay.to, note);
    }
}

/// What up stands for: a faint line at each named height, and at the top
/// what across and up are, with a `note` on the lock.
#[allow(clippy::cast_possible_truncation)]
fn heights(painter: &egui::Painter, camera: &Camera, area: Rect, axes: Axes, note: &str) {
    let size = size(area);
    let small = FontId::proportional(12.0);
    for (height, name) in axes.marks(camera.heights()) {
        let y = area.min.y + camera.y(f64::from(height), size) as f32;
        painter.hline(
            area.x_range(),
            y,
            Stroke::new(1.0, Color32::from_white_alpha(12)),
        );
        // Not over what is written along the top and the bottom.
        if !(area.min.y + 16.0..=area.max.y - 18.0).contains(&y) {
            continue;
        }
        // Under its line near the top, over it elsewhere.
        let (beside, align) = if y < area.min.y + 34.0 {
            (y + 2.0, Align2::LEFT_TOP)
        } else {
            (y - 2.0, Align2::LEFT_BOTTOM)
        };
        painter.text(
            pos2(area.min.x + 4.0, beside),
            align,
            name,
            small.clone(),
            Color32::GRAY,
        );
    }
    corner(painter, area, format!("{}{note}", axes.told()));
}

/// Writes at the top left of the map.
fn corner(painter: &egui::Painter, area: Rect, text: impl ToString) {
    painter.text(
        pos2(area.min.x + 4.0, area.min.y + 4.0),
        Align2::LEFT_TOP,
        text,
        FontId::proportional(12.0),
        Color32::GRAY,
    );
}

/// The settings, over the top right of the view at `area` while they are open:
/// a switch acts at once, and is kept for the next opening.
fn settings_panel(ui: &egui::Ui, shown: &mut Shown, area: Rect) {
    if !shown.settings_open {
        return;
    }
    let before = shown.settings;
    let panel = egui::Area::new(egui::Id::unique("settings"))
        .order(egui::Order::Foreground)
        .pivot(Align2::RIGHT_TOP)
        .fixed_pos(area.right_top() + vec2(-8.0, 8.0))
        .fade_in(false)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                let settings = &mut shown.settings;
                ui.checkbox(&mut settings.lines, "coin lines");
                ui.checkbox(&mut settings.dots, "dots");
                ui.add_enabled_ui(settings.dots, |ui| {
                    ui.checkbox(&mut settings.sizes, "dot sizes by amount");
                });
                ui.checkbox(&mut settings.warp_at_opening, "warp at opening");
                ui.horizontal(|ui| {
                    ui.checkbox(&mut settings.warp_when_idle, "warp when left alone for");
                    let minutes = egui::DragValue::new(&mut settings.idle_minutes)
                        .range(IDLE_MINUTES)
                        .suffix(" min");
                    ui.add_enabled(settings.warp_when_idle, minutes);
                });
                if let Some(error) = &shown.settings_error {
                    ui.label(format!("not kept: {error}"));
                }
                ui.separator();
                ui.weak(ingest::version::LINE);
            });
        });
    shown.settings_panel = panel.response.rect;
    if shown.settings != before
        && let Some(path) = &shown.settings_file
    {
        let written = shown.settings.write(path);
        shown.settings_error = written.err().map(|error| error.to_string());
    }
}

/// The button that keeps the scope of the view, whatever the zoom.
fn lock_button(ui: &mut egui::Ui, shown: &mut Shown) {
    let mut locked = shown.lock.is_some();
    let hint = "zoom without leaving this view: dots stay dots, rings stay rings";
    if ui
        .toggle_value(&mut locked, "lock scale")
        .on_hover_text(hint)
        .changed()
    {
        let held = shown.folded.map_or(Lock::Dots(shown.lay.to), Lock::Rings);
        shown.lock = locked.then_some(held);
    }
}

/// Holds the dots and coins of the view while they show, folded by no
/// `level`, and lays them out.
/// As [`hold`] for a warp and what it left: the dots stay in the columns of
/// days, each with its place from the first frame, and what is read gives
/// them their sizes and coin lines. A `full` view is too much to read.
fn hold_bare(shown: &mut Shown, (left, span): (f64, f64), full: bool) {
    shown.lay = Lay::still(Axes::Days);
    shown.slid = None;
    // A little more than the view: a dot just outside shows in part.
    let near = shown.lay.reach() + span / 100.0;
    let (from, to) = (left - near, left + span + near);
    let need = shown.map.blocks_in(from, to);
    shown.bare.cover(&shown.map, need.clone());
    if full {
        // What was read goes once the view has left it.
        if shown.map.held().end <= need.start {
            shown.map.drop_scope();
        }
        hold_busy(shown, need);
        return;
    }
    // A warp reads ahead of itself.
    let asked = if shown.warp.is_some() {
        shown.map.warp_ahead(from, to)
    } else {
        shown.map.wants(from, to)
    };
    if let Some(blocks) = asked {
        shown.ask = Some(blocks);
    }
}

/// Asks for the sizes and the biggest coin lines of the blocks of `need`, too
/// busy to read as a scope.
fn hold_busy(shown: &mut Shown, need: Range<u32>) {
    shown.busy = true;
    if shown.reads_busy()
        && let Some(asked) = shown.map.busy_wants(need)
    {
        shown.ask_busy = Some(asked);
    }
}

/// Holds what the view at hand draws from, and lets go of the rest.
fn hold(ui: &egui::Ui, shown: &mut Shown, level: Option<Level>, view: (f64, f64)) {
    shown.busy = false;
    hold_view(ui, shown, level, view);
    if !shown.busy {
        shown.map.busy_clear();
    } else if shown.warp.is_some() {
        // The frames of a warp follow one another: their time tells how many
        // lines the card keeps up with.
        let took = ui.input(|input| input.unstable_dt);
        shown
            .map
            .busy_frame(std::time::Duration::from_secs_f32(took.max(0.0)));
    }
}

fn hold_view(ui: &egui::Ui, shown: &mut Shown, level: Option<Level>, (left, span): (f64, f64)) {
    if let Some(warp) = shown.warp {
        hold_bare(shown, warp.held(), warp.full);
        return;
    }
    if let Some(kept) = shown.kept {
        hold_bare(shown, (left, span), kept.full);
        return;
    }
    let axes = shown.locked_axes().unwrap_or(Axes::of(span));
    if level.is_some() {
        shown.bare.clear();
        shown.map.drop_scope();
        shown.slid = None;
        // What is drawn over the rings goes by the zoom, not by what showed.
        shown.lay = Lay::still(axes);
        return;
    }
    if shown.slide(axes, ui.input(|input| input.time)) {
        ui.ctx().request_repaint();
    }
    let near = shown.lay.reach() + span / 100.0;
    let (from, to) = (left - near, left + span + near);
    let need = shown.map.blocks_in(from, to);
    // Where the view holds too much for a scope: every dot shows by its
    // place, and what is busy is read.
    let in_view = shown.map.count_before(left + span) - shown.map.count_before(left);
    let busy = in_view > shown.map.scope_txs() && shown.map.blocks_in(left, left + span).len() > 1;
    if busy || !shown.fits((left, span)) {
        shown.map.drop_scope();
        shown.bare.cover(&shown.map, need.clone());
        hold_busy(shown, need);
        return;
    }
    if let Some(blocks) = shown.map.wants(from, to) {
        shown.ask = Some(blocks);
    }
    // Until the view is read, so do those still to come.
    let held = shown.map.held();
    if held.start <= need.start && need.end <= held.end {
        shown.bare.clear();
    } else {
        shown.bare.cover(&shown.map, need);
    }
}

/// Locked, the view takes in no more than its scope can: a wider one is drawn
/// in around its middle. Where even the narrowest does not fit, it is left as
/// it is.
fn keep_to_scope(shown: &mut Shown) {
    let Some(camera) = shown.camera else {
        return;
    };
    let (left, span) = camera.times();
    let middle = left + span / 2.0;
    let around = |wide: f64| (middle - wide / 2.0, wide);
    if shown.fits((left, span)) || !shown.fits(around(LEAST_SPAN)) {
        return;
    }
    // The widest that fits, halving.
    let (mut low, mut high) = (LEAST_SPAN, span);
    for _ in 0..40 {
        let wide = f64::midpoint(low, high);
        if shown.fits(around(wide)) {
            low = wide;
        } else {
            high = wide;
        }
    }
    if let Some(camera) = &mut shown.camera {
        camera.show(middle - low / 2.0, middle + low / 2.0);
        shown.stopped = Some(camera.times());
    }
}

/// Drags the map, and zooms it by the wheel: across, and with Ctrl up and down
/// while dots show.
fn steer(ui: &egui::Ui, shown: &mut Shown, response: &egui::Response, area: Rect) {
    let size = size(area);
    let dots = shown.fold_level(size.width).is_none();
    let Some(camera) = &mut shown.camera else {
        return;
    };
    let drag = response.drag_delta();
    camera.pan(f64::from(drag.x), f64::from(drag.y), size);
    if let Some(mouse) = response.hover_pos()
        && !shown.swallow
    {
        // With Ctrl held, egui tells the wheel as a zoom, not a scroll.
        let (scroll, zoom) = ui.input(|input| (input.smooth_scroll_delta.y, input.zoom_delta()));
        let across = f64::from((scroll * ZOOM_PER_POINT).exp());
        let down = if dots { f64::from(zoom) } else { 1.0 };
        if scroll != 0.0 || (down - 1.0).abs() > 0.0 {
            let at = mouse - area.min;
            let before = *camera;
            camera.zoom(across, down, f64::from(at.x), f64::from(at.y), size);
            // A locked scope goes no further out than it can take in.
            let after = *camera;
            if across < 1.0 && !shown.fits(after.times()) {
                shown.camera = Some(before);
                shown.stopped = Some(before.times());
            }
        }
    }
}

/// The map itself: drag, wheel, time labels, the rings and what is pointed at.
/// Single dots are drawn under it.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn map(ui: &mut egui::Ui, shown: &mut Shown, typing: bool) -> Rect {
    let area = ui.available_rect_before_wrap();
    let response = ui.allocate_rect(area, Sense::click_and_drag());
    let size = size(area);
    steer(ui, shown, &response, area);
    // Before anything is drawn, so that the frame shows where a click leads.
    let clicked = response.clicked().then(|| response.interact_pointer_pos());
    let warping = shown.warp.is_some();
    if let Some(mouse) = clicked.flatten()
        && !warping
        && !shown.swallow
    {
        click(shown, area, mouse);
    }
    if !typing && !shown.swallow && ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        escape(shown);
    }

    shown.look_up_pin();
    shown.let_go();
    // By whatever way the view got wider, or into a busier stretch.
    keep_to_scope(shown);

    let level = shown.fold_level(size.width);
    shown.folded = level;
    shown.lit.clear();
    // What is followed comes back when the warp is over.
    if let Some(pin) = shown.pin.as_ref().filter(|_| shown.warp.is_none()) {
        shown.lit.clone_from(&pin.coins);
    }
    // By whatever way the view came to rings, their line is in it.
    if level.is_some()
        && let Some(camera) = &mut shown.camera
    {
        camera.whole_height();
    }
    let Some(camera) = shown.camera else {
        return area;
    };
    let (left, span) = camera.times();
    hold(ui, shown, level, (left, span));
    let painter = ui.painter_at(area);
    scale(&painter, &camera, area, shown, level);
    // Inside a column, across is not the time: no label is finer than one.
    let column = level.map_or(i64::from(shown.lay.to.column()), |_| 0);
    for tick in ticks(left, span, size.width, LABEL_GAP)
        .into_iter()
        .filter(|tick| column == 0 || tick.time % column == 0)
    {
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
        over_rings(&painter, &response, shown, &camera, area, level)
    } else if shown.warp.is_some() {
        None
    } else {
        let near = shown.lay.reach();
        for &dot in shown
            .addresses
            .dots_between(left - near, left + span + near)
        {
            painter.circle_filled(place(&camera, area, shown.lay, dot), 3.5, GOLD);
        }
        point(&painter, &response, shown, &camera, area)
    };
    if level.is_none() && !shown.settings.dots && !shown.settings.lines {
        painter.text(
            area.center(),
            Align2::CENTER_CENTER,
            NOTHING_SHOWS,
            FontId::proportional(14.0),
            Color32::from_gray(150),
        );
    }
    if shown.warp.is_none() {
        mark_path(&painter, shown, &camera, area);
    }
    if let Some(text) = pointed {
        response.on_hover_text_at_pointer(text);
    }

    area
}

/// Draws the rings and the arcs between them. Returns what to say of the one
/// pointed at.
#[allow(clippy::cast_possible_truncation)]
fn over_rings(
    painter: &egui::Painter,
    response: &egui::Response,
    shown: &Shown,
    camera: &Camera,
    area: Rect,
    level: Level,
) -> Option<String> {
    let size = size(area);
    let span = camera.times().1;
    let rings = rings(&shown.map, camera, level, area);
    let hovered = response
        .hover_pos()
        .and_then(|mouse| ring_at(&rings, mouse));
    let line = area.min.y + camera.y(0.5, size) as f32;
    let labelled = level.nominal() / span * size.width >= LABELLED;
    let (faint, lit) = arcs(shown.map.folds(), level, &rings, hovered);
    // Fainter still while others are lit.
    let alpha = if lit.is_empty() { 70 } else { 30 };
    let colour = Color32::from_rgba_unmultiplied(122, 196, 242, alpha);
    // With coin lines off, only those of the ring pointed at show.
    if shown.settings.lines {
        draw_arcs(painter, &shown.map, camera, level, area, &faint, colour);
    }
    let colour = Color32::from_rgba_unmultiplied(235, 247, 255, 190);
    draw_arcs(painter, &shown.map, camera, level, area, &lit, colour);
    draw_rings(painter, &rings, line, labelled, hovered);
    // The rings that hold the searched address.
    for ring in &rings {
        if shown.addresses.holds(&ring.fold) {
            painter.circle_stroke(ring.centre, ring.radius + 2.0, Stroke::new(2.0, GOLD));
        }
    }
    // A ring takes a click.
    if hovered.is_some() && !response.dragged() {
        painter
            .ctx()
            .set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    hovered.map(|ring| about(level, &ring.fold))
}

/// Esc lets the line of a point go first, then the path, and with none goes a
/// step out.
fn escape(shown: &mut Shown) {
    let line = shown.pin.as_mut().and_then(|pin| pin.chosen.take());
    if line.is_none()
        && shown.pin.take().is_none()
        && let Some(camera) = &mut shown.camera
    {
        step_out(camera);
    }
}

/// Marks the followed transaction and the point of its path looked at. Over
/// rings, where no line has a dot to start from, the path has beads and arcs
/// of its own.
fn mark_path(painter: &egui::Painter, shown: &Shown, camera: &Camera, area: Rect) {
    let Some(pin) = &shown.pin else {
        return;
    };
    let size = size(area);
    let (at, dot) = pin.seen();
    let root = ((pin.block, pin.tx), pin.dot);
    if let Some(level) = shown.fold_level(size.width) {
        let (first, last) = shown.map.times().unwrap_or_default();
        #[allow(clippy::cast_possible_truncation)]
        let screen =
            |time| area.min + vec2(camera.x(time, size) as f32, camera.y(0.5, size) as f32);
        let chain = (first.into(), last.into());
        follow::draw(painter, root, at, &pin.coins, level, chain, screen, PINNED);
    } else {
        if at != root.0 {
            let ring = Stroke::new(1.5, Color32::from_rgb(235, 247, 255));
            painter.circle_stroke(
                place(camera, area, shown.lay, dot),
                around(shown.seen_big(dot.big)),
                ring,
            );
        }
        mark(
            painter,
            place(camera, area, shown.lay, pin.dot),
            shown.seen_big(pin.dot.big),
            PINNED,
        );
    }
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

/// Gold on the timeline at `rect`, which is `length` seconds from `first`,
/// where the searched address was active.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn active(painter: &egui::Painter, rect: Rect, addresses: &Addresses, first: f64, length: f64) {
    if addresses.dots().is_empty() {
        return;
    }
    let parts = (rect.width() / BAR) as usize;
    let each = length / parts.max(1) as f64;
    for part in 0..parts {
        let from = first + part as f64 * each;
        // The last one takes in the last block.
        let to = if part + 1 == parts {
            f64::MAX
        } else {
            from + each
        };
        if addresses.any_between(from, to) {
            let x = rect.min.x + part as f32 * rect.width() / parts as f32;
            painter.rect_filled(
                // Half a bar wide, so that the bars still show between.
                Rect::from_min_max(pos2(x, rect.min.y), pos2(x + BAR / 2.0, rect.max.y)),
                0.0,
                GOLD,
            );
        }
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
        shown.tree = None;
    }
    bars(&painter, rect, &shown.map);
    let (first, length) = (f64::from(first), f64::from(last - first).max(1.0));
    active(&painter, rect, &shown.addresses, first, length);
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
    use crate::load::{self, Block};
    use crate::rows::Flow;
    use crate::tree::{Node, Tree};
    use crate::treeview::TreeView;

    /// Room for any map of these tests.
    const ROOM: u64 = 1 << 30;

    /// Answers what the last frame asked for, as the loader would.
    fn answer(shown: &mut Shown, blocks: &[Block]) {
        if let Some(asked) = shown.ask.take() {
            let coins = blocks[asked.start as usize..asked.end as usize]
                .iter()
                .map(|block| block.coins.clone())
                .collect();
            let outs = blocks[asked.start as usize..asked.end as usize]
                .iter()
                .map(|block| vec![0; block.txs as usize])
                .collect();
            shown.take(Update::Scope {
                blocks: asked,
                coins,
                outs,
            });
        }
    }

    fn blocks() -> Vec<Block> {
        vec![Block {
            height: 0,
            time: 1000,
            clock: 1000,
            gap: 0,
            txs: 2,
            out: 0,
            coins: Vec::new(),
        }]
    }

    /// Two years of a block a day, the newest with many transactions.
    fn years() -> Shown {
        let blocks: Vec<Block> = (0..730)
            .map(|height| Block {
                height,
                time: 1_231_006_505 + height * 86_400,
                clock: 1_231_006_505 + height * 86_400,
                gap: if height == 0 { 0 } else { 86_400 },
                txs: if height == 729 { 900 } else { 1 },
                out: 5_000_000_000,
                coins: Vec::new(),
            })
            .collect();
        let mut shown = Shown::new(ROOM);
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

    /// The names of the periods around a view of the period of `level` that
    /// holds `time`.
    #[allow(clippy::cast_precision_loss)]
    fn trail_of(level: Level, time: i64) -> Vec<String> {
        let (start, end) = level.period(time);

        crumbs(start as f64, (end - start) as f64)
            .into_iter()
            .map(|crumb| crumb.name)
            .collect()
    }

    #[test]
    fn the_trail_names_the_periods_that_hold_the_view() {
        // 5 July 2012, 16:20.
        let time = 1_341_505_200;

        assert_eq!(trail_of(Level::Month, time), ["2012", "Jul"]);
        assert_eq!(trail_of(Level::Week, time), ["2012", "Jul"]);
        assert_eq!(trail_of(Level::Day, time), ["2012", "Jul", "5 Jul"]);
        assert_eq!(
            trail_of(Level::Hour, time),
            ["2012", "Jul", "5 Jul", "16:00"]
        );
        // More than a year across, no period holds it.
        assert_eq!(crumbs(0.0, 4e8), []);
    }

    #[test]
    #[allow(clippy::cast_precision_loss)]
    fn escape_goes_out_a_period_at_a_time() {
        let mut shown = years();
        let camera = shown.camera.as_mut().unwrap();
        let whole = camera.times();
        // Noon on 1 July 2009.
        let noon = 1_246_449_600;
        let on_period = |camera: &Camera, level: Level| {
            let (start, end) = level.period(noon);
            camera.times() == (start as f64, (end - start) as f64)
        };
        let (start, end) = Level::Day.period(noon);
        camera.show(start as f64, end as f64);

        step_out(camera);
        assert!(on_period(camera, Level::Month));
        step_out(camera);
        assert_eq!(camera.times().1, 365.0 * 86_400.0);
        step_out(camera);
        assert_eq!(camera.times(), whole);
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
        // A column a day is wide enough, and a transaction a day quiet enough.
        assert_eq!(shown.fold_level(1280.0), None);
        let camera = shown.camera.as_mut().unwrap();
        camera.show(from, from + 100.0 * 86_400.0);
        assert_eq!(shown.fold_level(1280.0), Some(Level::Week));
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
    #[allow(clippy::cast_precision_loss)]
    fn a_ring_has_the_area_of_its_count() {
        let shown = years();
        let camera = shown.camera.unwrap();
        let rings = rings(&shown.map, &camera, Level::Month, AREA);
        let busiest = *rings.iter().max_by_key(|ring| ring.fold.txs).unwrap();
        let month = rings[5];
        let area = f64::from(month.radius / busiest.radius).powi(2);
        let count = month.fold.txs as f64 / busiest.fold.txs as f64;
        assert!((area - count).abs() < 0.001);
        // A period with next to nothing is still seen.
        assert!(rings.iter().all(|ring| ring.radius >= 3.0));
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

    /// Three blocks a month apart. The second spends 10 bitcoins of the
    /// first, the third 1 of the first and 2 of the second.
    fn paid() -> Shown {
        let spends: [&[(u32, u64)]; 3] = [&[], &[(0, 10)], &[(0, 1), (1, 2)]];
        let blocks: Vec<Block> = (0..)
            .zip(spends)
            .map(|(height, spends)| Block {
                height,
                time: 1_231_006_505 + height * 31 * 86_400,
                clock: 1_231_006_505 + height * 31 * 86_400,
                gap: if height == 0 { 0 } else { 31 * 86_400 },
                txs: 1,
                out: 0,
                coins: spends
                    .iter()
                    .map(|&(maker, bitcoins)| load::Coin {
                        tx: 0,
                        maker: (maker, 0),
                        amount: bitcoins * 100_000_000,
                    })
                    .collect(),
            })
            .collect();
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(blocks));

        shown
    }

    /// The bitcoins of each link.
    fn amounts(links: &[Link]) -> Vec<u64> {
        links.iter().map(|link| link.amount / 100_000_000).collect()
    }

    #[test]
    fn a_ring_shows_its_biggest_link_and_all_of_them_when_pointed_at() {
        let shown = paid();
        let camera = shown.camera.unwrap();
        let rings = rings(&shown.map, &camera, Level::Month, AREA);
        assert_eq!(rings.len(), 3);

        let (faint, lit) = arcs(shown.map.folds(), Level::Month, &rings, None);
        assert_eq!(amounts(&faint), [10, 2]);
        assert_eq!(amounts(&lit), []);

        let (_, lit) = arcs(shown.map.folds(), Level::Month, &rings, Some(rings[2]));
        let mut lit = amounts(&lit);
        lit.sort_unstable();
        assert_eq!(lit, [1, 2]);
    }

    #[test]
    fn more_money_makes_a_thicker_arc() {
        assert!((arc_width(0, 0) - 1.0).abs() < 1e-6);
        assert!(arc_width(1, 100) < arc_width(50, 100));
        assert!((arc_width(100, 100) - 6.0).abs() < 1e-6);
    }

    /// The block at `height` of a chain of one transaction every ten minutes,
    /// each spending the one before.
    fn spender(height: u32) -> Block {
        Block {
            height,
            time: 1_000 + height * 600,
            clock: 1_000 + height * 600,
            gap: if height == 0 { 0 } else { 600 },
            txs: 1,
            out: 0,
            coins: (height > 0)
                .then(|| load::Coin {
                    tx: 0,
                    maker: (height - 1, 0),
                    amount: 100_000_000,
                })
                .into_iter()
                .collect(),
        }
    }

    fn chain(blocks: u32) -> Vec<Block> {
        (0..blocks).map(spender).collect()
    }

    /// The first three blocks of [`chain`], seen close enough for single dots.
    fn close() -> (Shown, egui::Context) {
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(3)));
        shown.camera.as_mut().unwrap().show(400.0, 2_800.0);
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        answer(&mut shown, &chain(3));

        (shown, context)
    }

    /// Where the dot of the block at `height` is in the window.
    fn on_screen(shown: &mut Shown, context: &egui::Context, height: u32) -> Pos2 {
        let (area, _) = frame(context, shown, Vec::new());
        let dot = shown.map.dot(height, 0).unwrap();

        place(&shown.camera.unwrap(), area, shown.lay, dot)
    }

    fn click_at(shown: &mut Shown, context: &egui::Context, pos: Pos2) {
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(context, shown, vec![egui::Event::PointerMoved(pos)]);
        frame(context, shown, vec![button(true)]);
        frame(context, shown, vec![button(false)]);
    }

    /// The block of the pinned dot.
    fn pinned(shown: &Shown) -> Option<u32> {
        shown.pin.as_ref().map(|pin| pin.block)
    }

    /// A turn of the wheel by `points` at `pos`, with Ctrl as a window on Linux
    /// tells it, for as many frames as egui smooths it over.
    fn wheel_with_ctrl(shown: &mut Shown, context: &egui::Context, pos: Pos2, points: f32) {
        let ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        wheel(shown, context, pos, points, ctrl);
    }

    fn wheel(
        shown: &mut Shown,
        context: &egui::Context,
        pos: Pos2,
        points: f32,
        modifiers: egui::Modifiers,
    ) {
        frame(context, shown, vec![egui::Event::PointerMoved(pos)]);
        frame(
            context,
            shown,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, points),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers,
            }],
        );
        for _ in 0..60 {
            frame(context, shown, Vec::new());
        }
    }

    #[test]
    fn ctrl_and_the_wheel_zoom_the_height_under_the_mouse() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);
        let (area, _) = frame(&context, &mut shown, Vec::new());
        let before = shown.camera.unwrap();
        let under = before.height_at(f64::from(at.y - area.min.y), size(area));

        wheel_with_ctrl(&mut shown, &context, at, 200.0);

        let after = shown.camera.unwrap();
        assert_eq!(after.times(), before.times());
        assert!(after.heights().1 < before.heights().1 / 2.0);
        let y = after.y(under, size(area));
        assert!((y - f64::from(at.y - area.min.y)).abs() < 0.5, "{y}");
    }

    #[test]
    fn the_way_out_to_rings_brings_the_whole_height_back() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);
        let whole = shown.camera.unwrap().heights();
        wheel_with_ctrl(&mut shown, &context, at, 200.0);
        assert!(shown.camera.unwrap().heights().1 < whole.1);

        // Months across is more than single dots show.
        shown.take(Update::Blocks(vec![Block {
            height: 3,
            time: 10_000_000,
            clock: 10_000_000,
            gap: 600,
            txs: 1,
            out: 0,
            coins: Vec::new(),
        }]));
        shown.camera.as_mut().unwrap().show(0.0, 10_000_000.0);
        frame(&context, &mut shown, Vec::new());
        assert!(shown.fold_level(1280.0).is_some());
        assert_eq!(shown.camera.unwrap().heights(), whole);

        // A drag up does not take the rings' line out of the middle.
        let size = size(AREA);
        shown.camera.as_mut().unwrap().pan(0.0, -300.0, size);
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.camera.unwrap().heights(), whole);

        // Among rings, Ctrl and the wheel leave the height alone.
        wheel_with_ctrl(&mut shown, &context, at, 200.0);
        assert_eq!(shown.camera.unwrap().heights(), whole);
    }

    #[test]
    fn a_dot_pointed_at_lights_its_coins() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);

        frame(&context, &mut shown, vec![egui::Event::PointerMoved(at)]);
        // What it spends of the first, and what the third spends of it.
        assert_eq!(shown.lit.len(), 2);

        frame(&context, &mut shown, vec![egui::Event::PointerGone]);
        assert_eq!(shown.lit, []);
    }

    #[test]
    fn a_hidden_dot_is_still_clicked() {
        let (mut shown, context) = close();
        shown.settings.dots = false;
        let at = on_screen(&mut shown, &context, 1);

        click_at(&mut shown, &context, at);
        assert_eq!(pinned(&shown), Some(1));
    }

    #[test]
    fn a_clicked_dot_stays_lit_while_the_view_moves() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);

        click_at(&mut shown, &context, at);
        frame(&context, &mut shown, vec![egui::Event::PointerGone]);
        assert_eq!(pinned(&shown), Some(1));
        assert_eq!(shown.lit.len(), 2);

        // Folded into rings, where no dot is held.
        shown.camera.as_mut().unwrap().show(1_000.0, 2_200.0);
        shown.map.drop_scope();
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.lit.len(), 2);
    }

    #[test]
    fn a_followed_dot_keeps_its_path_until_let_go() {
        let (mut shown, context) = close();
        let first = on_screen(&mut shown, &context, 0);
        let second = on_screen(&mut shown, &context, 1);

        click_at(&mut shown, &context, second);
        let way = shown.lit.clone();
        frame(&context, &mut shown, vec![egui::Event::PointerMoved(first)]);
        assert_eq!(shown.lit, way);
        assert_eq!(pinned(&shown), Some(1));

        // A click on a point of the path looks at it, and drops nothing.
        click_at(&mut shown, &context, first);
        assert_eq!(pinned(&shown), Some(1));
        assert_eq!(seen(&shown), Some((0, 0)));
        assert_eq!(shown.ask_card, Some((0, 0)));
        assert_eq!(shown.lit, way);

        // Esc lets its line go, then the path, and another can be followed.
        frame(&context, &mut shown, vec![key(egui::Key::Escape)]);
        assert_eq!(seen(&shown), Some((1, 0)));
        frame(&context, &mut shown, vec![key(egui::Key::Escape)]);
        assert_eq!(pinned(&shown), None);
        click_at(&mut shown, &context, first);
        assert_eq!(pinned(&shown), Some(0));
    }

    /// The transaction looked at.
    fn seen(shown: &Shown) -> Option<At> {
        shown.pin.as_ref().map(|pin| pin.seen().0)
    }

    #[test]
    fn a_point_clicked_again_opens_its_money_tree() {
        let (mut shown, context) = close();
        let first = on_screen(&mut shown, &context, 0);
        let second = on_screen(&mut shown, &context, 1);

        click_at(&mut shown, &context, second);
        click_at(&mut shown, &context, first);
        assert!(shown.tree.is_none());
        click_at(&mut shown, &context, first);
        assert!(shown.tree.is_some());
        assert_eq!(shown.ask_tree, Some((0, 0)));
        assert_eq!(pinned(&shown), Some(1));
    }

    #[test]
    fn a_dot_off_the_path_is_followed_at_once() {
        // Each block spends the one before, but for the fourth, which spends none.
        let mut blocks = chain(6);
        blocks[3].coins.clear();
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(blocks.clone()));
        shown.camera.as_mut().unwrap().show(400.0, 4_600.0);
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        answer(&mut shown, &blocks);
        let on_path = on_screen(&mut shown, &context, 1);

        click_at(&mut shown, &context, on_path);
        // Asked for now: the panel that opened has made the map narrower.
        let off_path = on_screen(&mut shown, &context, 3);
        click_at(&mut shown, &context, off_path);

        assert_eq!(pinned(&shown), Some(3));
        assert_eq!(seen(&shown), Some((3, 0)));
        assert_eq!(shown.ask_path, Some((3, 0)));
        // The three before it are on another path.
        assert!(!shown.pin.as_ref().unwrap().holds((1, 0)));
    }

    #[test]
    fn what_pointing_lit_stays_lit_after_a_click_and_after_the_path_comes() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);
        frame(&context, &mut shown, vec![egui::Event::PointerMoved(at)]);
        let hovered = shown.lit.clone();
        assert_eq!(hovered.len(), 2);

        click_at(&mut shown, &context, at);
        assert!(hovered.iter().all(|coin| shown.lit.contains(coin)));
        // The index's answer may stop short of what the scope held.
        shown.take(Update::Path {
            at: (1, 0),
            coins: Vec::new(),
            left_out: 0,
        });
        frame(&context, &mut shown, Vec::new());
        assert!(hovered.iter().all(|coin| shown.lit.contains(coin)));
    }

    #[test]
    fn escape_lets_go_and_a_click_on_empty_space_does_not() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);

        click_at(&mut shown, &context, at);
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&context, &mut shown, vec![escape]);
        assert_eq!(pinned(&shown), None);

        click_at(&mut shown, &context, at);
        assert_eq!(pinned(&shown), Some(1));
        click_at(&mut shown, &context, at + vec2(0.0, 40.0));
        assert_eq!(pinned(&shown), Some(1));
    }

    #[test]
    fn a_pinned_way_grows_with_new_blocks_and_never_shrinks() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 2);
        click_at(&mut shown, &context, at);
        assert_eq!(shown.lit.len(), 2);

        shown.take(Update::Blocks(vec![spender(3)]));
        frame(&context, &mut shown, Vec::new());
        answer(&mut shown, &chain(4));
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.lit.len(), 3);

        // A scope with only its first coins.
        shown.take(Update::Scope {
            blocks: 0..2,
            coins: chain(2).into_iter().map(|block| block.coins).collect(),
            outs: chain(2)
                .iter()
                .map(|block| vec![0; block.txs as usize])
                .collect(),
        });
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.lit.len(), 3);

        shown.take(Update::Reset);
        assert_eq!(pinned(&shown), None);
        assert_eq!(shown.lit, []);
    }

    #[test]
    fn a_pin_asks_for_its_whole_way_and_takes_only_its_own() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);
        click_at(&mut shown, &context, at);
        assert_eq!(shown.ask_path.take(), Some((1, 0)));

        let whole = |at, coins: u32| Update::Path {
            at,
            left_out: coins * 2,
            coins: (1..=coins)
                .map(|spender| load::Spend {
                    maker: (spender - 1, 0),
                    spender: (spender, 0),
                    amount: 100_000_000,
                })
                .collect(),
        };
        let stops = "The path stops at 500 transactions: at least 6 more are left out";
        // Asked for a pin that has moved since.
        shown.take(whole((0, 0), 1));
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.lit.len(), 2);

        shown.take(Update::Blocks(vec![spender(3)]));
        shown.take(whole((1, 0), 3));
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.lit.len(), 3);
        assert!(shown.status().contains(stops), "{}", shown.status());
    }

    /// The card of the second block of [`chain`]: it spends what the first
    /// paid to `1`, and pays `2`, with change back to `1`.
    fn card() -> load::Card {
        let side = |id, amount, ties: &[At]| load::Side {
            id,
            amount,
            txs: 3,
            ties: ties.to_vec(),
        };

        load::Card {
            at: (1, 0),
            inputs: vec![side(1, 500_000_000, &[(0, 0)])],
            outputs: vec![side(2, 300_000_000, &[(2, 0)]), side(1, 100_000_000, &[])],
        }
    }

    /// Where the row of the panel at `index` is.
    fn row(context: &egui::Context, index: usize) -> Pos2 {
        context
            .read_response(egui::Id::unique(("row", index)))
            .expect("the row is drawn")
            .rect
            .center()
    }

    fn key(key: egui::Key) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    /// Writes `text` into the search box and presses Enter.
    fn search(shown: &mut Shown, context: &egui::Context, text: &str) {
        context.memory_mut(|memory| memory.request_focus(egui::Id::unique("search")));
        frame(context, shown, Vec::new());
        frame(context, shown, vec![egui::Event::Text(text.to_string())]);
        frame(context, shown, vec![key(egui::Key::Enter)]);
    }

    fn found(txs: &[At]) -> Update {
        Update::Search {
            text: "id 9".to_string(),
            found: Some(load::Found {
                id: 9,
                balance: 0,
                txs: txs.to_vec(),
                more: false,
            }),
        }
    }

    #[test]
    fn a_pin_asks_for_its_addresses_and_their_texts() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);

        click_at(&mut shown, &context, at);
        assert_eq!(shown.ask_card.take(), Some((1, 0)));
        shown.take(Update::Card(card()));
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.ask_card, None);
        assert_eq!(shown.ask_texts.take(), Some(vec![1, 2]));

        shown.take(Update::Text { id: 1, text: None });
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.ask_texts.take(), Some(vec![2]));

        // New blocks may spend what it paid.
        shown.take(Update::Blocks(vec![spender(3)]));
        assert_eq!(shown.ask_card.take(), Some((1, 0)));
    }

    #[test]
    fn a_row_pointed_at_copies_its_address_in_full() {
        let text = "1BoatSLRHtKNngkdXEeobR76b53LETtpyT";
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);
        click_at(&mut shown, &context, at);
        shown.take(Update::Card(card()));
        shown.take(Update::Text {
            id: 1,
            text: Some(text.to_string()),
        });
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());

        let first = row(&context, 1);
        frame(&context, &mut shown, vec![egui::Event::PointerMoved(first)]);
        let button = context
            .read_response(egui::Id::unique(("copy", 1_usize)))
            .expect("the button shows")
            .rect
            .center();
        click_at_and_copied(&mut shown, &context, button, text);
        frame(&context, &mut shown, vec![egui::Event::PointerMoved(first)]);
        let button = context
            .read_response(egui::Id::unique(("amount", 1_usize)))
            .expect("the button shows")
            .rect
            .center();
        click_at_and_copied(&mut shown, &context, button, "5.00000000");
        // The row under the words was not clicked.
        assert_eq!(shown.ask_search, None);
    }

    /// Where `text` is written.
    fn written(context: &egui::Context, shown: &mut Shown, text: &str) -> Pos2 {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))),
            ..Default::default()
        };
        let mut out = context.run_ui(input, |ui| {
            panels(ui, shown);
        });
        out.textures_delta.clear();

        out.shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(shape) if shape.galley.text() == text => {
                    Some(shape.visual_bounding_rect().center())
                }
                _ => None,
            })
            .expect("it is written")
    }

    /// Clicks at `pos`, after which `text` is copied.
    fn click_at_and_copied(shown: &mut Shown, context: &egui::Context, pos: Pos2, text: &str) {
        frame(context, shown, vec![egui::Event::PointerMoved(pos)]);
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(context, shown, vec![button(true)]);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))),
            events: vec![button(false)],
            ..Default::default()
        };
        let (mut laid, output) = lay_out(context, input, shown);
        laid.textures.clear();
        let copy = egui::OutputCommand::CopyText(text.to_string());
        assert_eq!(output.commands, [copy]);
    }

    #[test]
    fn a_row_pointed_at_is_tied_in_gold_and_a_click_searches_it() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);
        click_at(&mut shown, &context, at);
        shown.take(Update::Card(card()));
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());

        // "came from", its row, "went to", then the row of 2.
        let to = row(&context, 3);
        frame(&context, &mut shown, vec![egui::Event::PointerMoved(to)]);
        frame(&context, &mut shown, Vec::new());
        let ends: Vec<(u32, u32)> = shown
            .gold
            .iter()
            .map(|gold| (gold.from.time, gold.to.time))
            .collect();
        assert_eq!(ends, [(1_600, 2_200)]);

        click_at(&mut shown, &context, to);
        assert_eq!(shown.ask_search.take().as_deref(), Some("id 2"));
        // The pin stays.
        assert_eq!(pinned(&shown), Some(1));
    }

    #[test]
    fn no_row_of_the_panel_is_tied_in_the_addresses_mode() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);
        click_at(&mut shown, &context, at);
        shown.take(Update::Card(card()));
        shown.mode = Mode::Addresses;
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());

        let to = row(&context, 3);
        frame(&context, &mut shown, vec![egui::Event::PointerMoved(to)]);
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.gold.len(), 0);
    }

    #[test]
    fn a_searched_address_is_threaded_in_gold() {
        let (mut shown, context) = close();

        search(&mut shown, &context, "id 9");
        assert_eq!(shown.ask_search.take().as_deref(), Some("id 9"));
        shown.take(found(&[(0, 0), (1, 0), (2, 0)]));
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.gold.len(), 2);

        // An answer to something else changes nothing.
        shown.take(Update::Search {
            text: "id 8".to_string(),
            found: None,
        });
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.gold.len(), 2);

        // New blocks may bring more of its transactions.
        shown.take(Update::Blocks(vec![spender(3)]));
        assert_eq!(shown.ask_newer.take(), Some(("id 9".to_string(), (2, 0))));
        shown.take(Update::More {
            text: "id 9".to_string(),
            balance: 0,
            txs: vec![(2, 0), (3, 0)],
            more: false,
        });
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.gold.len(), 3);
        shown.take(Update::Reset);
        assert_eq!(shown.gold, []);
        assert_eq!(shown.ask_search.take().as_deref(), Some("id 9"));
    }

    #[test]
    fn a_search_in_pieces_moves_the_view_once_whole() {
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(100)));
        shown.camera.as_mut().unwrap().show(1_000.0, 2_800.0);
        let context = egui::Context::default();
        search(&mut shown, &context, "id 9");
        let before = shown.camera.unwrap().times();

        shown.take(Update::Search {
            text: "id 9".to_string(),
            found: Some(load::Found {
                id: 9,
                balance: 0,
                txs: vec![(50, 0)],
                more: true,
            }),
        });
        assert_eq!(shown.camera.unwrap().times(), before);
        // What is still coming is not asked for again.
        shown.take(Update::Blocks(vec![spender(100)]));
        assert_eq!(shown.ask_newer, None);

        shown.take(Update::More {
            text: "id 9".to_string(),
            balance: 0,
            txs: vec![(60, 0)],
            more: false,
        });
        let (left, span) = shown.camera.unwrap().times();
        let times = shown.addresses.dots().iter().map(|dot| f64::from(dot.time));
        assert_eq!(times.clone().count(), 2);
        for time in times {
            assert!((left..=left + span).contains(&time));
        }
    }

    #[test]
    fn a_search_with_nothing_in_view_goes_to_it() {
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(100)));
        shown.camera.as_mut().unwrap().show(1_000.0, 2_800.0);
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());

        search(&mut shown, &context, "id 9");
        shown.take(found(&[(90, 0)]));

        let (left, span) = shown.camera.unwrap().times();
        let at = f64::from(shown.map.dot(90, 0).unwrap().time);
        assert!(left < at && at < left + span);
    }

    #[test]
    fn single_dots_ask_for_their_blocks_once_and_rings_let_them_go() {
        let (mut shown, context) = close();
        assert_eq!(shown.map.dots().len(), 3);

        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.ask, None);

        let mut years = years();
        years
            .camera
            .as_mut()
            .unwrap()
            .show(1_231_006_505.0, 1_231_009_000.0);
        frame(&context, &mut years, Vec::new());
        assert!(years.ask.is_some());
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
    fn a_map_short_of_room_says_what_it_left_out() {
        let mut shown = Shown::new(1);
        // Seven blocks an hour apart, so arcs between hours.
        let blocks = (0..7)
            .map(|height| Block {
                time: 1_000 + height * 3_600,
                gap: if height == 0 { 0 } else { 3_600 },
                ..spender(height)
            })
            .collect();
        shown.take(Update::Blocks(blocks));

        assert!(shown.status().contains("left out"), "{}", shown.status());
    }

    /// The three blocks of [`close`] in the addresses mode, where in each the
    /// address 7 pays the address 8.
    fn in_rows() -> (Shown, egui::Context) {
        let (mut shown, context) = close();
        shown.mode = Mode::Addresses;
        frame(&context, &mut shown, Vec::new());
        let blocks = shown.ask_flows.take().unwrap();
        let txs = blocks
            .clone()
            .map(|height| Flow {
                at: (height, 0),
                inputs: vec![(7, 10)],
                outputs: vec![(8, 9)],
            })
            .collect();
        shown.take(Update::Flows { blocks, txs });
        frame(&context, &mut shown, Vec::new());

        (shown, context)
    }

    #[test]
    fn the_addresses_mode_keeps_the_view_and_asks_for_what_its_rows_need() {
        let (mut shown, context) = close();
        let view = shown.camera.unwrap().times();
        shown.mode = Mode::Addresses;
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.camera.unwrap().times(), view);
        // No dots are held while rows show.
        assert_eq!(shown.map.dots().len(), 0);
        assert!(shown.ask_flows.is_some());

        let (shown, _) = in_rows();
        assert_eq!(shown.ask_history, Some(vec![7, 8]));
        assert_eq!(shown.ask_texts, Some(vec![7, 8]));
    }

    #[test]
    fn a_name_clicked_is_searched_and_a_bar_clicked_is_pinned() {
        let (mut shown, context) = in_rows();
        let (area, _) = frame(&context, &mut shown, Vec::new());

        click_at(&mut shown, &context, area.min + vec2(30.0, 58.0));
        assert_eq!(shown.ask_search.as_deref(), Some("id 7"));

        // Between the two rows, at the time of the second block.
        let plot = f64::from(area.width() - 170.0);
        let size = Size {
            width: plot,
            height: f64::from(area.height() - 70.0),
        };
        let dot = shown.map.dot(1, 0).unwrap();
        let time = f64::from(dot.time) + f64::from(dot.offset);
        #[allow(clippy::cast_possible_truncation)]
        let x = 170.0 + shown.camera.unwrap().x(time, size) as f32;
        click_at(&mut shown, &context, area.min + vec2(x, 86.0));
        assert_eq!(pinned(&shown), Some(1));
        assert_eq!(shown.ask_path, Some((1, 0)));
    }

    #[test]
    fn the_dots_slide_when_the_zoom_changes_the_axes() {
        // A transaction every ten minutes, for two days.
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(300)));
        shown.camera.as_mut().unwrap().show(1_000.0, 4_600.0);
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.lay, Lay::still(Axes::Blocks));

        // A day across: a column is an hour.
        shown.camera.as_mut().unwrap().show(1_000.0, 87_400.0);
        frame(&context, &mut shown, Vec::new());
        assert_eq!((shown.lay.from, shown.lay.to), (Axes::Blocks, Axes::Hours));
        assert!(shown.lay.done < 1.0);

        for _ in 0..30 {
            frame(&context, &mut shown, Vec::new());
        }
        assert!((shown.lay.done - 1.0).abs() < 1e-6);
    }

    #[test]
    fn a_pinned_dot_clicked_again_opens_its_tree_and_escape_goes_back() {
        let (mut shown, context) = close();
        let at = on_screen(&mut shown, &context, 1);

        click_at(&mut shown, &context, at);
        assert!(shown.tree.is_none());
        click_at(&mut shown, &context, at);
        assert_eq!(shown.ask_tree.take(), Some((1, 0)));
        let node = |block| Node {
            at: (block, 0),
            spent: 100,
            out: 100,
            unspent: 0,
            more_back: 0,
            more_on: 0,
        };
        let coin = |maker, spender| load::Spend {
            maker: (maker, 0),
            spender: (spender, 0),
            amount: 100,
        };
        shown.take(Update::Tree(Tree {
            at: (1, 0),
            nodes: vec![node(1), node(0), node(2)],
            coins: vec![coin(0, 1), coin(1, 2)],
            beyond: 0,
            spends: vec![((0, 0), (1, 0), 1), ((1, 0), (2, 0), 2)],
            pays: vec![((0, 0), 1), ((1, 0), 2), ((1, 0), 1)],
        }));
        frame(&context, &mut shown, Vec::new());
        // The map is not drawn under it.
        assert_eq!(shown.map.dots().len(), 0);

        // A click on an amount of the tree copies it.
        let amount = written(&context, &mut shown, "0.00000100 BTC");
        click_at_and_copied(&mut shown, &context, amount, "0.00000100");

        // A click on an address lights its way, and does not search it.
        shown.take(Update::Card(card()));
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        let traced = |shown: &Shown| shown.tree.as_ref().and_then(TreeView::traced);
        let first = row(&context, 1);
        click_at(&mut shown, &context, first);
        assert_eq!(traced(&shown), Some(1));
        assert_eq!(shown.ask_search, None);
        click_at(&mut shown, &context, first);
        assert_eq!(traced(&shown), None);
        click_at(&mut shown, &context, first);
        frame(&context, &mut shown, vec![key(egui::Key::Escape)]);
        assert_eq!(traced(&shown), None);
        assert!(shown.tree.is_some());

        frame(&context, &mut shown, vec![key(egui::Key::Escape)]);
        assert!(shown.tree.is_none());
        // The pin stays.
        assert_eq!(pinned(&shown), Some(1));
    }

    #[test]
    fn a_locked_scale_keeps_the_axes_and_the_dots_when_zoomed_out() {
        // A transaction every ten minutes, for two days.
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(300)));
        shown.camera.as_mut().unwrap().show(1_000.0, 4_600.0);
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        shown.lock = Some(Lock::Dots(shown.lay.to));
        assert_eq!(shown.lay.to, Axes::Blocks);

        // Two days across: unlocked, columns would be days.
        shown.camera.as_mut().unwrap().show(1_000.0, 173_800.0);
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.lay, Lay::still(Axes::Blocks));
        assert_eq!(shown.fold_level(1280.0), None);

        // So narrow that unlocked it would be rings, but not while locked.
        assert_eq!(shown.fold_level(40.0), None);
        // The addresses mode has no lock: it folds as if there were none.
        shown.mode = Mode::Addresses;
        assert!(shown.fold_level(40.0).is_some());
        shown.mode = Mode::Transactions;

        shown.lock = None;
        frame(&context, &mut shown, Vec::new());
        assert_eq!(shown.lay.to, Axes::of(shown.camera.unwrap().times().1));
    }

    #[test]
    fn locked_rings_stay_rings_of_their_period_at_any_zoom() {
        let mut shown = years();
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        let level = shown.fold_level(1280.0).unwrap();
        shown.lock = Some(Lock::Rings(level));
        let (first, last) = shown.map.times().unwrap();
        let middle = f64::from(first) / 2.0 + f64::from(last) / 2.0;

        // Unlocked, the narrow ones would be finer rings or dots.
        for span in [LEAST_SPAN, 86_400.0, 1e9] {
            let camera = shown.camera.as_mut().unwrap();
            camera.show(middle - span / 2.0, middle + span / 2.0);
            frame(&context, &mut shown, Vec::new());
            assert_eq!(shown.fold_level(1280.0), Some(level));
        }
        let camera = shown.camera.as_mut().unwrap();
        camera.show(middle, middle + 60.0);
        shown.lock = None;
        assert_ne!(shown.fold_level(1280.0), Some(level));
    }

    #[test]
    fn locked_rings_go_no_further_out_than_can_be_drawn() {
        let mut shown = years();
        let context = egui::Context::default();
        shown.lock = Some(Lock::Rings(Level::Hour));
        shown.camera.as_mut().unwrap().fit();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());

        let (_, span) = shown.camera.unwrap().times();
        assert!(span <= MOST_RINGS * Level::Hour.nominal());
        assert!(span > MOST_RINGS * Level::Hour.nominal() - 3_600.0);
        assert_eq!(shown.fold_level(1280.0), Some(Level::Hour));
        let stopped = shown.camera.unwrap().times();
        wheel(
            &mut shown,
            &context,
            pos2(900.0, 300.0),
            -200.0,
            egui::Modifiers::NONE,
        );
        assert_eq!(shown.camera.unwrap().times(), stopped);
        assert_eq!(shown.stopped, Some(stopped));
    }

    /// Transactions of 1,000 a block, ten minutes apart, for forty blocks.
    fn busy() -> (Shown, egui::Context) {
        let blocks: Vec<Block> = (0..40)
            .map(|height| Block {
                txs: 1_000,
                ..spender(height)
            })
            .collect();
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(blocks));
        shown.camera.as_mut().unwrap().show(1_000.0, 4_600.0);
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        shown.lock = Some(Lock::Dots(shown.lay.to));

        (shown, context)
    }

    /// The transactions of the blocks of the view.
    fn in_view(shown: &Shown) -> u64 {
        let (left, span) = shown.camera.unwrap().times();
        shown.map.count_before(left + span) - shown.map.count_before(left)
    }

    #[test]
    fn locked_dots_go_no_further_out_than_a_scope_holds() {
        let (mut shown, context) = busy();

        for _ in 0..8 {
            wheel(
                &mut shown,
                &context,
                pos2(900.0, 300.0),
                -200.0,
                egui::Modifiers::NONE,
            );
        }

        assert_eq!(shown.fold_level(1280.0), None);
        assert!(in_view(&shown) <= shown.map.scope_txs());
        let stopped = shown.camera.unwrap().times();
        assert_eq!(shown.stopped, Some(stopped));
        // Further out does nothing, and it still zooms in.
        wheel(
            &mut shown,
            &context,
            pos2(900.0, 300.0),
            -200.0,
            egui::Modifiers::NONE,
        );
        assert_eq!(shown.camera.unwrap().times(), stopped);
        wheel(
            &mut shown,
            &context,
            pos2(900.0, 300.0),
            200.0,
            egui::Modifiers::NONE,
        );
        assert!(shown.camera.unwrap().times().1 < stopped.1);
    }

    #[test]
    fn a_locked_view_made_wider_than_a_scope_is_drawn_in() {
        let (mut shown, context) = busy();

        // As a step out or the timeline would.
        shown.camera.as_mut().unwrap().show(0.0, 24_000.0);
        frame(&context, &mut shown, Vec::new());

        assert_eq!(shown.fold_level(1280.0), None);
        assert!(in_view(&shown) <= shown.map.scope_txs());
        let (left, span) = shown.camera.unwrap().times();
        // Around the same middle, and as wide as fits.
        assert!((left + span / 2.0 - 12_000.0).abs() < 1.0);
        assert!(in_view(&shown) >= shown.map.scope_txs() - 1_000);

        shown.lock = None;
        shown.camera.as_mut().unwrap().show(0.0, 24_000.0);
        frame(&context, &mut shown, Vec::new());
        assert!((shown.camera.unwrap().times().1 - 24_000.0).abs() < 1.0);
    }

    /// A frame of a window that has been open for `time` seconds.
    fn frame_at(context: &egui::Context, shown: &mut Shown, time: f64, events: Vec<egui::Event>) {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 720.0))),
            time: Some(time),
            events,
            ..Default::default()
        };
        let (mut laid, _) = lay_out(context, input, shown);
        laid.textures.clear();
    }

    /// As [`answer`], with the coins spent later too.
    fn answer_whole(shown: &mut Shown, blocks: &[Block]) {
        let asked = shown.ask.clone();
        answer(shown, blocks);
        if let Some(asked) = asked {
            shown.take(Update::Outgoing {
                blocks: asked,
                coins: Vec::new(),
            });
        }
    }

    /// An opened window that warps by itself, with `blocks` read.
    fn opened(blocks: Vec<Block>) -> (Shown, egui::Context) {
        let mut shown = Shown::new(ROOM);
        shown.screensaver = true;
        shown.take(Update::Blocks(blocks));
        let context = egui::Context::default();
        frame_at(&context, &mut shown, 0.0, Vec::new());

        (shown, context)
    }

    #[test]
    fn at_opening_the_map_draws_itself_from_the_first_block_and_waits_for_nothing() {
        // Three weeks of blocks.
        let blocks = chain(3_000);
        let (mut shown, context) = opened(blocks.clone());
        assert!((shown.until() - 1_000.0).abs() < 1.0);

        // It zooms in, and then goes on though nothing is read.
        let mut time = 0.0;
        for _ in 0..30 {
            time += 0.1;
            frame_at(&context, &mut shown, time, Vec::new());
        }
        assert!(shown.until() > 1_000.0 + 86_400.0);
        assert!(shown.map.dots().is_empty() && !shown.bare.dots.is_empty());

        let mut drawn = shown.until();
        while shown.warp.is_some() {
            time += 0.1;
            assert!(time < 60.0);
            answer_whole(&mut shown, &blocks);
            frame_at(&context, &mut shown, time, Vec::new());
            if shown.warp.is_some() {
                // A tenth of a second is a tenth of a day at most.
                assert!(shown.until() >= drawn && shown.until() - drawn < 8_641.0);
                drawn = shown.until();
            }
        }
        let last = f64::from(shown.map.dot(2_999, 0).unwrap().clock);
        assert!(last - drawn < 8_641.0);
    }

    #[test]
    fn a_click_stops_a_warp_and_does_nothing_else() {
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(3)));
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        assert!(shown.warp.is_none());

        let button = shown.controls.center();
        click_at(&mut shown, &context, button);
        assert!(shown.warp.is_some());

        click_at(&mut shown, &context, pos2(600.0, 300.0));
        assert!(shown.warp.is_none());
        assert!(shown.pin.is_none());
        assert!(shown.kept.is_some());
    }

    #[test]
    fn the_warp_button_starts_at_the_left_edge_of_the_view() {
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(3_000)));
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        let first = f64::from(shown.map.times().unwrap().0);

        // With the whole chain in view, that is block 0.
        let button = shown.controls.center();
        click_at(&mut shown, &context, button);
        assert!((shown.until() - first).abs() < 1.0);
        frame(&context, &mut shown, vec![key(egui::Key::Escape)]);

        let camera = shown.camera.as_mut().unwrap();
        camera.show(1_000_000.0, 1_100_000.0);
        frame(&context, &mut shown, Vec::new());
        let button = shown.controls.center();
        click_at(&mut shown, &context, button);
        assert!((shown.until() - 1_000_000.0).abs() < 1.0);
    }

    #[test]
    fn warp_again_goes_on_from_where_it_stopped() {
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(3_000)));
        let context = egui::Context::default();
        let mut time = 0.0;
        frame_at(&context, &mut shown, time, Vec::new());
        shown.start_warp(None);
        for _ in 0..60 {
            time += 0.1;
            frame_at(&context, &mut shown, time, Vec::new());
        }

        // The stop button, the first of those shown while it warps.
        let stop = shown.controls.left_center() + vec2(8.0, 0.0);
        click_at(&mut shown, &context, stop);
        assert!(shown.warp.is_none());
        let kept = shown.kept.unwrap();

        // The buttons are laid out anew.
        frame(&context, &mut shown, Vec::new());
        let button = shown.controls.center();
        click_at(&mut shown, &context, button);
        let warp = shown.warp.unwrap();
        assert!((warp.at - kept.until).abs() < 1.0);
        assert!(!warp.zooming());
        let (left, span) = shown.camera.unwrap().times();
        assert!((left - kept.view.0).abs() < kept.view.1 * 1e-3);
        assert!((span - kept.view.1).abs() < kept.view.1 * 1e-3);
    }

    #[test]
    fn five_minutes_without_input_start_a_warp() {
        let (mut shown, context) = opened(chain(3));
        assert!(shown.warp.is_some());
        frame_at(&context, &mut shown, 1.0, vec![key(egui::Key::Escape)]);
        assert!(shown.warp.is_none());

        frame_at(&context, &mut shown, 250.0, Vec::new());
        assert!(shown.warp.is_none());
        frame_at(&context, &mut shown, 302.0, Vec::new());
        assert!(shown.warp.is_some());
    }

    #[test]
    fn a_touch_after_an_idle_warp_brings_the_window_back() {
        let (mut shown, context) = opened(chain(3));
        frame_at(&context, &mut shown, 1.0, vec![key(egui::Key::Escape)]);
        shown.camera.as_mut().unwrap().show(400.0, 2_800.0);
        shown.mode = Mode::Addresses;
        frame_at(&context, &mut shown, 2.0, Vec::new());
        let left = shown.camera.unwrap().times();

        frame_at(&context, &mut shown, 303.0, Vec::new());
        assert!(shown.warp.is_some());
        assert_eq!(shown.mode, Mode::Transactions);
        frame_at(&context, &mut shown, 305.0, Vec::new());
        assert_ne!(shown.camera.unwrap().times(), left);

        // The mouse only has to move.
        let moved = egui::Event::PointerMoved(pos2(600.0, 300.0));
        frame_at(&context, &mut shown, 306.0, vec![moved]);
        assert!(shown.warp.is_none());
        assert_eq!(shown.mode, Mode::Addresses);
        assert_eq!(shown.camera.unwrap().times(), left);
    }

    #[test]
    fn a_warp_waits_for_the_whole_chain() {
        let mut shown = Shown::new(ROOM);
        shown.screensaver = true;
        shown.take(Update::Reading { total: 10 });
        shown.take(Update::Blocks(chain(3)));
        let context = egui::Context::default();
        frame_at(&context, &mut shown, 0.0, Vec::new());
        assert!(shown.warp.is_none());

        shown.take(Update::Blocks(chain(10).split_off(3)));
        frame_at(&context, &mut shown, 0.1, Vec::new());
        assert!(shown.warp.is_some());
    }

    #[test]
    fn days_too_full_to_read_are_still_dots() {
        // Thirty days of 1,000 transactions every ten minutes.
        let blocks = (0..4_320)
            .map(|height| Block {
                txs: 1_000,
                coins: Vec::new(),
                ..spender(height)
            })
            .collect();
        let (mut shown, context) = opened(blocks);
        let mut time = 0.0;
        for _ in 0..40 {
            time += 0.1;
            frame_at(&context, &mut shown, time, Vec::new());
            assert_eq!(shown.fold_level(1280.0), None);
        }
        assert!(shown.warp.unwrap().full);
        assert!(shown.ask.is_none());
        // Its sizes and biggest lines are read instead.
        assert!(shown.busy && shown.ask_busy.is_some());
        // Every transaction of the view has its dot, and more.
        let (left, span) = shown.camera.unwrap().times();
        let need = shown.map.blocks_in(left, left + span);
        let [before, after] = shown.bare.around(&shown.map, need.clone(), 0..0);
        let count = shown.map.txs_before(need.end) - shown.map.txs_before(need.start);
        assert_eq!((before.len() + after.len()) as u64, count);
        assert!(count > shown.map.scope_txs());

        // They come, and their lines are drawn.
        let (asked, _) = shown.ask_busy.take().unwrap();
        let blocks = asked.len();
        shown.take(Update::Busy {
            start: asked.start,
            coins: asked.map(|height| spender(height).coins).collect(),
            outs: vec![vec![0]; blocks],
            all: vec![3; blocks],
        });
        frame_at(&context, &mut shown, time + 0.1, Vec::new());
        assert_ne!(shown.map.drawn_coins().1.len(), 0);
        assert!(shown.status().contains(". Lines: the biggest "));
    }

    #[test]
    fn a_stopped_warp_stays_as_it_was_until_the_view_is_zoomed() {
        // Thirty days of 1,000 transactions every ten minutes.
        let blocks = (0..4_320)
            .map(|height| Block {
                txs: 1_000,
                coins: Vec::new(),
                ..spender(height)
            })
            .collect();
        let (mut shown, context) = opened(blocks);
        let mut time = 0.0;
        for _ in 0..40 {
            time += 0.1;
            frame_at(&context, &mut shown, time, Vec::new());
        }
        let (view, until) = (shown.camera.unwrap().times(), shown.until());

        frame_at(&context, &mut shown, 5.0, vec![key(egui::Key::Escape)]);
        frame_at(&context, &mut shown, 5.1, Vec::new());
        assert!(shown.warp.is_none() && shown.warping());
        assert_eq!(shown.camera.unwrap().times(), view);
        assert!((shown.until() - until).abs() < 1.0);
        assert_eq!(shown.fold_level(1280.0), None);
        assert_ne!(shown.bare.dots.len(), 0);

        // Moved across, it is still in dots, and all the chain is drawn.
        let camera = shown.camera.as_mut().unwrap();
        camera.show(view.0 - 3_600.0, view.0 - 3_600.0 + view.1);
        frame_at(&context, &mut shown, 5.2, Vec::new());
        assert!(shown.warping() && shown.until().is_infinite());
        assert_eq!(shown.fold_level(1280.0), None);

        // Zoomed, the map is as ever.
        let camera = shown.camera.as_mut().unwrap();
        camera.show(view.0, view.0 + view.1 * 2.0);
        frame_at(&context, &mut shown, 5.3, Vec::new());
        assert!(!shown.warping());
        // Rings come where days are too narrow, and not for the many dots.
        assert_eq!(shown.fold_level(1280.0), None);
        assert!(shown.fold_level(40.0).is_some());
    }

    #[test]
    fn bare_dots_never_pass_the_most() {
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(30)));
        let map = &shown.map;
        let txs = |blocks: Range<u32>| map.txs_before(blocks.end) - map.txs_before(blocks.start);
        let most = txs(10..20).max(txs(14..24));
        assert!(txs(10..24) > most);

        let mut bare = Bare::default();
        bare.cover_within(map, 10..20, most);
        assert_eq!(bare.dots.len() as u64, txs(10..20));
        // Moved on, those behind go rather than pass the most.
        bare.cover_within(map, 14..24, most);
        assert_eq!(bare.blocks, 14..24);
        // A view that alone has more gets none.
        bare.cover_within(map, 0..30, most);
        assert_eq!(bare.dots.len(), 0);
    }

    /// Opens the settings, and gives the panel's place.
    fn open_settings(shown: &mut Shown, context: &egui::Context) -> Rect {
        frame(context, shown, Vec::new());
        let button = shown.settings_button.center();
        click_at(shown, context, button);
        frame(context, shown, Vec::new());
        assert!(shown.settings_open);

        shown.settings_panel
    }

    #[test]
    fn the_settings_are_used_without_stopping_a_warp() {
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(chain(3_000)));
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        shown.start_warp(None);

        let panel = open_settings(&mut shown, &context);
        // The first row is the coin lines.
        click_at(&mut shown, &context, panel.left_top() + vec2(14.0, 14.0));
        assert!(!shown.settings.lines);
        assert!(shown.warp.is_some());

        // Escape closes them, and a second one stops the warp.
        frame(&context, &mut shown, vec![key(egui::Key::Escape)]);
        assert!(!shown.settings_open && shown.warp.is_some());
        frame(&context, &mut shown, vec![key(egui::Key::Escape)]);
        assert!(shown.warp.is_none());
    }

    #[test]
    fn a_switch_is_kept_for_the_next_opening() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("window.toml");
        let mut shown = Shown::new(ROOM);
        shown.keep_settings_in(path.clone());
        shown.take(Update::Blocks(chain(3)));
        let context = egui::Context::default();
        let panel = open_settings(&mut shown, &context);
        assert!(!path.exists());
        click_at(&mut shown, &context, panel.left_top() + vec2(14.0, 14.0));

        let mut next = Shown::new(ROOM);
        next.keep_settings_in(path);
        assert!(!next.settings.lines && next.settings.sizes);
    }

    #[test]
    fn a_warp_by_itself_is_as_the_settings_say() {
        let mut shown = Shown::new(ROOM);
        shown.screensaver = true;
        shown.settings.warp_at_opening = false;
        shown.settings.idle_minutes = 2;
        shown.take(Update::Blocks(chain(3)));
        let context = egui::Context::default();
        frame_at(&context, &mut shown, 0.0, Vec::new());
        frame_at(&context, &mut shown, 100.0, Vec::new());
        assert!(shown.warp.is_none());
        frame_at(&context, &mut shown, 121.0, Vec::new());
        assert!(shown.warp.is_some());

        let mut shown = Shown::new(ROOM);
        shown.screensaver = true;
        shown.settings.warp_at_opening = false;
        shown.settings.warp_when_idle = false;
        shown.take(Update::Blocks(chain(3)));
        let context = egui::Context::default();
        frame_at(&context, &mut shown, 0.0, Vec::new());
        frame_at(&context, &mut shown, 100_000.0, Vec::new());
        assert!(shown.warp.is_none());
    }

    #[test]
    fn a_view_shows_its_dots_before_they_are_read() {
        let blocks = chain(3);
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(blocks.clone()));
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());
        assert!(shown.map.dots().is_empty() && shown.shows_bare());

        answer_whole(&mut shown, &blocks);
        frame(&context, &mut shown, Vec::new());
        assert!(!shown.map.dots().is_empty() && !shown.shows_bare());
    }

    #[test]
    fn a_locked_view_too_full_to_read_is_not_blank() {
        // A day of 1,000 transactions every ten minutes.
        let blocks: Vec<Block> = (0..144)
            .map(|height| Block {
                txs: 1_000,
                coins: Vec::new(),
                ..spender(height)
            })
            .collect();
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(blocks));
        shown.lock = Some(Lock::Dots(Axes::Days));
        let context = egui::Context::default();
        frame(&context, &mut shown, Vec::new());
        frame(&context, &mut shown, Vec::new());

        assert!(shown.ask.is_none());
        assert_eq!(shown.fold_level(1280.0), None);
        assert_eq!(shown.bare.dots.len(), 144_000);
    }

    #[test]
    fn a_dot_that_is_read_is_not_drawn_bare_too() {
        let blocks = chain(100);
        let mut shown = Shown::new(ROOM);
        shown.take(Update::Blocks(blocks));
        shown.bare.cover(&shown.map, 10..60);

        let each = |block: u32| {
            let from = shown.map.txs_before(10);
            usize::try_from(shown.map.txs_before(block) - from).unwrap()
        };
        assert_eq!(shown.bare.dots.len(), each(60));
        assert_eq!(
            shown.bare.around(&shown.map, 20..50, 30..40),
            [each(20)..each(30), each(40)..each(50)]
        );
        // Read all over, or not at all.
        assert_eq!(
            shown.bare.around(&shown.map, 20..50, 0..100),
            [each(20)..each(20), each(50)..each(50)]
        );
        assert_eq!(
            shown.bare.around(&shown.map, 20..50, 0..0),
            [each(20)..each(20), each(20)..each(50)]
        );

        // What follows is added, what is far behind is let go.
        let id = shown.bare.id;
        shown.bare.cover(&shown.map, 20..80);
        assert_eq!((shown.bare.id, shown.bare.dots.len()), (id, each(80)));
        shown.bare.cover(&shown.map, 70..90);
        assert_ne!(shown.bare.id, id);
        assert_eq!(shown.bare.dots.len(), each(90) - each(70));
    }
}
