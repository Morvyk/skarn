//! The host's tests, and the test [`ShellSource`] the host's later packages and previews use
//! (contract A12): a bar with three buttons, a popup with a text field, a two-level menu, and a
//! lock card for the secure band.
//!
//! The host's own cases run on the host alone (placement, stacking, caching, visibility, the
//! wall clock's wishes, the panel's damage), on the whole compositor without a GPU (the seat
//! harness: the panel switched on and off, outputs coming and going, `set-wall-clock`, the clock's
//! resolution following what shows) and on a headless compositor that renders (the bands in the
//! display's frames and in a capture's list).

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    time::{Duration, Instant},
};

use smithay::{
    backend::renderer::{
        element::{Element, Id},
        utils::CommitCounter,
    },
    input::pointer::CursorIcon,
    output::Output,
    utils::{Logical, Rectangle, Size},
};

use super::*;
use crate::{
    backend::{
        device::OutputId,
        headless::{headless_for_tests, HeadlessOutputSpec},
    },
    config::Config,
    input::seat_tests::Harness,
    panel::StandIn,
    ui::kit::{
        time::{Deadline, OverrideBase, Resolution, Tick, WallClockOverride},
        Align, TextStyle,
    },
};

/*
 * The test source
 */

/// What a surface of the test source is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestSurface {
    /// Three buttons ([`bar_button`]).
    Bar,
    /// A card with a text field.
    Popup,
    /// Three rows; the middle one opens [`TestSurface::Submenu`].
    Menu,
    Submenu,
    Tooltip,
    /// The lock card: the whole output in [`LOCK_CARD`].
    Lock,
}

/// The lock card's colour.
pub(crate) const LOCK_CARD: Rgba = Rgba::rgb(0x20, 0x40, 0xa0);

/// The widget of the bar's button `n` (0 ..= 2).
pub(crate) fn bar_button(n: usize) -> WidgetId {
    widget_id(["test/bar/0", "test/bar/1", "test/bar/2"][n])
}

/// Where the bar's button `n` is in the bar (bar-local).
pub(crate) fn bar_button_rect(n: usize) -> Rect {
    rect(4 + 44 * n as i32, 3, 40, 40)
}

/// The popup's text field.
pub(crate) const FIELD: WidgetId = widget_id("test/popup/field");

/// The menu's row `n` (0 ..= 2); row 1 opens the submenu.
pub(crate) fn menu_row(n: usize) -> WidgetId {
    widget_id(["test/menu/0", "test/menu/1", "test/menu/2"][n])
}

/// The test source: what each surface is, and what a test makes it report.
#[derive(Debug, Default)]
pub(crate) struct TestSource {
    /// What each surface is; a surface not listed is a bar.
    pub kinds: RefCell<BTreeMap<ShellId, TestSurface>>,
    pub revisions: RefCell<BTreeMap<ShellId, u64>>,
    /// Surfaces that show seconds.
    pub seconds: RefCell<BTreeSet<ShellId>>,
    /// Surfaces that change at a wall instant.
    pub wall_at: RefCell<BTreeMap<ShellId, i64>>,
    /// Surfaces that change by themselves at a monotonic instant.
    pub next: RefCell<BTreeMap<ShellId, Duration>>,
}

impl TestSource {
    fn kind(&self, id: ShellId) -> TestSurface {
        self.kinds.borrow().get(&id).copied().unwrap_or(TestSurface::Bar)
    }

    /// Records `id` as a `kind`.
    pub(crate) fn set(&self, id: ShellId, kind: TestSurface) {
        self.kinds.borrow_mut().insert(id, kind);
    }

    /// Moves `id`'s revision on.
    pub(crate) fn bump(&self, id: ShellId) {
        *self.revisions.borrow_mut().entry(id).or_default() += 1;
    }
}

impl ShellSource for TestSource {
    fn size(&self, id: ShellId, _cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        match self.kind(id) {
            TestSurface::Bar | TestSurface::Lock => Size::default(),
            TestSurface::Popup => (300, 200).into(),
            TestSurface::Menu => (240, 120).into(),
            TestSurface::Submenu => (200, 80).into(),
            TestSurface::Tooltip => (120, 24).into(),
        }
    }

    fn layout(&self, id: ShellId, size: Size<i32, Logical>, cx: &mut LayoutCx<'_, '_>) -> Frame {
        let mut frame = Frame::new(size);
        let theme = cx.theme;
        let card = |frame: &mut Frame, key: &str| frame.fill((widget_id(key), 0), frame.bounds(), theme.card, [8.0; 4]);
        match self.kind(id) {
            TestSurface::Bar => {
                for n in 0..3 {
                    let colour = if cx.state.hover == Some(bar_button(n)) {
                        theme.hover
                    } else {
                        Rgba::rgba(0, 0, 0, 0)
                    };
                    frame.fill((bar_button(n), 0), bar_button_rect(n), colour, [4.0; 4]);
                    frame.hit(bar_button(n), bar_button_rect(n), CursorIcon::Pointer);
                }
            }
            TestSurface::Popup => {
                card(&mut frame, "test/popup");
                let field = rect(12, 12, size.w - 24, 32);
                frame.fill((FIELD, 0), field, theme.tile, [4.0; 4]);
                frame.text(
                    (FIELD, 1),
                    field,
                    "text",
                    theme.font(TextStyle::Body),
                    theme.text,
                    Align::Start,
                );
                frame.hit(FIELD, field, CursorIcon::Text);
                frame.stop(FIELD, field);
            }
            TestSurface::Menu | TestSurface::Submenu => {
                card(&mut frame, "test/menu");
                let rows = if self.kind(id) == TestSurface::Menu { 3 } else { 2 };
                for n in 0..rows {
                    let row = rect(0, 40 * n as i32, size.w, 40);
                    frame.fill((menu_row(n), 0), row, Rgba::rgba(0, 0, 0, 0), [0.0; 4]);
                    frame.hit(menu_row(n), row, CursorIcon::Default);
                    frame.stop(menu_row(n), row);
                }
            }
            TestSurface::Tooltip => card(&mut frame, "test/tooltip"),
            TestSurface::Lock => frame.fill((widget_id("test/lock"), 0), frame.bounds(), LOCK_CARD, [0.0; 4]),
        }
        frame
    }

    fn revision(&self, id: ShellId) -> u64 {
        self.revisions.borrow().get(&id).copied().unwrap_or(0)
    }

    fn next_change(&self, id: ShellId, _now: Duration, _scale: f64) -> Option<Duration> {
        self.next.borrow().get(&id).copied()
    }

    fn wall_wants(&self, id: ShellId, _now: &WallTime) -> WallWants {
        WallWants {
            seconds: self.seconds.borrow().contains(&id),
            at_unix_ms: self.wall_at.borrow().get(&id).copied(),
        }
    }
}

/// A [`TestSource`] shared between a test and the panel's stand-in.
#[derive(Clone, Debug, Default)]
pub(crate) struct Shared(pub Rc<TestSource>);

impl ShellSource for Shared {
    fn size(&self, id: ShellId, cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        self.0.size(id, cx)
    }

    fn layout(&self, id: ShellId, size: Size<i32, Logical>, cx: &mut LayoutCx<'_, '_>) -> Frame {
        self.0.layout(id, size, cx)
    }

    fn revision(&self, id: ShellId) -> u64 {
        self.0.revision(id)
    }

    fn next_change(&self, id: ShellId, now: Duration, scale: f64) -> Option<Duration> {
        self.0.next_change(id, now, scale)
    }

    fn wall_wants(&self, id: ShellId, now: &WallTime) -> WallWants {
        self.0.wall_wants(id, now)
    }
}

/*
 * The host alone
 */

const OUT: &str = "OUT-1";

/// A host that knows [`OUT`]: 1280 × 720 logical at 1.5, showing everything.
struct Fixture {
    host: ShellHost,
    source: TestSource,
    deco: Decorations,
    theme: PanelTheme,
    stats: PanelStats,
}

impl Fixture {
    fn new() -> Fixture {
        let mut host = ShellHost::new();
        host.set_output(OUT, (1280, 720).into(), 1.5, OutputView::default());
        Fixture {
            host,
            source: TestSource::default(),
            deco: Decorations::new(&Default::default()),
            theme: PanelTheme::default(),
            stats: PanelStats::default(),
        }
    }

    fn open(&mut self, kind: TestSurface, spec: SurfaceSpec) -> ShellId {
        let id = self.host.open(spec, Duration::ZERO);
        self.source.set(id, kind);
        id
    }

    fn layout(&mut self, id: ShellId) -> bool {
        self.host.ensure_layout(
            id,
            &self.source,
            &mut self.deco,
            &self.theme,
            Duration::ZERO,
            &mut self.stats,
        )
    }

    /// The bar, laid out.
    fn bar(&mut self) -> ShellId {
        let id = self.open(TestSurface::Bar, SurfaceSpec::bar(OUT));
        assert!(self.layout(id));
        id
    }

    /// A popup above the bar's button `n`.
    fn popup_above(&mut self, bar: ShellId, n: usize) -> ShellId {
        let at = self.host.rect(bar).unwrap().loc;
        let button = bar_button_rect(n);
        let anchor = Rectangle::new(at + button.loc, button.size);
        self.open(
            TestSurface::Popup,
            SurfaceSpec {
                keyboard: KeyboardMode::OnOpen,
                animation: Some(Transition::POPUP),
                shadow: Some(ShadowStyle::POPUP),
                ..SurfaceSpec::new(
                    Band::Popup,
                    OUT,
                    Place::Anchored {
                        anchor,
                        edge: Edge::Above,
                        gap: 5,
                        align: CrossAlign::Centre,
                    },
                )
            },
        )
    }

    fn child(&mut self, kind: TestSurface, parent: ShellId, input: bool) -> ShellId {
        let anchor = self.host.rect(parent).unwrap_or_default();
        self.open(
            kind,
            SurfaceSpec {
                parent: Some(parent),
                input,
                ..SurfaceSpec::new(
                    Band::Popup,
                    OUT,
                    Place::Anchored {
                        anchor,
                        edge: Edge::Right,
                        gap: -place::SUBMENU_OVERLAP,
                        align: CrossAlign::Start,
                    },
                )
            },
        )
    }
}

#[test]
fn the_bar_is_the_bottom_strip_behind_its_content() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    assert_eq!(fx.host.rect(bar), Some(rect(0, 674, 1280, 46)));
    let frame = fx.host.frame(bar).unwrap();
    // The strip and its top edge first (at the back), then what the source drew.
    assert_eq!(frame.prims[0].key(), (STRIP, 0));
    assert_eq!(frame.prims[0].rect(), rect(0, 0, 1280, 46));
    assert_eq!(frame.prims[1].key(), (STRIP, 1));
    assert_eq!(frame.prims[1].rect(), rect(0, 0, 1280, 1));
    assert_eq!(frame.prims[2].key(), (bar_button(0), 0));
    assert_eq!(frame.hits.len(), 3);
    // A taller bar follows the theme.
    fx.theme.bar_height = 60;
    fx.theme.generation += 1;
    assert!(fx.layout(bar));
    assert_eq!(fx.host.rect(bar), Some(rect(0, 660, 1280, 60)));
}

#[test]
fn a_bar_popup_opens_above_its_button_and_off_the_bar() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    let popup = fx.popup_above(bar, 0);
    assert!(fx.layout(popup));
    let card = fx.host.rect(popup).unwrap();
    // Button 0 is at x 4..44: the card slides to the margin, 5 px above the button's top.
    assert_eq!(card, rect(place::MARGIN, 674 + 3 - 5 - 200, 300, 200));
    assert_eq!(fx.host.frame(popup).unwrap().size, (300, 200).into());
    // Without a bar on the output it is placed the same (it is anchored to the button).
    let wallpaper = fx.open(TestSurface::Lock, SurfaceSpec::wallpaper(OUT));
    assert!(fx.layout(wallpaper));
    assert_eq!(fx.host.rect(wallpaper), Some(rect(0, 0, 1280, 720)));
    assert_eq!(fx.host.frame(wallpaper).unwrap().prims[0].key(), (DESKTOP, 0));
}

#[test]
fn a_surface_is_laid_out_again_only_when_something_it_reads_changed() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    assert_eq!(fx.stats.layouts, 1);
    // Nothing changed.
    assert!(fx.layout(bar));
    assert_eq!(fx.stats.layouts, 1);
    // Its source moved on.
    fx.source.bump(bar);
    assert!(fx.layout(bar));
    assert_eq!(fx.stats.layouts, 2);
    // The pointer hovers a button.
    fx.host.state_mut(bar).unwrap().hover = Some(bar_button(1));
    assert!(fx.layout(bar));
    assert_eq!(fx.stats.layouts, 3);
    // The output's scale changed.
    fx.host.set_output(OUT, (1280, 720).into(), 2.0, OutputView::default());
    assert!(fx.layout(bar));
    assert_eq!(fx.stats.layouts, 4);
    // Invalidated by its owner.
    fx.host.invalidate(bar);
    assert!(fx.layout(bar));
    assert_eq!(fx.stats.layouts, 5);
    // Its source names an instant its content changes at: from then on it is laid out again.
    fx.host.surfaces.get_mut(&bar).unwrap().due = Some(Duration::ZERO);
    assert!(fx.layout(bar));
    assert_eq!(fx.stats.layouts, 6);
    assert!(fx.layout(bar));
    assert_eq!(fx.stats.layouts, 6);
    // On an output the host does not know it cannot be laid out.
    let lost = fx.open(
        TestSurface::Popup,
        SurfaceSpec::new(Band::Popup, "GONE", Place::Centred),
    );
    assert!(!fx.layout(lost));
}

#[test]
fn closing_a_menu_closes_its_submenu_and_tooltip_first() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    let menu = fx.popup_above(bar, 2);
    fx.source.set(menu, TestSurface::Menu);
    assert!(fx.layout(menu));
    let submenu = fx.child(TestSurface::Submenu, menu, true);
    let tooltip = fx.child(TestSurface::Tooltip, submenu, false);
    // Back to front: the menu, its submenu, the tooltip in front.
    assert_eq!(fx.host.stack(Band::Popup, OUT), vec![menu, submenu, tooltip]);
    let earlier_tooltip = fx.child(TestSurface::Tooltip, menu, false);
    let later = fx.child(TestSurface::Submenu, menu, true);
    assert_eq!(
        fx.host.stack(Band::Popup, OUT),
        vec![menu, submenu, later, tooltip, earlier_tooltip]
    );
    // The owner closes the menu: what belonged to it is reported, children first, latest first.
    fx.host.close(menu);
    assert_eq!(fx.host.dismissed(), vec![later, earlier_tooltip, tooltip, submenu]);
    assert!(!fx.host.is_open(Band::Popup, None));
    assert!(fx.host.is_open(Band::Bar, Some(OUT)));
    assert!(fx.host.dismissed().is_empty());
}

#[test]
fn the_host_closes_chains_for_the_lock_and_everything_for_a_lost_output() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    let menu = fx.popup_above(bar, 1);
    let submenu = fx.child(TestSurface::Submenu, menu, true);
    fx.host.dismiss_chains(None);
    // Each is reported: the host closed them.
    assert_eq!(fx.host.dismissed(), vec![submenu, menu]);
    assert!(fx.host.is_open(Band::Bar, Some(OUT)));
    let popup = fx.popup_above(bar, 0);
    fx.host.dismiss_output(OUT);
    assert_eq!(fx.host.dismissed(), vec![popup, bar]);
    assert!(fx.host.is_empty());
    assert!(fx.host.outputs.is_empty());
}

#[test]
fn which_bands_show() {
    let normal = Visible::of(OutputView::default());
    assert_eq!(
        (normal.wallpaper, normal.bar, normal.toast, normal.popup, normal.secure),
        (true, true, true, true, false)
    );
    let fullscreen = Visible::of(OutputView {
        fullscreen: true,
        ..OutputView::default()
    });
    assert_eq!(
        (
            fullscreen.wallpaper,
            fullscreen.bar,
            fullscreen.toast,
            fullscreen.popup,
            fullscreen.secure
        ),
        (false, false, false, true, false)
    );
    let locked = Visible::of(OutputView {
        locked: true,
        ..OutputView::default()
    });
    assert_eq!(
        (locked.wallpaper, locked.bar, locked.toast, locked.popup, locked.secure),
        (false, false, false, false, true)
    );
    let off = Visible::of(OutputView {
        lit: false,
        locked: true,
        fullscreen: true,
    });
    assert!(![Band::Wallpaper, Band::Bar, Band::Toast, Band::Popup, Band::Secure]
        .into_iter()
        .any(|band| off.band(band)));
}

#[test]
fn only_changes_that_show_ask_for_a_repaint() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    assert!(fx.host.take_repaints().contains(OUT));
    // A fullscreen window hides the bar: its changes repaint nothing.
    fx.host.set_output(
        OUT,
        (1280, 720).into(),
        1.5,
        OutputView {
            fullscreen: true,
            ..OutputView::default()
        },
    );
    fx.host.take_repaints();
    fx.host.invalidate(bar);
    assert!(fx.host.take_repaints().is_empty());
    // A popup over it does.
    fx.popup_above(bar, 0);
    assert!(fx.host.take_repaints().contains(OUT));
    // The window leaving shows the bar again: the output is repainted.
    fx.host.set_output(OUT, (1280, 720).into(), 1.5, OutputView::default());
    assert!(fx.host.take_repaints().contains(OUT));
}

#[test]
fn the_clock_wants_what_the_visible_surfaces_show() {
    let mut fx = Fixture::new();
    let now = WallTime {
        mono: Duration::ZERO,
        unix_ms: 1_000_000,
        utc_offset_s: 0,
        provisional: false,
    };
    let bar = fx.bar();
    assert_eq!(fx.host.wall_wants(&fx.source, &now), WallWants::default());
    fx.source.wall_at.borrow_mut().insert(bar, 1_060_000);
    let popup = fx.popup_above(bar, 0);
    fx.source.seconds.borrow_mut().insert(popup);
    fx.source.wall_at.borrow_mut().insert(popup, 1_030_000);
    assert_eq!(
        fx.host.wall_wants(&fx.source, &now),
        WallWants {
            seconds: true,
            at_unix_ms: Some(1_030_000)
        }
    );
    // Over a fullscreen window only the popup shows.
    fx.host.set_output(
        OUT,
        (1280, 720).into(),
        1.5,
        OutputView {
            fullscreen: true,
            ..OutputView::default()
        },
    );
    fx.host.close(popup);
    assert_eq!(fx.host.wall_wants(&fx.source, &now), WallWants::default());
}

#[test]
fn a_tick_lays_out_again_what_moved_on_and_a_jump_everything_that_shows() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    let popup = fx.popup_above(bar, 0);
    assert!(fx.layout(popup));
    let layouts = fx.stats.layouts;
    // Nothing moved on: nothing to lay out.
    fx.host.wall_tick(&fx.source, false);
    assert!(fx.layout(bar) && fx.layout(popup));
    assert_eq!(fx.stats.layouts, layouts);
    // The bar's clock moved on.
    fx.source.bump(bar);
    fx.host.wall_tick(&fx.source, false);
    assert!(fx.host.surfaces[&bar].stale && !fx.host.surfaces[&popup].stale);
    // The time jumped: everything that shows.
    assert!(fx.layout(bar));
    fx.host.wall_tick(&fx.source, true);
    assert!(fx.host.surfaces[&bar].stale && fx.host.surfaces[&popup].stale);
    // Hidden surfaces wait until they show.
    assert!(fx.layout(bar) && fx.layout(popup));
    fx.host.set_output(
        OUT,
        (1280, 720).into(),
        1.5,
        OutputView {
            locked: true,
            ..OutputView::default()
        },
    );
    fx.host.wall_tick(&fx.source, true);
    assert!(!fx.host.surfaces[&bar].stale && !fx.host.surfaces[&popup].stale);
}

#[test]
fn a_displayed_frame_counts_with_its_panel_damage_in_logical_pixels() {
    let mut fx = Fixture::new();
    fx.bar();
    let (a, b) = (Id::new(), Id::new());
    let drawn = |id: &Id, x: i32| Drawn {
        id: id.clone(),
        commit: CommitCounter::default(),
        geometry: Rectangle::new((x, 1011).into(), (60, 69).into()),
    };
    let frames = fx.host.frames.entry(OUT.to_owned()).or_default();
    frames.scale = 1.5;
    frames.current = vec![drawn(&a, 0), drawn(&b, 90)];
    fx.host.finish_frame(OUT, true, &mut fx.stats);
    assert_eq!(fx.stats.frames[OUT], 1);
    let damage: Vec<(i32, i32, i32, i32)> = fx.stats.last_damage[OUT]
        .iter()
        .map(|rect| (rect.x, rect.y, rect.width, rect.height))
        .collect();
    assert_eq!(damage, vec![(0, 674, 40, 46), (60, 674, 40, 46)]);
    // The same elements again: a frame without panel damage (not rendered: not counted).
    let frames = fx.host.frames.get_mut(OUT).unwrap();
    frames.current = vec![drawn(&a, 0), drawn(&b, 90)];
    fx.host.finish_frame(OUT, false, &mut fx.stats);
    assert_eq!(fx.stats.frames[OUT], 1);
    // Rendered for something else: counted, with no panel damage.
    let frames = fx.host.frames.get_mut(OUT).unwrap();
    frames.current = vec![drawn(&a, 0), drawn(&b, 90)];
    fx.host.finish_frame(OUT, true, &mut fx.stats);
    assert_eq!(fx.stats.frames[OUT], 2);
    assert!(fx.stats.last_damage[OUT].is_empty());
}

/*
 * The whole compositor, without a GPU
 */

/// `config` with the panel on (or off).
fn panel(on: bool, config: &Config) -> Config {
    let mut config = config.clone();
    config.general.panel = on;
    config
}

/// Switches the panel of `harness` from `old` to `new`, as a reload does.
fn apply(harness: &mut Harness, old: &Config, new: &Config) {
    harness.state.apply_panel_config(old, new);
    harness.dispatch();
}

/// A harness with one 1280 × 720 output, the test source standing in and the panel on.
fn panel_harness() -> Option<(Harness, Rc<TestSource>)> {
    let mut harness = Harness::new()?;
    harness.add_output(OUT, (1280, 720), (0, 0));
    let source = Rc::new(TestSource::default());
    harness.state.panel.stand_in = Some(StandIn(Box::new(Shared(source.clone()))));
    apply(&mut harness, &Config::default(), &panel(true, &Config::default()));
    Some((harness, source))
}

#[test]
fn switching_the_panel_opens_and_closes_its_surfaces_and_clock() {
    let Some((mut harness, _source)) = panel_harness() else {
        return;
    };
    let host = &harness.state.panel.host;
    let bar = host.bar(OUT).expect("a bar on the output");
    let wallpaper = host.wallpaper(OUT).expect("a wallpaper on the output");
    assert_eq!(host.spec(bar).unwrap().place, Place::BarStrip);
    // The clock runs, at the minute.
    let clock = &harness.state.panel.clock;
    assert!(clock.is_attached());
    assert_eq!(clock.resolution(), Resolution::Minute);
    assert!(matches!(clock.armed(), Some(Deadline::Realtime { unix_ms }) if unix_ms % 60_000 == 0));

    // A second output gets its own; one the config does not list gets none.
    let on = panel(true, &Config::default());
    let mut only = on.clone();
    only.panel.outputs = crate::panel::config::PanelOutputs::Only(vec![OUT.into()]);
    apply(&mut harness, &on, &only);
    harness.add_output("OUT-2", (800, 600), (1280, 0));
    let host = &harness.state.panel.host;
    assert!(host.bar("OUT-2").is_none());
    assert!(host.wallpaper("OUT-2").is_some());
    apply(&mut harness, &only, &on);
    assert!(harness.state.panel.host.bar("OUT-2").is_some());

    // Off: everything closes, reported, and no timer is left.
    apply(&mut harness, &on, &Config::default());
    let host = &mut harness.state.panel.host;
    assert!(host.is_empty());
    let dismissed = host.dismissed();
    assert!(dismissed.contains(&bar) && dismissed.contains(&wallpaper));
    assert!(!harness.state.panel.clock.is_attached());
    assert_eq!(harness.state.panel.clock.armed(), None);
}

#[test]
fn an_output_that_goes_takes_its_surfaces_with_it() {
    let Some((mut harness, _source)) = panel_harness() else {
        return;
    };
    let output = harness.add_output("OUT-2", (800, 600), (1280, 0));
    let bar = harness.state.panel.host.bar("OUT-2").expect("a bar");
    let wallpaper = harness.state.panel.host.wallpaper("OUT-2").expect("a wallpaper");
    harness.state.panel.host.dismissed();
    harness.state.on_output_removed(&output);
    let host = &mut harness.state.panel.host;
    assert_eq!(host.dismissed(), vec![wallpaper, bar]);
    assert!(host.bar(OUT).is_some());
}

#[test]
fn set_wall_clock_moves_the_clock_and_rearms_its_timer() {
    let Some((mut harness, _source)) = panel_harness() else {
        return;
    };
    let set = WallClockOverride {
        base: OverrideBase::Absolute {
            unix_ms: 1_790_000_000_000,
        },
        utc_offset_s: 3600,
        frozen: false,
    };
    harness.state.panel_set_wall_clock(Some(set));
    let mono: Duration = harness.state.clock.now().into();
    let now = harness.state.panel.clock.now(mono);
    assert!((1_790_000_000_000..1_790_000_001_000).contains(&now.unix_ms), "{now:?}");
    assert_eq!(now.utc_offset_s, 3600);
    // Its timer runs on the monotonic clock now, due at the override's next minute.
    let Some(Deadline::Monotonic { mono: due }) = harness.state.panel.clock.armed() else {
        panic!("armed {:?}", harness.state.panel.clock.armed());
    };
    let to_minute = 60_000 - 1_790_000_000_000 % 60_000;
    assert!(
        due > mono && due <= mono + Duration::from_millis(to_minute),
        "{due:?} {mono:?}"
    );
    // Back to the system's clock.
    harness.state.panel_set_wall_clock(None);
    assert!(matches!(
        harness.state.panel.clock.armed(),
        Some(Deadline::Realtime { .. })
    ));
}

#[test]
fn a_surface_showing_seconds_ticks_the_clock_every_second_while_it_is_open() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let now: Duration = harness.state.clock.now().into();
    let popup = harness
        .state
        .panel
        .host
        .open(SurfaceSpec::new(Band::Popup, OUT, Place::Centred), now);
    source.set(popup, TestSurface::Popup);
    source.seconds.borrow_mut().insert(popup);
    harness.dispatch();
    assert_eq!(harness.state.panel.clock.resolution(), Resolution::Second);
    assert!(matches!(
        harness.state.panel.clock.armed(),
        Some(Deadline::Realtime { unix_ms }) if unix_ms % 1000 == 0
    ));
    // Closed: back to the minute.
    harness.state.panel.host.close(popup);
    harness.dispatch();
    assert_eq!(harness.state.panel.clock.resolution(), Resolution::Minute);
    // A popup the lock closes stops wanting seconds too.
    let popup = harness
        .state
        .panel
        .host
        .open(SurfaceSpec::new(Band::Popup, OUT, Place::Centred), now);
    source.set(popup, TestSurface::Popup);
    source.seconds.borrow_mut().insert(popup);
    harness.dispatch();
    assert_eq!(harness.state.panel.clock.resolution(), Resolution::Second);
    harness.state.panel_host_lock_changed(true);
    assert_eq!(harness.state.panel.host.dismissed(), vec![popup]);
    assert_eq!(harness.state.panel.clock.resolution(), Resolution::Minute);
}

#[test]
fn the_clocks_ticks_count_as_timer_wakeups() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let before = harness.state.panel.stats.timer_wakeups;
    let bar = harness.state.panel.host.bar(OUT).unwrap();
    let mono: Duration = harness.state.clock.now().into();
    let tick = Tick {
        now: harness.state.panel.clock.now(mono),
        stepped: false,
    };
    harness.state.panel_wall_tick(tick);
    assert_eq!(harness.state.panel.stats.timer_wakeups, before + 1);
    // The host's timer: armed for a wish, fired once.
    source.bump(bar);
    harness.state.panel_wake_at(mono + Duration::from_millis(5));
    let deadline = Instant::now() + Duration::from_secs(5);
    while harness.state.panel.stats.timer_wakeups < before + 2 {
        assert!(Instant::now() < deadline, "the host's timer never fired");
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .unwrap();
    }
    assert_eq!(harness.state.panel.stats.timer_wakeups, before + 2);
}

/*
 * A headless compositor that renders
 */

const HEADLESS: &str = "HEADLESS-1";

/// The seat harness made headless, with one 640 × 480 output, the test source standing in and
/// the panel on; `None` (and why, printed) without a GPU.
fn rendering() -> Option<(Harness, Output, Rc<TestSource>)> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    let spec = HeadlessOutputSpec::parse(&format!("{HEADLESS}=640x480@60")).unwrap();
    let output = harness
        .state
        .add_headless_output(&spec)
        .expect("the output is added")
        .expect("the output is enabled");
    let source = Rc::new(TestSource::default());
    harness.state.panel.stand_in = Some(StandIn(Box::new(Shared(source.clone()))));
    apply(&mut harness, &Config::default(), &panel(true, &Config::default()));
    Some((harness, output, source))
}

/// Turns the event loop until `done` holds (5 s at most).
fn pump_until(harness: &mut Harness, what: &str, mut done: impl FnMut(&mut Skarn) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(&mut harness.state) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the event loop dispatches");
        harness.state.space.refresh();
    }
}

fn frames(state: &Skarn) -> u64 {
    state.panel.stats.frames.get(HEADLESS).copied().unwrap_or(0)
}

#[test]
fn the_display_draws_the_bands_and_an_idle_panel_draws_nothing_more() {
    let Some((mut harness, output, source)) = rendering() else {
        return;
    };
    pump_until(&mut harness, "a frame with the panel", |state| frames(state) > 0);
    // The first frame drew the wallpaper and the bar: their elements are its panel damage.
    let damage = harness.state.panel.stats.last_damage[HEADLESS].clone();
    assert!(
        damage
            .iter()
            .any(|rect| (rect.x, rect.y, rect.width, rect.height) == (0, 434, 640, 46)),
        "{damage:?}"
    );
    assert!(harness.state.panel.stats.layouts >= 2 && harness.state.panel.stats.rasters >= 2);
    // Idle: no frame for a while.
    let settled = Instant::now() + Duration::from_millis(100);
    pump_until(&mut harness, "the frames to settle", |_| Instant::now() >= settled);
    let idle = frames(&harness.state);
    let until = Instant::now() + Duration::from_millis(300);
    pump_until(&mut harness, "time to pass", |_| Instant::now() >= until);
    assert_eq!(frames(&harness.state), idle, "an idle panel rendered");

    // A hover damages the button only.
    let bar = harness.state.panel.host.bar(HEADLESS).unwrap();
    harness.state.panel.host.state_mut(bar).unwrap().hover = Some(bar_button(1));
    harness.dispatch();
    pump_until(&mut harness, "the hover's frame", |state| frames(state) > idle);
    let damage: Vec<(i32, i32, i32, i32)> = harness.state.panel.stats.last_damage[HEADLESS]
        .iter()
        .map(|rect| (rect.x, rect.y, rect.width, rect.height))
        .collect();
    assert_eq!(damage, vec![(48, 437, 40, 40)]);

    // A popup opens on its own frame, and a surface wanting a later instant is drawn then.
    let now: Duration = harness.state.clock.now().into();
    let popup = harness
        .state
        .panel
        .host
        .open(SurfaceSpec::new(Band::Popup, HEADLESS, Place::Centred), now);
    source.set(popup, TestSurface::Popup);
    let before = frames(&harness.state);
    harness.dispatch();
    pump_until(&mut harness, "the popup's frame", |state| {
        frames(state) > before && state.panel.host.rect(popup).is_some()
    });
    assert_eq!(
        harness.state.panel.host.rect(popup),
        Some(rect(170, (434 - 200) / 2, 300, 200))
    );
    let layouts = harness.state.panel.stats.layouts;
    let due: Duration = harness.state.clock.now().into();
    let due = due + Duration::from_millis(80);
    source.next.borrow_mut().insert(popup, due);
    source.bump(popup);
    harness.state.panel.host.invalidate(popup);
    harness.dispatch();
    pump_until(&mut harness, "the change it named", |state| {
        state.panel.stats.layouts >= layouts + 2
    });
    let now: Duration = harness.state.clock.now().into();
    assert!(now >= due, "laid out again before its instant");

    // Nothing of the secure band while unlocked.
    assert!(!harness.state.panel.host.secure_drawn(HEADLESS));
    let _ = output;
}

#[test]
fn a_capture_holds_the_bands_the_display_shows_but_no_secure_band() {
    let Some((mut harness, output, source)) = rendering() else {
        return;
    };
    pump_until(&mut harness, "a frame with the panel", |state| frames(state) > 0);
    let now: Duration = harness.state.clock.now().into();
    let secure = harness
        .state
        .panel
        .host
        .open(SurfaceSpec::new(Band::Secure, HEADLESS, Place::Cover), now);
    source.set(secure, TestSurface::Lock);
    let scale = smithay::utils::Scale::from(1.0);
    let sdr = crate::color::OutputColorState::SDR;
    let id = output.user_data().get::<OutputId>().copied().unwrap();
    let state = &mut harness.state;
    let device = state.backend.devices.get_mut(&id.node).unwrap();
    let mut shell = state.panel.scene(now, true);
    if let Some(shell) = shell.as_mut() {
        shell.begin(&output, &mut device.renderer, &mut state.decorations);
    }
    let (elements, _, _) = crate::backend::render_elements::output_elements_at(
        &output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        &mut device.renderer,
        &sdr,
        scale,
        shell.as_mut(),
    );
    // The wallpaper's backdrop at the back, the bar's strip in front of it; no lock card.
    let geometry: Vec<(i32, i32, i32, i32)> = elements
        .iter()
        .map(|element| {
            let rect = element.geometry(scale);
            (rect.loc.x, rect.loc.y, rect.size.w, rect.size.h)
        })
        .collect();
    assert_eq!(geometry.last(), Some(&(0, 0, 640, 480)));
    assert!(geometry.contains(&(0, 434, 640, 46)), "{geometry:?}");
    assert_eq!(geometry.iter().filter(|rect| **rect == (0, 0, 640, 480)).count(), 1);
    // The display's frame counts are the display's: the capture recorded nothing.
    assert!(state.panel.host.frames[HEADLESS].current.is_empty());
}
