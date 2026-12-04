//! The host's tests, and the test [`ShellSource`] the host's later packages and previews use
//! (contract A12): a bar with three buttons, a popup with a text field, a two-level menu, a lock
//! card for the secure band, and a card of controls (a scroll view, a wheel target, a slider and
//! widgets whose hover is timed).
//!
//! The host's own cases run on the host alone (placement, stacking, caching, visibility, the
//! wall clock's wishes, the panel's damage), on the whole compositor without a GPU (the seat
//! harness: the panel switched on and off, outputs coming and going, `set-wall-clock`, the clock's
//! resolution following what shows) and on a headless compositor that renders (the bands in the
//! display's frames and in a capture's list).
//!
//! The input cases (KIT.8) run on the host alone (hit testing, clicks, drags, the wheel, hover
//! timing on a made-up clock, keys) and on the whole compositor with wayland-client clients: the
//! light popup grab, the keyboard focus a surface takes and gives back, the key filter, and A26's
//! client grabs and focus loss.
//!
//! The anchor cases (KIT.13) read the test source's anchors (every widget above by a key of its
//! own, [`TestSource::anchors`]) on the host alone at 1, 1.5 and 2, and on the whole compositor
//! along CMP's first path: a click on a bar button drained from the queue opens a popup anchored
//! to that button.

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
    desktop::Window,
    input::pointer::CursorIcon,
    output::Output,
    reexports::wayland_server::Resource as _,
    utils::{Logical, Point, Rectangle, Size},
};
use wayland_client::Proxy as _;

use super::*;
use crate::{
    backend::{
        device::OutputId,
        headless::{headless_for_tests, HeadlessOutputSpec},
    },
    config::Config,
    effects::{rules::BlurMode, state::PanelRules, Effects, PanelKind},
    input::{
        seat_tests::{App, Harness, Toplevel, Watchdog},
        InputSource,
    },
    panel::StandIn,
    state::KeyboardFocusTarget,
    ui::kit::{
        time::{Deadline, OverrideBase, Resolution, Tick, WallClockOverride},
        Align, Axis, HitOpts, ScrollArea, TextStyle,
    },
};

mod blur;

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
    /// A card of 300 × 200 with a scroll view ([`LIST`]), a wheel target ([`WHEEL`]), a slider
    /// ([`SLIDER`]) and three widgets whose hover is timed ([`PLAIN`], [`PREVIEW`], [`TIP`]).
    Controls,
    /// Nothing but what the host draws itself (the wallpaper of the compositor's cases).
    Blank,
    /// A wallpaper of two opaque halves, red left and blue right: a known scene for blur to read back.
    Split,
}

/// The halves of [`TestSurface::Split`].
pub(crate) const SPLIT_LEFT: Rgba = Rgba::rgb(0xd0, 0x30, 0x30);
pub(crate) const SPLIT_RIGHT: Rgba = Rgba::rgb(0x30, 0x40, 0xd0);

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

/// The controls' scroll view: 300 × 100 at the top, over 400 of rows ([`list_row`]).
pub(crate) const LIST: WidgetId = widget_id("test/controls/list");
/// A widget that takes the wheel, under the scroll view on the left.
pub(crate) const WHEEL: WidgetId = widget_id("test/controls/wheel");
/// A horizontal slider, under the scroll view on the right.
pub(crate) const SLIDER: WidgetId = widget_id("test/controls/slider");
/// Along the bottom: a widget hovered at once, one whose hover is delayed (300 ms, with a
/// 250 ms grace, a task button's preview) and one with a tooltip.
pub(crate) const PLAIN: WidgetId = widget_id("test/controls/plain");
pub(crate) const PREVIEW: WidgetId = widget_id("test/controls/preview");
pub(crate) const TIP: WidgetId = widget_id("test/controls/tip");

/// Where the controls' widgets are (card-local).
pub(crate) fn controls_rect(widget: WidgetId) -> Rect {
    match widget {
        LIST => rect(0, 0, 300, 100),
        WHEEL => rect(0, 100, 150, 50),
        SLIDER => rect(150, 100, 150, 50),
        PLAIN => rect(0, 150, 100, 50),
        PREVIEW => rect(100, 150, 100, 50),
        TIP => rect(200, 150, 100, 50),
        _ => Rect::default(),
    }
}

/// Row `n` of the controls' scroll view (40 high).
pub(crate) fn list_row(n: usize) -> WidgetId {
    widget_id(&format!("test/controls/row/{n}"))
}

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
    /// The owner's states of the anchors, by key (`open`, `stale`, …).
    pub marks: RefCell<BTreeMap<String, AnchorState>>,
    /// What screen captures must not show of each surface.
    pub veils: RefCell<BTreeMap<ShellId, Veil>>,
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

    /// Puts the anchor `key` in the owner's states `state`.
    pub(crate) fn mark(&self, key: &str, state: AnchorState) {
        self.marks.borrow_mut().insert(key.to_owned(), state);
    }
}

impl ShellSource for TestSource {
    fn size(&self, id: ShellId, _cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        match self.kind(id) {
            TestSurface::Bar | TestSurface::Lock | TestSurface::Blank | TestSurface::Split => Size::default(),
            TestSurface::Popup => (300, 200).into(),
            TestSurface::Menu => (240, 120).into(),
            TestSurface::Submenu => (200, 80).into(),
            TestSurface::Tooltip => (120, 24).into(),
            TestSurface::Controls => (300, 200).into(),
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
                frame.text_stop(FIELD, field);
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
            TestSurface::Blank => {}
            TestSurface::Split => {
                let half = size.w / 2;
                frame.fill((widget_id("test/split"), 0), rect(0, 0, half, size.h), SPLIT_LEFT, [0.0; 4]);
                frame.fill((widget_id("test/split"), 1), rect(half, 0, size.w - half, size.h), SPLIT_RIGHT, [0.0; 4]);
            }
            TestSurface::Lock => frame.fill((widget_id("test/lock"), 0), frame.bounds(), LOCK_CARD, [0.0; 4]),
            TestSurface::Controls => {
                card(&mut frame, "test/controls");
                let viewport = controls_rect(LIST);
                let mut area = ScrollArea {
                    id: LIST,
                    viewport,
                    content_height: 400,
                    offset: 0,
                    axis: Axis::Vertical,
                    content_width: viewport.size.w,
                };
                area.offset = cx.state.scroll_offset(LIST).clamp(0, area.max_offset());
                let offset = area.offset;
                frame.scrolls.push(area);
                frame.clipped(LIST, viewport, |frame| {
                    for n in 0..10 {
                        let row = rect(0, 40 * n as i32 - offset, 300, 40);
                        frame.hit(list_row(n), row, CursorIcon::Default);
                        frame.stop(list_row(n), row);
                    }
                });
                frame.hit(WHEEL, controls_rect(WHEEL), CursorIcon::Default);
                frame.drag(SLIDER, controls_rect(SLIDER), CursorIcon::Pointer, Axis::Horizontal);
                frame.hit(PLAIN, controls_rect(PLAIN), CursorIcon::Default);
                let preview = HitOpts {
                    hover_delay: Duration::from_millis(300),
                    leave_grace: Duration::from_millis(250),
                    tooltip: false,
                };
                frame.hit_with(PREVIEW, controls_rect(PREVIEW), CursorIcon::Default, preview);
                let tip = HitOpts {
                    tooltip: true,
                    ..HitOpts::default()
                };
                frame.hit_with(TIP, controls_rect(TIP), CursorIcon::Help, tip);
            }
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

    /// The bar's buttons are `button:<n>`; the popup is `popup` and its field `popup:field`
    /// (labelled with the text it draws); the menus' rows `menu:item:<n>` and
    /// `submenu:item:<n>`; the tooltip `tooltip`, the lock card `lock`; the controls'
    /// `controls:row:<n>`, `controls:wheel`, `controls:slider`, `controls:tip`. Each in the
    /// states [`TestSource::mark`] gave its key.
    fn anchors(&self, id: ShellId) -> Vec<AnchorSpec> {
        let widgets = |prefix: &str, widgets: &mut dyn Iterator<Item = WidgetId>| -> Vec<AnchorSpec> {
            widgets
                .enumerate()
                .map(|(n, widget)| AnchorSpec::widget(format!("{prefix}:{n}"), widget))
                .collect()
        };
        let anchors = match self.kind(id) {
            TestSurface::Bar => widgets("button", &mut (0..3).map(bar_button)),
            TestSurface::Popup => vec![
                AnchorSpec::surface("popup"),
                AnchorSpec::widget("popup:field", FIELD).label("text"),
            ],
            TestSurface::Menu => widgets("menu:item", &mut (0..3).map(menu_row)),
            TestSurface::Submenu => widgets("submenu:item", &mut (0..2).map(menu_row)),
            TestSurface::Tooltip => vec![AnchorSpec::surface("tooltip")],
            TestSurface::Lock => vec![AnchorSpec::surface("lock")],
            TestSurface::Controls => {
                let mut anchors = widgets("controls:row", &mut (0..10).map(list_row));
                anchors.push(AnchorSpec::widget("controls:wheel", WHEEL));
                anchors.push(AnchorSpec::widget("controls:slider", SLIDER));
                anchors.push(AnchorSpec::widget("controls:tip", TIP));
                anchors
            }
            TestSurface::Blank | TestSurface::Split => Vec::new(),
        };
        let marks = self.marks.borrow();
        anchors
            .into_iter()
            .map(|anchor| match marks.get(&anchor.key) {
                Some(state) => anchor.state(*state),
                None => anchor,
            })
            .collect()
    }
}

/// A [`TestSource`] shared between a test and the panel's stand-in.
#[derive(Clone, Debug, Default)]
pub(crate) struct Shared(pub Rc<TestSource>);

impl ShellSource for Shared {
    fn size(&self, id: ShellId, cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        self.0.size(id, cx)
    }

    fn veil(&self, id: ShellId) -> Veil {
        self.0.veils.borrow().get(&id).cloned().unwrap_or_default()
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

    fn anchors(&self, id: ShellId) -> Vec<AnchorSpec> {
        self.0.anchors(id)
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
            theme: PanelTheme::docked(),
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
fn the_bar_is_along_the_edge_its_position_names() {
    use crate::{
        panel::config::PanelPosition,
        ui::kit::{Prim, Shape},
    };

    let mut fx = Fixture::new();
    let bar = fx.bar();
    // Docked, 46 px thick: (the edge, where the bar is, its line on the side of the windows).
    for (edge, at, line) in [
        (PanelPosition::Bottom, rect(0, 674, 1280, 46), rect(0, 0, 1280, 1)),
        (PanelPosition::Top, rect(0, 0, 1280, 46), rect(0, 45, 1280, 1)),
        (PanelPosition::Left, rect(0, 0, 46, 720), rect(45, 0, 1, 720)),
        (PanelPosition::Right, rect(1234, 0, 46, 720), rect(0, 0, 1, 720)),
    ] {
        fx.theme.bar_edge = edge;
        fx.theme.generation += 1;
        assert!(fx.layout(bar));
        assert_eq!(fx.host.rect(bar), Some(at), "{edge:?}");
        let frame = fx.host.frame(bar).unwrap();
        assert_eq!(frame.size, at.size, "{edge:?}");
        assert_eq!(frame.prims[0].rect(), rect(0, 0, at.size.w, at.size.h), "{edge:?}");
        assert_eq!((frame.prims[1].key(), frame.prims[1].rect()), ((STRIP, 1), line), "{edge:?}");
        // A popup keeps off the strip wherever it is.
        let popup = fx.open(TestSurface::Popup, SurfaceSpec::new(Band::Popup, OUT, Place::Centred));
        assert!(fx.layout(popup));
        let card = fx.host.rect(popup).unwrap();
        assert!(card.intersection(at).is_none_or(|common| common.size.is_empty()), "{edge:?}: {card:?}");
        fx.host.close(popup);
    }

    // Floating: the card keeps 8 px from its edge and both ends, and has a rim, not a line.
    fx.theme.bar_floating = true;
    fx.theme.bar_margin = 8;
    fx.theme.bar_radius = 14;
    for (edge, at) in [
        (PanelPosition::Bottom, rect(8, 666, 1264, 46)),
        (PanelPosition::Top, rect(8, 8, 1264, 46)),
        (PanelPosition::Left, rect(8, 8, 46, 704)),
        (PanelPosition::Right, rect(1226, 8, 46, 704)),
    ] {
        fx.theme.bar_edge = edge;
        fx.theme.generation += 1;
        assert!(fx.layout(bar));
        assert_eq!(fx.host.rect(bar), Some(at), "{edge:?}");
        let (bar_colour, border) = (fx.theme.bar, fx.theme.border);
        let frame = fx.host.frame(bar).unwrap();
        let bounds = rect(0, 0, at.size.w, at.size.h);
        // One fill of the bar's colour over the whole card, then the rim as one stroke over the
        // same box: no fill of the border's colour under the card or around it (the pale seam
        // and the uneven ring of two nested fills at a fractional scale).
        assert!(
            matches!(&frame.prims[0], Prim::Fill { key, rect, color, radii, .. }
                if *key == (STRIP, 0) && *rect == bounds && *color == bar_colour && *radii == [14.0; 4]),
            "{edge:?}: {:?}",
            frame.prims[0]
        );
        assert!(
            matches!(&frame.prims[1], Prim::Shape { key, rect, shape: Shape::Stroke { radii, width, .. }, .. }
                if *key == (STRIP, 1) && *rect == bounds && *radii == [14.0; 4]
                    // One physical pixel at the fixture's scale of 1.5.
                    && (*width * 1.5 - 1.0).abs() < 1e-3),
            "{edge:?}: {:?}",
            frame.prims[1]
        );
        assert!(
            !frame
                .prims
                .iter()
                .any(|prim| matches!(prim, Prim::Fill { color, .. } if *color == border)),
            "{edge:?}"
        );
        let spec = fx.host.spec(bar).unwrap();
        assert_eq!(spec.corner_radii, [14.0; 4], "{edge:?}");
        assert!(spec.shadow.is_some(), "{edge:?}");
    }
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

/// `config` with the panel on (or off) and its bar docked, so the tests that count the strip's
/// pixels need not know the gap.
fn panel(on: bool, config: &Config) -> Config {
    let mut config = config.clone();
    config.general.panel = on;
    config.panel.floating = false;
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
    apply(&mut harness, &Config::without_panel(), &panel(true, &Config::without_panel()));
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
    let on = panel(true, &Config::without_panel());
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
    apply(&mut harness, &on, &Config::without_panel());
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
    apply(&mut harness, &Config::without_panel(), &panel(true, &Config::without_panel()));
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

/// What a source veils ([`Veil`]: a notification or a preview of a window marked "no screen
/// cast") is opaque black in a capture's list, in front of the surface's own elements and exactly
/// where the card or the widget is; the display's list has nothing of it.
#[test]
fn a_capture_paints_what_the_source_veils_black_and_the_display_does_not() {
    use crate::backend::render_elements::SkarnRenderElement;

    let Some((mut harness, output, source)) = rendering() else {
        return;
    };
    pump_until(&mut harness, "a frame with the panel", |state| frames(state) > 0);
    let now: Duration = harness.state.clock.now().into();
    let card = harness
        .state
        .panel
        .host
        .open(SurfaceSpec::new(Band::Toast, HEADLESS, Place::Fixed((100, 50).into())), now);
    source.set(card, TestSurface::Controls);
    // The list as a capture or as the display builds it: each element's rectangle, and whether
    // it is a solid fill, front to back.
    let list = |harness: &mut Harness, capture: bool| -> Vec<((i32, i32, i32, i32), bool)> {
        let scale = smithay::utils::Scale::from(1.0);
        let sdr = crate::color::OutputColorState::SDR;
        let id = output.user_data().get::<OutputId>().copied().unwrap();
        let state = &mut harness.state;
        let now: Duration = state.clock.now().into();
        let device = state.backend.devices.get_mut(&id.node).unwrap();
        let mut shell = state.panel.scene(now, capture);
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
        elements
            .iter()
            .map(|element| {
                let rect = element.geometry(scale);
                (
                    (rect.loc.x, rect.loc.y, rect.size.w, rect.size.h),
                    matches!(element, SkarnRenderElement::Solid(_)),
                )
            })
            .collect()
    };
    let whole = (100, 50, 300, 200);
    let plain = controls_rect(PLAIN);
    let widget = (100 + plain.loc.x, 50 + plain.loc.y, plain.size.w, plain.size.h);

    // Nothing veiled: a capture's list is the display's.
    let shown = list(&mut harness, false);
    let captured = list(&mut harness, true);
    assert_eq!(captured, shown);

    // The whole card: one solid rectangle more, the card's, in front of everything of it.
    source.veils.borrow_mut().insert(card, Veil::All);
    let veiled = list(&mut harness, true);
    assert_eq!(veiled.len(), captured.len() + 1);
    assert_eq!(veiled[0], (whole, true));
    assert_eq!(veiled[1..], captured[..], "the surface's own elements are behind it, unchanged");
    assert_eq!(list(&mut harness, false), shown, "the display shows the card");

    // One widget, where the frame draws it; a widget the frame does not draw veils nothing.
    let nowhere = widget_id("test/controls/nowhere");
    source.veils.borrow_mut().insert(card, Veil::Widgets(vec![PLAIN, nowhere]));
    let veiled = list(&mut harness, true);
    assert_eq!(veiled.len(), captured.len() + 1);
    assert_eq!(veiled[0], (widget, true));
    assert_eq!(veiled[1..], captured[..]);

    // Lifted: the capture shows it again.
    source.veils.borrow_mut().clear();
    assert_eq!(list(&mut harness, true), captured);
    assert_eq!(list(&mut harness, false), shown);
}

/*
 * Input on the host alone (KIT.8)
 */

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

/// Where the centre of `r` is, from a card at `origin`.
fn centre_of(origin: (i32, i32), r: Rect) -> (f64, f64) {
    (
        f64::from(origin.0 + r.loc.x) + f64::from(r.size.w) / 2.0,
        f64::from(origin.1 + r.loc.y) + f64::from(r.size.h) / 2.0,
    )
}

/// A key as xkb reads it with nothing held: `text` is what it types.
fn ui_key(keycode: u32, sym: smithay::input::keyboard::Keysym, text: Option<char>) -> UiKey {
    UiKey {
        keycode: smithay::input::keyboard::Keycode::new(keycode),
        modified: sym,
        raw_latin: Some(sym),
        mods: Default::default(),
        text,
    }
}

impl Fixture {
    /// A controls card at `at` (output-local) in the popup band, laid out.
    fn controls(&mut self, at: (i32, i32)) -> ShellId {
        let spec = SurfaceSpec::new(Band::Popup, OUT, Place::Fixed(at.into()));
        let id = self.open(TestSurface::Controls, spec);
        assert!(self.layout(id));
        assert_eq!(self.host.rect(id), Some(rect(at.0, at.1, 300, 200)));
        id
    }

    fn hit(&self, band: Band, at: (f64, f64)) -> Option<ShellHit> {
        self.host.hit(band, OUT, at.into())
    }

    /// The pointer goes over the controls' `widget` at `now`.
    fn over(&mut self, card: (i32, i32), widget: WidgetId, now: Duration) {
        let hit = self.hit(Band::Popup, centre_of(card, controls_rect(widget))).unwrap();
        assert_eq!(hit.widget, Some(widget));
        self.host.pointer_moved(Some(&hit), now);
    }
}

#[test]
fn the_pointer_hits_the_front_surface_of_a_band_and_its_widget() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    let hit = fx.hit(Band::Bar, (4.0 + 44.0 + 10.0, 674.0 + 10.0)).expect("the bar");
    assert_eq!(
        hit,
        ShellHit {
            id: bar,
            band: Band::Bar,
            output: OUT.into(),
            local: (58.0, 10.0).into(),
            widget: Some(bar_button(1)),
            cursor: CursorIcon::Pointer,
        }
    );
    // Between the buttons it is the bar all the same; above it, nothing of the bar band.
    assert_eq!(
        fx.hit(Band::Bar, (1000.0, 700.0)).map(|hit| (hit.id, hit.widget)),
        Some((bar, None))
    );
    assert!(fx.hit(Band::Bar, (1000.0, 600.0)).is_none());
    assert!(fx.hit(Band::Popup, (1000.0, 700.0)).is_none());

    // The popup opened last is in front; a tooltip takes no pointer.
    let back = fx.controls((100, 100));
    let front = fx.controls((150, 100));
    let at = (200.0, 150.0);
    assert_eq!(fx.hit(Band::Popup, at).map(|hit| hit.id), Some(front));
    assert_eq!(fx.hit(Band::Popup, (120.0, 150.0)).map(|hit| hit.id), Some(back));
    let tooltip = fx.child(TestSurface::Tooltip, front, false);
    assert!(fx.layout(tooltip));
    let over_tooltip = fx.host.rect(tooltip).unwrap().loc.to_f64() + Point::from((2.0, 2.0));
    assert_ne!(
        fx.hit(Band::Popup, (over_tooltip.x, over_tooltip.y)).map(|hit| hit.id),
        Some(tooltip)
    );

    // Over a fullscreen window the bar is not there, the popups are.
    let fullscreen = OutputView {
        fullscreen: true,
        ..OutputView::default()
    };
    fx.host.set_output(OUT, (1280, 720).into(), 1.5, fullscreen);
    assert!(fx.hit(Band::Bar, (1000.0, 700.0)).is_none());
    assert_eq!(fx.hit(Band::Popup, at).map(|hit| hit.id), Some(front));
}

#[test]
fn a_click_is_a_release_over_the_pressed_widget_and_a_second_one_is_double() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    let button = |n: usize| centre_of((0, 674), bar_button_rect(n));
    let click = |fx: &mut Fixture, code: u32, down: (f64, f64), up: (f64, f64), now: Duration| {
        let hit = fx.hit(Band::Bar, down).unwrap();
        fx.host.press(&hit, code, true);
        let swallowed = fx.host.release(code, up.into(), now);
        assert!(swallowed);
        fx.host.take_events()
    };
    let left = |double| ShellActivation::Click {
        button: MouseButton::Left,
        double,
    };
    assert_eq!(
        click(&mut fx, BTN_LEFT, button(0), button(0), ms(0)),
        [(bar, bar_button(0), left(false))]
    );
    assert_eq!(fx.host.state(bar).unwrap().pressed, None);
    // Within 400 ms: a double click, and the next one starts again.
    assert_eq!(
        click(&mut fx, BTN_LEFT, button(0), button(0), ms(300)),
        [(bar, bar_button(0), left(true))]
    );
    assert_eq!(
        click(&mut fx, BTN_LEFT, button(0), button(0), ms(400)),
        [(bar, bar_button(0), left(false))]
    );
    // Right clicks activate on release too.
    assert_eq!(
        click(&mut fx, BTN_RIGHT, button(1), button(1), ms(2000)),
        [(
            bar,
            bar_button(1),
            ShellActivation::Click {
                button: MouseButton::Right,
                double: false
            }
        )]
    );
    // Released elsewhere: nothing.
    assert!(click(&mut fx, BTN_LEFT, button(1), button(2), ms(4000)).is_empty());
    // A press is focused only on a widget that is a focus stop, and pressed while held.
    let hit = fx.hit(Band::Bar, button(2)).unwrap();
    fx.host.press(&hit, BTN_LEFT, true);
    assert_eq!(fx.host.state(bar).unwrap().pressed, Some(bar_button(2)));
    assert!(
        !fx.host.release(BTN_RIGHT, button(2).into(), ms(5000)),
        "another button"
    );
    assert!(fx.host.release(BTN_LEFT, button(2).into(), ms(5000)));
}

#[test]
fn a_drag_follows_the_pointer_anywhere_and_ends_on_release_or_close() {
    let mut fx = Fixture::new();
    let card = (100, 100);
    let controls = fx.controls(card);
    let slider = controls_rect(SLIDER);
    let hit = fx
        .hit(Band::Popup, (100.0 + 150.0 + 30.0, 100.0 + 100.0 + 20.0))
        .unwrap();
    assert_eq!(hit.widget, Some(SLIDER));
    fx.host.press(&hit, BTN_LEFT, true);
    assert!(fx.host.dragging());
    assert_eq!(fx.host.pressed_output().as_deref(), Some(OUT));
    // Far off the card, and back over it: clamped to the slider.
    fx.host.drag_moved((1000.0, 50.0).into());
    fx.host.drag_moved((0.0, 0.0).into());
    fx.host.drag_moved((100.0 + 150.0 + 75.5, 100.0 + 100.0 + 10.0).into());
    assert!(fx.host.release(BTN_LEFT, (0.0, 0.0).into(), ms(10)));
    assert!(!fx.host.dragging());
    let moves = [
        ShellActivation::DragStart { x: 30.0, y: 20.0 },
        ShellActivation::DragMove {
            x: f64::from(slider.size.w),
            y: 0.0,
        },
        ShellActivation::DragMove { x: 0.0, y: 0.0 },
        ShellActivation::DragMove { x: 75.5, y: 10.0 },
        ShellActivation::DragEnd,
    ];
    assert_eq!(
        fx.host.take_events(),
        moves.map(|event| (controls, SLIDER, event)).to_vec()
    );
    // Its surface closing ends it too.
    let hit = fx
        .hit(Band::Popup, (100.0 + 150.0 + 30.0, 100.0 + 100.0 + 20.0))
        .unwrap();
    fx.host.press(&hit, BTN_LEFT, true);
    fx.host.take_events();
    fx.host.close(controls);
    assert!(!fx.host.dragging());
    assert_eq!(fx.host.take_events(), [(controls, SLIDER, ShellActivation::DragEnd)]);
    // Its release clicks nothing (the seat's list keeps it from the client).
    assert!(!fx.host.release(BTN_LEFT, (0.0, 0.0).into(), ms(20)));
    assert!(fx.host.take_events().is_empty());
}

#[test]
fn the_wheel_scrolls_the_view_of_its_axis_or_is_the_widgets() {
    let mut fx = Fixture::new();
    let card = (100, 100);
    let controls = fx.controls(card);
    let list = fx.hit(Band::Popup, (250.0, 150.0)).unwrap();
    assert_eq!(list.widget, Some(list_row(1)));
    // A notch is 48 px.
    fx.host.axis(&list, (0.0, 15.0), Some((0, 120)));
    assert_eq!(fx.host.state(controls).unwrap().scroll_offset(LIST), 48);
    assert!(fx.layout(controls));
    // A touchpad's amounts as they are, up to the end of the content.
    fx.host.axis(&list, (0.0, 1000.0), None);
    assert_eq!(fx.host.state(controls).unwrap().scroll_offset(LIST), 300);
    assert!(fx.layout(controls));
    fx.host.axis(&list, (0.0, 10.0), None);
    assert!(fx.host.take_events().is_empty(), "a view at its end keeps the wheel");
    // Horizontally there is no view there: the row under the pointer hears it.
    let list = fx.hit(Band::Popup, (250.0, 150.0)).unwrap();
    fx.host.axis(&list, (10.0, 0.0), None);
    assert_eq!(
        fx.host.take_events(),
        [(
            controls,
            list.widget.unwrap(),
            ShellActivation::Wheel {
                dx: 10.0,
                dy: 0.0,
                v120: None
            }
        )]
    );
    // Off every scroll view the widget hears it, with the wheel's steps.
    let wheel = fx.hit(Band::Popup, centre_of(card, controls_rect(WHEEL))).unwrap();
    fx.host.axis(&wheel, (0.0, -15.0), Some((0, -120)));
    assert_eq!(
        fx.host.take_events(),
        [(
            controls,
            WHEEL,
            ShellActivation::Wheel {
                dx: 0.0,
                dy: -15.0,
                v120: Some(-120)
            }
        )]
    );
}

#[test]
fn hovering_is_timed_on_a_made_up_clock() {
    let mut fx = Fixture::new();
    let card = (100, 100);
    let controls = fx.controls(card);
    let events = |fx: &mut Fixture| -> Vec<(WidgetId, ShellActivation)> {
        fx.host
            .take_events()
            .into_iter()
            .map(|(id, widget, event)| {
                assert_eq!(id, controls);
                (widget, event)
            })
            .collect()
    };
    use ShellActivation::{HoverEnter, HoverLeave};

    // Told at once by default.
    fx.over(card, PLAIN, ms(0));
    assert_eq!(events(&mut fx), [(PLAIN, HoverEnter)]);
    assert_eq!(fx.host.state(controls).unwrap().hover, Some(PLAIN));
    // The preview's hover waits 300 ms.
    fx.over(card, PREVIEW, ms(10));
    assert_eq!(events(&mut fx), [(PLAIN, HoverLeave)]);
    assert_eq!(fx.host.hover_deadline(), Some(ms(310)));
    fx.host.hover_tick(ms(309));
    assert!(events(&mut fx).is_empty());
    fx.host.hover_tick(ms(310));
    assert_eq!(events(&mut fx), [(PREVIEW, HoverEnter)]);
    // Left for less than its 250 ms grace, it never hears of it.
    fx.over(card, PLAIN, ms(400));
    assert_eq!(events(&mut fx), [(PLAIN, HoverEnter)]);
    assert_eq!(fx.host.hover_deadline(), Some(ms(650)));
    fx.over(card, PREVIEW, ms(500));
    assert_eq!(events(&mut fx), [(PLAIN, HoverLeave)]);
    fx.host.hover_tick(ms(800));
    assert!(events(&mut fx).is_empty());
    assert_eq!(fx.host.hover_deadline(), None);
    // Left for longer, it does, once the grace is over.
    fx.over(card, TIP, ms(600));
    assert_eq!(events(&mut fx), [(TIP, HoverEnter)]);
    fx.host.hover_tick(ms(849));
    assert!(events(&mut fx).is_empty());
    fx.host.hover_tick(ms(850));
    assert_eq!(events(&mut fx), [(PREVIEW, HoverLeave)]);
    // The tooltip is due after the pointer rested for 500 ms.
    assert_eq!(fx.host.hover_deadline(), Some(ms(1100)));
    fx.host.hover_tick(ms(1099));
    assert_eq!(fx.host.tooltip(), None);
    fx.host.hover_tick(ms(1100));
    assert_eq!(fx.host.tooltip(), Some((controls, TIP)));
    assert_eq!(fx.host.hover_deadline(), None);
    // A press hides it, and it stays hidden while the pointer stays.
    let hit = fx.hit(Band::Popup, centre_of(card, controls_rect(TIP))).unwrap();
    fx.host.press(&hit, BTN_LEFT, true);
    assert_eq!(fx.host.tooltip(), None);
    fx.host.hover_tick(ms(3000));
    assert_eq!(fx.host.tooltip(), None);
    // Off the surface: its hover is gone.
    fx.host.pointer_moved(None, ms(3100));
    assert_eq!(events(&mut fx), [(TIP, HoverLeave)]);
    assert_eq!(fx.host.state(controls).unwrap().hover, None);
}

#[test]
fn keys_navigate_activate_or_go_to_the_owner() {
    use smithay::input::keyboard::Keysym;
    let mut fx = Fixture::new();
    let bar = fx.bar();
    let popup = fx.popup_above(bar, 0);
    assert!(fx.layout(popup));
    // Tab focuses the field, which takes text: letters, Backspace and the keys along the text
    // are the owner's (those two repeat), Enter activates it.
    assert!(!fx.host.key(popup, &ui_key(23, Keysym::Tab, None)));
    assert_eq!(fx.host.state(popup).unwrap().focused, Some(FIELD));
    assert!(fx.layout(popup));
    assert_eq!(fx.host.shell_keys(Some(popup)), crate::input::ShellKeys::Text);
    let a = ui_key(38, Keysym::a, Some('a'));
    assert!(!fx.host.key(popup, &a));
    assert!(fx.host.key(popup, &ui_key(22, Keysym::BackSpace, None)));
    assert!(fx.host.key(popup, &ui_key(113, Keysym::Left, None)));
    let space = ui_key(65, Keysym::space, Some(' '));
    fx.host.key(popup, &space);
    let escape = ui_key(9, Keysym::Escape, None);
    fx.host.key(popup, &escape);
    let keys: Vec<Keysym> = fx.host.take_keys().iter().map(|(_, key)| key.modified).collect();
    assert_eq!(
        keys,
        [
            Keysym::a,
            Keysym::BackSpace,
            Keysym::Left,
            Keysym::space,
            Keysym::Escape
        ]
    );
    fx.host.key(popup, &ui_key(36, Keysym::Return, None));
    assert_eq!(
        fx.host.take_events(),
        [(popup, FIELD, ShellActivation::Key(Activation::Enter))]
    );

    // A menu: the arrows move (and repeat), Space activates, a chord is the owner's.
    let menu = fx.popup_above(bar, 2);
    fx.source.set(menu, TestSurface::Menu);
    assert!(fx.layout(menu));
    assert_eq!(fx.host.shell_keys(Some(menu)), crate::input::ShellKeys::Nav);
    assert!(fx.host.key(menu, &ui_key(116, Keysym::Down, None)));
    assert!(fx.layout(menu));
    assert!(fx.host.key(menu, &ui_key(116, Keysym::Down, None)));
    assert_eq!(fx.host.state(menu).unwrap().focused, Some(menu_row(1)));
    assert!(fx.host.state(menu).unwrap().focus_visible);
    fx.host.key(menu, &space);
    assert_eq!(
        fx.host.take_events(),
        [(menu, menu_row(1), ShellActivation::Key(Activation::Space))]
    );
    let ctrl_tab = UiKey {
        mods: smithay::input::keyboard::ModifiersState {
            ctrl: true,
            ..Default::default()
        },
        ..ui_key(23, Keysym::Tab, None)
    };
    fx.host.key(menu, &ctrl_tab);
    assert_eq!(fx.host.take_keys(), [(menu, ctrl_tab)]);
    assert_eq!(fx.host.shell_keys(None), crate::input::ShellKeys::None);
}

/*
 * Input on the whole compositor (KIT.8, A26)
 */

const KEY_ESCAPE: u32 = 9;
const KEY_A: u32 = 38;
const KEY_Q: u32 = 24;
const KEY_SPACE: u32 = 65;
const KEY_SHIFT_L: u32 = 50;
const KEY_SUPER_L: u32 = 133;

/// A click with the left button at `at` (global), as a person makes it.
fn click(harness: &mut Harness, at: Point<f64, Logical>) {
    use smithay::backend::input::ButtonState;
    harness.state.pointer_motion_to(at, 0, InputSource::Physical);
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Pressed, 0, InputSource::Physical);
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Released, 0, InputSource::Physical);
}

/// The key `keycode` goes down and up.
fn tap(harness: &mut Harness, keycode: u32) {
    use smithay::backend::input::KeyState;
    harness.key(keycode, KeyState::Pressed, InputSource::Physical, true);
    harness.key(keycode, KeyState::Released, InputSource::Physical, true);
}

/// The centre of the bar's button `n` (global).
fn bar_button_at(n: usize) -> Point<f64, Logical> {
    centre_of((0, 674), bar_button_rect(n)).into()
}

/// A window of a client, mapped and focused, with its centre and a place for a popup away from
/// it (a 300 × 200 card there covers no part of the window).
fn client_window(harness: &mut Harness) -> (App, Toplevel, Window, Point<f64, Logical>, (i32, i32)) {
    let mut app = harness.connect();
    let toplevel = app.window(harness, 300, 200);
    let window = harness
        .state
        .space
        .elements()
        .last()
        .cloned()
        .expect("the window is mapped");
    let geometry = harness.state.space.element_geometry(&window).unwrap();
    let centre = Point::from((
        f64::from(geometry.loc.x + geometry.size.w / 2),
        f64::from(geometry.loc.y + geometry.size.h / 2),
    ));
    let away = if geometry.loc.x >= 320 { (8, 8) } else { (960, 8) };
    let card = rect(away.0, away.1, 300, 200);
    assert!(!card.overlaps(geometry), "{geometry:?}");
    app.sync(harness);
    app.events();
    (app, toplevel, window, centre, away)
}

/// Opens a surface of `kind` at `at` in the popup band, taking the keyboard as `keyboard` says,
/// and lets the event loop turn.
fn open_popup(
    harness: &mut Harness,
    source: &TestSource,
    kind: TestSurface,
    at: (i32, i32),
    keyboard: KeyboardMode,
) -> ShellId {
    let now: Duration = harness.state.clock.now().into();
    let spec = SurfaceSpec {
        keyboard,
        ..SurfaceSpec::new(Band::Popup, OUT, Place::Fixed(at.into()))
    };
    let id = harness.state.panel.host.open(spec, now);
    source.set(id, kind);
    harness.dispatch();
    id
}

fn keyboard_focus(harness: &Harness) -> Option<KeyboardFocusTarget> {
    harness.state.keyboard_focus()
}

fn shell_focused(harness: &Harness, id: ShellId) -> bool {
    matches!(keyboard_focus(harness), Some(KeyboardFocusTarget::Shell(focus)) if focus.id == id)
}

fn window_focused(harness: &Harness, window: &Window) -> bool {
    keyboard_focus(harness).is_some_and(|focus| focus.same_window(window))
}

/// The events of `app` since the last call that start with `prefix`.
fn client_events(app: &mut App, harness: &mut Harness, prefix: &str) -> Vec<String> {
    app.sync(harness);
    app.events()
        .into_iter()
        .filter(|event| event.starts_with(prefix))
        .collect()
}

/// The keysyms of the keys the panel queued for its owners since the last call.
fn panel_keys(harness: &mut Harness) -> Vec<(ShellId, u32)> {
    harness
        .state
        .panel
        .host
        .take_keys()
        .into_iter()
        .map(|(id, key)| (id, key.keycode.raw()))
        .collect()
}

#[test]
fn a_click_on_the_bar_reaches_no_client_and_moves_no_focus() {
    let Some((mut harness, _source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a click on the bar");
    let (mut first, _toplevel, lower, _, _) = client_window(&mut harness);
    let (mut app, _toplevel, window, _, _) = client_window(&mut harness);
    assert!(window_focused(&harness, &window));
    let stack: Vec<Window> = harness.state.space.elements().cloned().collect();
    let bar = harness.state.panel.host.bar(OUT).unwrap();
    harness.state.panel.host.take_events();

    click(&mut harness, bar_button_at(1));
    let clicks: Vec<_> = harness
        .state
        .panel
        .host
        .take_events()
        .into_iter()
        .filter(|(_, _, event)| !matches!(event, ShellActivation::HoverEnter | ShellActivation::HoverLeave))
        .collect();
    assert_eq!(
        clicks,
        [(
            bar,
            bar_button(1),
            ShellActivation::Click {
                button: MouseButton::Left,
                double: false
            }
        )]
    );
    assert!(client_events(&mut app, &mut harness, "pointer.button").is_empty());
    assert!(client_events(&mut first, &mut harness, "pointer.button").is_empty());
    assert!(window_focused(&harness, &window), "the focus stays");
    assert!(!window_focused(&harness, &lower));
    let after: Vec<Window> = harness.state.space.elements().cloned().collect();
    assert_eq!(after, stack, "nothing was raised");
    assert!(harness.state.suppressed_keys.is_empty());
}

#[test]
fn a_click_outside_a_popup_closes_it_and_only_the_next_one_reaches_the_client() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a click outside a popup");
    let (mut app, _toplevel, _window, centre, away) = client_window(&mut harness);
    let popup = open_popup(&mut harness, &source, TestSurface::Popup, away, KeyboardMode::None);
    harness.state.panel.host.dismissed();

    click(&mut harness, centre);
    assert_eq!(harness.state.panel.host.dismissed(), [popup]);
    assert!(harness.state.panel.host.spec(popup).is_none());
    assert!(
        client_events(&mut app, &mut harness, "pointer.button").is_empty(),
        "neither the press nor the release"
    );
    click(&mut harness, centre);
    assert_eq!(
        client_events(&mut app, &mut harness, "pointer.button"),
        [
            format!("pointer.button {BTN_LEFT} pressed"),
            format!("pointer.button {BTN_LEFT} released")
        ]
    );
}

#[test]
fn a_click_on_the_bar_with_a_popup_open_reaches_the_bar() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a click on the bar under a popup");
    let popup = open_popup(&mut harness, &source, TestSurface::Popup, (8, 8), KeyboardMode::None);
    let bar = harness.state.panel.host.bar(OUT).unwrap();
    harness.state.panel.host.take_events();
    click(&mut harness, bar_button_at(2));
    // The bar's owner switches popups: the host closed nothing.
    assert!(harness.state.panel.host.spec(popup).is_some());
    assert!(harness.state.panel.host.dismissed().is_empty());
    let events = harness.state.panel.host.take_events();
    assert!(events.iter().any(|(id, widget, event)| *id == bar
        && *widget == bar_button(2)
        && matches!(event, ShellActivation::Click { .. })));
    // A click on the popup itself is the popup's.
    let field = centre_of((8, 8), rect(12, 12, 276, 32)).into();
    click(&mut harness, field);
    assert!(harness.state.panel.host.spec(popup).is_some());
    let events = harness.state.panel.host.take_events();
    assert!(events.iter().any(|(id, widget, _)| *id == popup && *widget == FIELD));
}

#[test]
fn an_on_open_popup_takes_the_keyboard_and_gives_it_back_when_it_closes() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a popup taking the keyboard");
    let (mut app, toplevel, window, _, away) = client_window(&mut harness);
    let surface = toplevel.surface.id().protocol_id();
    let popup = open_popup(&mut harness, &source, TestSurface::Popup, away, KeyboardMode::OnOpen);
    assert!(shell_focused(&harness, popup));
    assert_eq!(
        client_events(&mut app, &mut harness, "keyboard.leave"),
        [format!("keyboard.leave {surface}")]
    );

    // Typed keys land in the field; the client gets none.
    tap(&mut harness, KEY_A);
    assert_eq!(panel_keys(&mut harness), [(popup, KEY_A)]);
    assert!(client_events(&mut app, &mut harness, "keyboard.key").is_empty());

    // Esc is the owner's, which closes the popup, with Shift held: the window gets the keyboard
    // back, and with it the modifiers held.
    use smithay::backend::input::KeyState;
    harness.key(KEY_SHIFT_L, KeyState::Pressed, InputSource::Physical, true);
    tap(&mut harness, KEY_ESCAPE);
    assert_eq!(panel_keys(&mut harness), [(popup, KEY_ESCAPE)]);
    harness.state.panel.host.close(popup);
    harness.dispatch();
    assert!(window_focused(&harness, &window));
    let events = client_events(&mut app, &mut harness, "keyboard.");
    assert_eq!(events[0], format!("keyboard.enter {surface}"));
    assert!(
        events.contains(&"keyboard.modifiers 1".to_owned()),
        "Shift is held: {events:?}"
    );
    harness.key(KEY_SHIFT_L, KeyState::Released, InputSource::Physical, true);
    assert_eq!(
        client_events(&mut app, &mut harness, "keyboard.key"),
        [format!("keyboard.key {} released", KEY_SHIFT_L - 8)]
    );
}

/// NB.0's spike (05 §6, risk 3): a popup nobody clicked, opened by the panel itself (a Bluetooth
/// pairing request, a Wi-Fi password prompt) with `KeyboardMode::OnClick`, leaves the keyboard
/// with the window that has it, so keys typed meanwhile still reach that window; the popup takes
/// the keyboard only once it is clicked, and gives it back when it closes.
#[test]
fn an_on_click_popup_opened_by_the_panel_leaves_the_keyboard_alone_until_it_is_clicked() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a popup opened without the keyboard");
    let (mut app, _toplevel, window, _, away) = client_window(&mut harness);
    let popup = open_popup(&mut harness, &source, TestSurface::Popup, away, KeyboardMode::OnClick);
    assert!(window_focused(&harness, &window), "opening it took nothing");
    assert!(!shell_focused(&harness, popup));
    assert!(client_events(&mut app, &mut harness, "keyboard.leave").is_empty());

    // Typing goes to the window, not to the popup.
    tap(&mut harness, KEY_A);
    assert!(panel_keys(&mut harness).is_empty());
    assert_eq!(
        client_events(&mut app, &mut harness, "keyboard.key"),
        [format!("keyboard.key {} pressed", KEY_A - 8), format!("keyboard.key {} released", KEY_A - 8)]
    );

    // A click on it takes the keyboard; closing it gives it back.
    let field = centre_of(away, rect(12, 12, 276, 32)).into();
    click(&mut harness, field);
    assert!(shell_focused(&harness, popup));
    harness.state.panel.host.close(popup);
    harness.dispatch();
    assert!(window_focused(&harness, &window));
}

#[test]
fn binds_fire_over_a_popup_and_a_letter_goes_to_its_field() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("binds over a popup");
    let quit = crate::config::Action::EmitEvent {
        name: "test.quit".into(),
        data: Default::default(),
    };
    harness
        .state
        .binds
        .push(crate::config::parse_keybind("q", quit).unwrap());
    let popup = open_popup(&mut harness, &source, TestSurface::Popup, (8, 8), KeyboardMode::OnOpen);
    assert!(shell_focused(&harness, popup));
    // No text field focused: the bound letter is the bind's.
    tap(&mut harness, KEY_Q);
    assert!(panel_keys(&mut harness).is_empty());
    // The field focused: it types there.
    harness.state.panel.host.state_mut(popup).unwrap().focused = Some(FIELD);
    tap(&mut harness, KEY_Q);
    assert_eq!(panel_keys(&mut harness), [(popup, KEY_Q)]);
    // Super+Shift+E (exit) still fires.
    harness.super_shift_e(InputSource::Physical, true);
    assert!(!harness.state.running, "the exit bind fired");
    assert!(harness.state.suppressed_keys.is_empty());
}

#[test]
fn a_drag_captures_the_pointer_and_no_client_sees_its_motion() {
    use smithay::backend::input::ButtonState;
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a drag");
    let (mut app, toplevel, _window, centre, away) = client_window(&mut harness);
    let surface = toplevel.surface.id().protocol_id();
    let controls = open_popup(&mut harness, &source, TestSurface::Controls, away, KeyboardMode::None);
    let slider = centre_of(away, controls_rect(SLIDER));
    harness.state.pointer_motion_to(slider.into(), 0, InputSource::Physical);
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Pressed, 0, InputSource::Physical);
    assert!(harness.state.panel.host.dragging());
    // Over the client's window: it is not entered, the slider hears where the pointer is.
    harness.state.pointer_motion_to(centre, 0, InputSource::Physical);
    harness
        .state
        .pointer_motion_to(centre + Point::from((5.0, 5.0)), 0, InputSource::Physical);
    assert!(client_events(&mut app, &mut harness, "pointer.").is_empty());
    harness
        .state
        .pointer_button(BTN_LEFT, ButtonState::Released, 0, InputSource::Physical);
    let events: Vec<ShellActivation> = harness
        .state
        .panel
        .host
        .take_events()
        .into_iter()
        .filter(|(id, widget, _)| *id == controls && *widget == SLIDER)
        .map(|(_, _, event)| event)
        .filter(|event| !matches!(event, ShellActivation::HoverEnter | ShellActivation::HoverLeave))
        .collect();
    assert!(matches!(events.first(), Some(ShellActivation::DragStart { .. })));
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, ShellActivation::DragMove { .. }))
            .count(),
        2
    );
    assert_eq!(events.last(), Some(&ShellActivation::DragEnd));
    // Released: the client under the pointer has it again.
    let entered = client_events(&mut app, &mut harness, "pointer.enter");
    assert!(
        entered.len() == 1 && entered[0].starts_with(&format!("pointer.enter {surface} ")),
        "{entered:?}"
    );
    assert!(
        harness.state.panel.host.spec(controls).is_some(),
        "the drag closed nothing"
    );
}

#[test]
fn the_wheel_over_a_panel_surface_scrolls_it_and_reaches_no_client() {
    use smithay::backend::input::{Axis, AxisSource};
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("the wheel");
    let (mut app, _toplevel, _window, centre, away) = client_window(&mut harness);
    let controls = open_popup(&mut harness, &source, TestSurface::Controls, away, KeyboardMode::None);
    let notch = || {
        smithay::input::pointer::AxisFrame::new(smithay::backend::input::InputTime::from_millis(0))
            .source(AxisSource::Wheel)
            .value(Axis::Vertical, 15.0)
            .v120(Axis::Vertical, 120)
    };
    let list = centre_of(away, controls_rect(LIST));
    harness.state.pointer_motion_to(list.into(), 0, InputSource::Physical);
    harness.state.pointer_axis(notch(), InputSource::Physical);
    assert_eq!(
        harness.state.panel.host.state(controls).unwrap().scroll_offset(LIST),
        48
    );
    let wheel = centre_of(away, controls_rect(WHEEL));
    harness.state.pointer_motion_to(wheel.into(), 0, InputSource::Physical);
    harness.state.pointer_axis(notch(), InputSource::Physical);
    let events = harness.state.panel.host.take_events();
    let wheel = ShellActivation::Wheel {
        dx: 0.0,
        dy: 15.0,
        v120: Some(120),
    };
    assert!(events.contains(&(controls, WHEEL, wheel)));
    assert!(client_events(&mut app, &mut harness, "pointer.axis").is_empty());
    // Over the window, the window scrolls (the popup stays: a scroll is no click).
    harness.state.pointer_motion_to(centre, 0, InputSource::Physical);
    harness.state.pointer_axis(notch(), InputSource::Physical);
    assert!(!client_events(&mut app, &mut harness, "pointer.axis").is_empty());
    assert!(harness.state.panel.host.spec(controls).is_some());
}

/// A dialog of Skarn's own that shows an empty card and answers nothing.
struct Card;

impl crate::ui::Dialog for Card {
    fn layout(&self, _theme: &crate::ui::kit::Theme, _state: &WidgetState, _host: Size<i32, Logical>) -> Frame {
        Frame::new((200, 100).into())
    }

    fn activate(&mut self, _id: WidgetId, _how: Activation, _now: Duration) -> crate::ui::Reaction {
        crate::ui::Reaction::Ignored
    }
}

#[test]
fn a_dialog_closes_the_popups_and_gives_the_keyboard_back_to_the_window_not_the_popup() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a dialog over a popup");
    let (_app, _toplevel, window, _, away) = client_window(&mut harness);
    let popup = open_popup(&mut harness, &source, TestSurface::Popup, away, KeyboardMode::OnOpen);
    assert!(shell_focused(&harness, popup));
    harness.state.panel.host.dismissed();
    let owner = crate::ui::ModalOwner::Picker(smithay::reexports::wayland_server::backend::ObjectId::null());
    harness.state.ui_open(crate::ui::Modal::new(Card), owner.clone(), None);
    assert!(harness.state.ui.is_modal());
    assert_eq!(harness.state.panel.host.dismissed(), [popup]);
    harness.dispatch();
    assert!(keyboard_focus(&harness).is_none(), "the dialog holds the keyboard");
    harness.state.ui.cancel(owner, crate::ui::Cancel::Dismissed);
    harness.state.ui_apply();
    harness.dispatch();
    assert!(!harness.state.ui.is_modal());
    assert!(window_focused(&harness, &window));
}

/*
 * A26: a client's grabs, and the keyboard taken away
 */

#[test]
fn a_click_on_the_bar_ends_a_clients_menu_grab_and_a_popup_then_gets_the_keys() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a client's menu and a bar click");
    let (mut app, toplevel, window, centre, away) = client_window(&mut harness);
    click(&mut harness, centre);
    let menu = app.menu(&mut harness, &toplevel);
    assert!(
        matches!(keyboard_focus(&harness), Some(KeyboardFocusTarget::Popup(popup)) if popup.wl_surface().id().protocol_id() == menu.surface.id().protocol_id())
    );
    assert!(harness.state.seat.get_keyboard().unwrap().is_grabbed());
    let bar = harness.state.panel.host.bar(OUT).unwrap();
    harness.state.panel.host.take_events();

    click(&mut harness, bar_button_at(0));
    assert_eq!(client_events(&mut app, &mut harness, "popup."), ["popup.done"]);
    assert!(!harness.state.seat.get_keyboard().unwrap().is_grabbed());
    assert!(!harness.state.pointer.is_grabbed());
    assert!(
        window_focused(&harness, &window),
        "the menu's window has the keyboard back"
    );
    let events = harness.state.panel.host.take_events();
    assert!(events.iter().any(|(id, widget, event)| *id == bar
        && *widget == bar_button(0)
        && matches!(event, ShellActivation::Click { .. })));

    // Its owner opens the popup: typing reaches the field.
    let popup = open_popup(&mut harness, &source, TestSurface::Popup, away, KeyboardMode::OnOpen);
    assert!(shell_focused(&harness, popup));
    tap(&mut harness, KEY_A);
    assert_eq!(panel_keys(&mut harness), [(popup, KEY_A)]);
    assert!(client_events(&mut app, &mut harness, "keyboard.key").is_empty());
}

#[test]
fn a_key_that_opens_a_popup_ends_a_clients_menu_grab() {
    use smithay::backend::input::KeyState;
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a client's menu and a popup's key");
    // `Super+Space` stands for the panel's launcher bind (CMP.2): the test opens the popup
    // when it fires, as the launcher's arm does.
    let launcher = crate::config::Action::EmitEvent {
        name: "test.launcher".into(),
        data: Default::default(),
    };
    harness
        .state
        .binds
        .insert(0, crate::config::parse_keybind("Super+Space", launcher).unwrap());
    let (mut app, toplevel, window, centre, away) = client_window(&mut harness);
    click(&mut harness, centre);
    let _menu = app.menu(&mut harness, &toplevel);
    assert!(matches!(keyboard_focus(&harness), Some(KeyboardFocusTarget::Popup(_))));

    harness.key(KEY_SUPER_L, KeyState::Pressed, InputSource::Physical, true);
    harness.key(KEY_SPACE, KeyState::Pressed, InputSource::Physical, true);
    assert!(
        harness
            .state
            .suppressed_keys
            .contains(&smithay::input::keyboard::Keycode::new(KEY_SPACE)),
        "the bind took Space from the menu"
    );
    let popup = open_popup(&mut harness, &source, TestSurface::Popup, away, KeyboardMode::OnOpen);
    harness.key(KEY_SPACE, KeyState::Released, InputSource::Physical, true);
    harness.key(KEY_SUPER_L, KeyState::Released, InputSource::Physical, true);
    assert_eq!(client_events(&mut app, &mut harness, "popup."), ["popup.done"]);
    assert!(shell_focused(&harness, popup));
    tap(&mut harness, KEY_A);
    assert_eq!(panel_keys(&mut harness), [(popup, KEY_A)]);
    assert!(client_events(&mut app, &mut harness, "keyboard.key").is_empty());

    // Closed, it gives the keyboard to the menu's window, not to the dead menu.
    harness.state.panel.host.close(popup);
    harness.dispatch();
    assert!(window_focused(&harness, &window));
}

#[test]
fn a_window_that_maps_takes_the_keyboard_and_closes_an_on_open_popup() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a window mapping over a popup");
    let (_app, _toplevel, first, _, away) = client_window(&mut harness);
    let popup = open_popup(&mut harness, &source, TestSurface::Popup, away, KeyboardMode::OnOpen);
    assert!(shell_focused(&harness, popup));
    harness.state.panel.host.dismissed();

    let mut other = harness.connect();
    let _toplevel = other.window(&mut harness, 200, 100);
    harness.dispatch();
    let window = harness.state.space.elements().last().cloned().unwrap();
    assert_ne!(window, first);
    assert!(window_focused(&harness, &window), "the new window has the keyboard");
    assert_eq!(harness.state.panel.host.dismissed(), [popup]);
    assert!(harness.state.panel.host.spec(popup).is_none());
    assert_eq!(harness.state.panel.host.keyboard_holder(), None);
    // Nothing gives the keyboard back to the first window afterwards.
    harness.dispatch();
    assert!(window_focused(&harness, &window));
}

/*
 * Anchors (KIT.13)
 */

/// The anchors' keys and rectangles, in their order.
fn placed(anchors: &[Anchor]) -> Vec<(&str, Rect)> {
    anchors
        .iter()
        .map(|anchor| (anchor.key.as_str(), anchor.rect))
        .collect()
}

/// The anchor called `key`.
fn anchor<'a>(anchors: &'a [Anchor], key: &str) -> &'a Anchor {
    anchors
        .iter()
        .find(|anchor| anchor.key == key)
        .unwrap_or_else(|| panic!("no anchor {key} in {anchors:?}"))
}

/// The test bar's buttons where the bar of a 1280 × 720 output puts them.
fn bar_anchors() -> Vec<(&'static str, Rect)> {
    ["button:0", "button:1", "button:2"]
        .into_iter()
        .enumerate()
        .map(|(n, key)| {
            let button = bar_button_rect(n);
            (
                key,
                rect(button.loc.x, 674 + button.loc.y, button.size.w, button.size.h),
            )
        })
        .collect()
}

#[test]
fn the_test_bars_anchors_are_exact_at_every_scale() {
    for scale in [1.0, 1.5, 2.0] {
        let mut fx = Fixture::new();
        fx.host
            .set_output(OUT, (1280, 720).into(), scale, OutputView::default());
        let bar = fx.bar();
        let anchors = fx.host.anchors(OUT, &fx.source);
        assert_eq!(placed(&anchors), bar_anchors(), "at {scale}");
        assert!(anchors
            .iter()
            .all(|anchor| anchor.label.is_none() && anchor.state.names().is_empty()));
        assert_eq!(fx.host.widget_rect(bar, bar_button(1)), Some(rect(48, 677, 40, 40)));
        // On another output there is nothing.
        assert!(fx.host.anchors("OUT-2", &fx.source).is_empty());
    }
}

#[test]
fn widget_rect_finds_what_the_last_frame_draws() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    let popup = fx.popup_above(bar, 0);
    // Not placed yet: nowhere.
    assert_eq!(fx.host.widget_rect(popup, FIELD), None);
    assert!(fx.layout(popup));
    let card = fx.host.rect(popup).unwrap();
    assert_eq!(
        fx.host.widget_rect(popup, FIELD),
        Some(rect(card.loc.x + 12, card.loc.y + 12, 276, 32))
    );
    // A widget the frame does not draw is nowhere.
    assert_eq!(fx.host.widget_rect(popup, bar_button(0)), None);
    assert_eq!(fx.host.widget_rect(ShellId(999), FIELD), None);
    // A widget that takes no pointer is found by what it draws: the tooltip's card.
    let tooltip = fx.child(TestSurface::Tooltip, popup, false);
    assert!(fx.layout(tooltip));
    let at = fx.host.rect(tooltip).unwrap();
    assert_eq!(fx.host.widget_rect(tooltip, widget_id("test/tooltip")), Some(at));
}

#[test]
fn anchors_follow_the_scroll_the_stacking_and_the_bands_that_show() {
    let mut fx = Fixture::new();
    let bar = fx.bar();
    let card = (100, 100);
    let controls = fx.controls(card);
    let rows = |anchors: &[Anchor]| -> Vec<(String, Rect)> {
        anchors
            .iter()
            .filter(|anchor| anchor.key.starts_with("controls:row:"))
            .map(|anchor| (anchor.key.clone(), anchor.rect))
            .collect()
    };
    // The rows show through a 100 px viewport: the third is cut, the rest are not there.
    let anchors = fx.host.anchors(OUT, &fx.source);
    assert_eq!(
        rows(&anchors),
        [
            ("controls:row:0".to_owned(), rect(100, 100, 300, 40)),
            ("controls:row:1".to_owned(), rect(100, 140, 300, 40)),
            ("controls:row:2".to_owned(), rect(100, 180, 300, 20)),
        ]
    );
    assert_eq!(anchor(&anchors, "controls:slider").rect, rect(250, 200, 150, 50));
    // The bar's first, then the popup band's.
    assert_eq!(anchors[0].key, "button:0");
    assert_eq!(anchors.last().unwrap().key, "controls:tip");
    // Scrolled by 60: the next rows.
    fx.host.state_mut(controls).unwrap().scroll.insert(LIST, 60);
    assert!(fx.layout(controls));
    assert_eq!(
        rows(&fx.host.anchors(OUT, &fx.source)),
        [
            ("controls:row:1".to_owned(), rect(100, 100, 300, 20)),
            ("controls:row:2".to_owned(), rect(100, 120, 300, 40)),
            ("controls:row:3".to_owned(), rect(100, 160, 300, 40)),
        ]
    );

    // The source's states and labels come through; a tooltip is in front of the popups.
    let popup = fx.popup_above(bar, 2);
    assert!(fx.layout(popup));
    let tooltip = fx.child(TestSurface::Tooltip, controls, false);
    assert!(fx.layout(tooltip));
    fx.source.mark(
        "button:2",
        AnchorState {
            open: true,
            ..AnchorState::default()
        },
    );
    let anchors = fx.host.anchors(OUT, &fx.source);
    assert_eq!(anchor(&anchors, "button:2").state.names(), ["open"]);
    let field = anchor(&anchors, "popup:field");
    assert_eq!(field.label.as_deref(), Some("text"));
    assert_eq!(Some(field.rect), fx.host.widget_rect(popup, FIELD));
    assert_eq!(anchor(&anchors, "popup").rect, fx.host.rect(popup).unwrap());
    assert_eq!(anchors.last().unwrap().key, "tooltip");

    // Over a fullscreen window the bar's anchors go, the popups' stay; locked, only the
    // secure band's show.
    let fullscreen = OutputView {
        fullscreen: true,
        ..OutputView::default()
    };
    fx.host.set_output(OUT, (1280, 720).into(), 1.5, fullscreen);
    let anchors = fx.host.anchors(OUT, &fx.source);
    assert!(anchors.iter().all(|anchor| !anchor.key.starts_with("button:")));
    assert!(anchors.iter().any(|anchor| anchor.key == "popup:field"));
    let lock = fx.open(TestSurface::Lock, SurfaceSpec::new(Band::Secure, OUT, Place::Cover));
    let locked = OutputView {
        locked: true,
        ..OutputView::default()
    };
    fx.host.set_output(OUT, (1280, 720).into(), 1.5, locked);
    assert!(fx.layout(lock));
    assert_eq!(
        placed(&fx.host.anchors(OUT, &fx.source)),
        [("lock", rect(0, 0, 1280, 720))]
    );
}

#[test]
fn anchors_carry_the_seats_hover_and_press() {
    let mut fx = Fixture::new();
    let card = (100, 100);
    fx.controls(card);
    fx.over(card, TIP, ms(0));
    let anchors = fx.host.anchors(OUT, &fx.source);
    assert_eq!(anchor(&anchors, "controls:tip").state.names(), ["hover"]);
    assert!(anchor(&anchors, "controls:wheel").state.names().is_empty());
    // Pressed while the button is down; a widget focused without the keyboard is not `focused`.
    fx.over(card, WHEEL, ms(10));
    let hit = fx.hit(Band::Popup, centre_of(card, controls_rect(WHEEL))).unwrap();
    fx.host.press(&hit, BTN_LEFT, true);
    let anchors = fx.host.anchors(OUT, &fx.source);
    assert_eq!(anchor(&anchors, "controls:wheel").state.names(), ["hover", "pressed"]);
    assert!(anchor(&anchors, "controls:tip").state.names().is_empty());
    fx.host
        .release(BTN_LEFT, centre_of(card, controls_rect(WHEEL)).into(), ms(20));
    assert_eq!(
        anchor(&fx.host.anchors(OUT, &fx.source), "controls:wheel")
            .state
            .names(),
        ["hover"]
    );
}

/// [`panel_harness`] with its wallpaper blank, so the only anchors are those of the bar and of
/// what a test opens.
fn anchor_harness() -> Option<(Harness, Rc<TestSource>)> {
    let (mut harness, source) = panel_harness()?;
    if let Some(wallpaper) = harness.state.panel.host.wallpaper(OUT) {
        source.set(wallpaper, TestSurface::Blank);
        harness.state.panel.host.invalidate(wallpaper);
    }
    Some((harness, source))
}

#[test]
fn the_compositors_anchors_of_the_test_bar_are_exact_at_1_1_5_and_2() {
    let Some((mut harness, _source)) = anchor_harness() else {
        return;
    };
    let output = harness
        .state
        .space
        .outputs()
        .find(|output| output.name() == OUT)
        .cloned()
        .unwrap();
    for scale in [1.0, 1.5, 2.0] {
        // The same logical output at another scale.
        let mode = smithay::output::Mode {
            size: ((1280.0 * scale) as i32, (720.0 * scale) as i32).into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, Some(smithay::output::Scale::Fractional(scale)), None);
        harness.state.panel_host_flush();
        let anchors = harness.state.panel_anchors(OUT);
        assert_eq!(placed(&anchors), bar_anchors(), "at {scale}");
        let bar = harness.state.panel.host.bar(OUT).unwrap();
        assert_eq!(harness.state.panel.host.rect(bar), Some(rect(0, 674, 1280, 46)));
        // A stale bar is laid out again before its anchors are read.
        harness.state.panel.host.invalidate(bar);
        assert_eq!(placed(&harness.state.panel_anchors(OUT)), bar_anchors());
    }
    assert!(harness.state.panel_anchors("OUT-9").is_empty());
}

#[test]
fn a_click_on_a_bar_button_opens_its_popup_above_it_as_the_owner_would() {
    let Some((mut harness, source)) = anchor_harness() else {
        return;
    };
    let _watchdog = Watchdog::new("a bar button opening its popup");
    let bar = harness.state.panel.host.bar(OUT).unwrap();
    harness.state.panel.host.take_events();

    // The person clicks the third button, where its anchor says it is.
    let button = anchor(&harness.state.panel_anchors(OUT), "button:2").rect;
    click(&mut harness, centre_of((0, 0), button).into());
    let clicks: Vec<_> = harness
        .state
        .panel
        .host
        .take_events()
        .into_iter()
        .filter(|(_, _, event)| !matches!(event, ShellActivation::HoverEnter | ShellActivation::HoverLeave))
        .collect();
    let left = ShellActivation::Click {
        button: MouseButton::Left,
        double: false,
    };
    assert_eq!(clicks, [(bar, bar_button(2), left)]);
    assert!(harness.state.panel.host.take_events().is_empty(), "drained");

    // The owner opens the button's popup anchored to the button, gives its field the focus
    // and marks the button open.
    let (id, widget, _) = clicks[0];
    let anchor_rect = harness.state.panel.host.widget_rect(id, widget).unwrap();
    assert_eq!(anchor_rect, button);
    let now: Duration = harness.state.clock.now().into();
    let spec = SurfaceSpec {
        keyboard: KeyboardMode::OnOpen,
        ..SurfaceSpec::new(
            Band::Popup,
            OUT,
            Place::Anchored {
                anchor: anchor_rect,
                edge: Edge::Above,
                gap: 5,
                align: CrossAlign::Centre,
            },
        )
    };
    let popup = harness.state.panel.host.open(spec, now);
    source.set(popup, TestSurface::Popup);
    source.mark(
        "button:2",
        AnchorState {
            open: true,
            ..AnchorState::default()
        },
    );
    harness.state.panel.host.state_mut(popup).unwrap().focused = Some(FIELD);
    harness.dispatch();
    assert!(shell_focused(&harness, popup));

    let anchors = harness.state.panel_anchors(OUT);
    // Centred on the button it would reach past the left edge: it slides to the margin, 5 px
    // above the button.
    let card = rect(place::MARGIN, button.loc.y - 5 - 200, 300, 200);
    assert_eq!(anchor(&anchors, "popup").rect, card);
    let field = anchor(&anchors, "popup:field");
    assert_eq!(field.rect, rect(card.loc.x + 12, card.loc.y + 12, 276, 32));
    assert_eq!(field.label.as_deref(), Some("text"));
    assert_eq!(field.state.names(), ["focused"]);
    let opened = anchor(&anchors, "button:2");
    assert!(opened.state.open && !opened.state.pressed, "{:?}", opened.state);

    // Its field is where a click reaches it.
    click(&mut harness, centre_of((0, 0), field.rect).into());
    let clicks: Vec<_> = harness
        .state
        .panel
        .host
        .take_events()
        .into_iter()
        .filter(|(_, _, event)| matches!(event, ShellActivation::Click { .. }))
        .collect();
    assert_eq!(clicks, [(popup, FIELD, left)]);
}

/*
 * Effects: kinds, `[panel.effects]`, `[[panel_rule]]` and opacity (EFX.9)
 */

/// The host's share of the rules of `text` at the generation of a fresh [`Effects`].
fn rules_of(text: &str) -> PanelRules {
    Effects::new(&crate::config::parse(text).unwrap()).panel_rules()
}

/// A host with [`OUT`] known and the rules of `text`.
fn host_with(text: &str) -> ShellHost {
    let mut host = ShellHost::new();
    host.set_output(OUT, (1280, 720).into(), 1.5, OutputView::default());
    host.set_effects(rules_of(text));
    host
}

fn opened(host: &mut ShellHost, spec: SurfaceSpec) -> ShellId {
    host.open(spec, Duration::ZERO)
}

fn popup_of(kind: PanelKind) -> SurfaceSpec {
    SurfaceSpec {
        kind,
        ..SurfaceSpec::new(Band::Popup, OUT, Place::Centred)
    }
}

#[test]
fn a_spec_knows_its_kind_from_its_band_and_its_constructor() {
    let kind = |spec: SurfaceSpec| spec.kind;
    assert_eq!(kind(SurfaceSpec::bar(OUT)), PanelKind::Bar);
    assert_eq!(kind(SurfaceSpec::new(Band::Toast, OUT, Place::Centred)), PanelKind::Toast);
    assert_eq!(kind(SurfaceSpec::new(Band::Secure, OUT, Place::Cover)), PanelKind::Lock);
    assert_eq!(kind(SurfaceSpec::new(Band::Popup, OUT, Place::Centred)), PanelKind::Popup);
    assert_eq!(
        kind(SurfaceSpec::menu(OUT, Place::Centred, None, false)),
        PanelKind::TaskMenu
    );
    let tooltip = SurfaceSpec::tooltip(OUT, rect(0, 0, 10, 10), ShellId(1), Edge::Above);
    assert_eq!(kind(tooltip), PanelKind::Tooltip);
    // The wallpaper has no kind: nothing is behind it, the rules do not address it.
    let wallpaper = SurfaceSpec::wallpaper(OUT);
    assert_eq!(crate::effects::subject::panel_kind_of(&wallpaper), None);
    assert!(crate::effects::subject::panel_subject(&wallpaper).is_none());
    assert_eq!(
        crate::effects::subject::panel_kind_of(&SurfaceSpec::bar(OUT)),
        Some(PanelKind::Bar)
    );
    // The radii: a card's, none for the bar, the lock screen and what covers the output.
    assert_eq!(SurfaceSpec::bar(OUT).corner_radii, [0.0; 4]);
    assert_eq!(
        SurfaceSpec::menu(OUT, Place::Centred, None, false).corner_radii,
        ShadowStyle::POPUP.radii
    );
    assert_eq!(
        SurfaceSpec::new(Band::Toast, OUT, Place::Centred).corner_radii,
        ShadowStyle::TOAST.radii
    );
    assert_eq!(SurfaceSpec::new(Band::Secure, OUT, Place::Cover).corner_radii, [0.0; 4]);
}

#[test]
fn every_popup_id_names_its_kind() {
    use crate::panel::component::PopupId;

    let item = skarn_panel_proto::panel::ItemId(3);
    let ids = [
        (PopupId::Launcher, PanelKind::Launcher),
        (PopupId::Calendar, PanelKind::Calendar),
        (PopupId::Notifications, PanelKind::Notifications),
        (PopupId::Mixer, PanelKind::Mixer),
        (PopupId::Network, PanelKind::Network),
        (PopupId::Bluetooth, PanelKind::Bluetooth),
        (PopupId::ControlCentre, PanelKind::ControlCentre),
        (PopupId::TaskPreview("a".into()), PanelKind::TaskPreview),
        (PopupId::TaskMenu("a".into()), PanelKind::TaskMenu),
        (PopupId::TrayMenu { item, generation: 1 }, PanelKind::TrayMenu),
        (PopupId::TaskOverflow, PanelKind::TaskOverflow),
        (PopupId::WallpaperPicker, PanelKind::WallpaperPicker),
        (PopupId::PowerGrid, PanelKind::PowerGrid),
        (PopupId::Clipboard, PanelKind::Clipboard),
    ];
    for (id, kind) in &ids {
        assert_eq!(id.kind(), *kind, "{id:?}");
    }
    // Every named kind of the rules but the bar, the toast, the tooltip and the lock screen is a
    // popup of the panel.
    for kind in PanelKind::NAMED {
        let opener = !matches!(
            kind,
            PanelKind::Bar | PanelKind::Toast | PanelKind::Tooltip | PanelKind::Lock
        );
        assert_eq!(ids.iter().any(|(_, named)| *named == kind), opener, "{kind:?}");
    }
    // What a menu is, by its opener.
    assert_eq!(ids[9].0.menu_kind(), PanelKind::TrayMenu);
    assert_eq!(PopupId::Launcher.menu_kind(), PanelKind::TaskMenu);
}

#[test]
fn a_submenu_is_a_menu_of_its_parents_kind() {
    let mut host = host_with("[panel.effects.tray_menu]\nopacity = 0.8\n");
    let root = opened(&mut host, SurfaceSpec::menu(OUT, Place::Centred, None, false));
    host.update(root, |spec| spec.kind = PanelKind::TrayMenu);
    let sub = opened(&mut host, SurfaceSpec::menu(OUT, Place::Centred, Some(root), true));
    assert_eq!(host.spec(sub).unwrap().kind, PanelKind::TrayMenu);
    assert_eq!(host.effects(sub).unwrap().opacity(), 0.8);
    // A menu opened from a popup is not its popup's kind.
    let launcher = opened(&mut host, popup_of(PanelKind::Launcher));
    let menu = opened(&mut host, SurfaceSpec::menu(OUT, Place::Centred, Some(launcher), false));
    assert_eq!(host.spec(menu).unwrap().kind, PanelKind::TaskMenu);
}

#[test]
fn a_rule_matching_a_kind_changes_the_resolved_opacity_of_that_surface_only() {
    let mut host = host_with("[[panel_rule]]\nkind = \"launcher\"\nopacity = 0.8\n");
    let launcher = opened(&mut host, popup_of(PanelKind::Launcher));
    let calendar = opened(&mut host, popup_of(PanelKind::Calendar));
    let bar = opened(&mut host, SurfaceSpec::bar(OUT));
    assert_eq!(host.effects(launcher).unwrap().opacity(), 0.8);
    assert_eq!(host.effects(launcher).unwrap().matched, [1]);
    assert_eq!(host.opacity(calendar), 1.0);
    assert_eq!(host.opacity(bar), 1.0);
    assert!(host.effects(calendar).unwrap().matched.is_empty());
    // The wallpaper is not addressed and takes nothing.
    let wallpaper = opened(&mut host, SurfaceSpec::wallpaper(OUT));
    assert!(host.effects(wallpaper).is_none());
    assert_eq!(host.opacity(wallpaper), 1.0);

    // A rule by output.
    let mut host = host_with("[[panel_rule]]\noutput = \"OUT-2\"\nopacity = 0.5\n");
    let here = opened(&mut host, popup_of(PanelKind::Mixer));
    let there = opened(
        &mut host,
        SurfaceSpec {
            output: "OUT-2".into(),
            ..popup_of(PanelKind::Mixer)
        },
    );
    assert_eq!((host.opacity(here), host.opacity(there)), (1.0, 0.5));
}

#[test]
fn panel_effects_tables_apply_by_group_then_kind_then_rule() {
    let text = "[panel.effects.all]\nopacity = 0.9\nblur_size = 5\n\
                [panel.effects.popups]\nopacity = 0.8\n\
                [panel.effects.calendar]\nopacity = 0.7\n\
                [[panel_rule]]\nkind = \"mixer\"\nopacity = 0.6\n";
    let mut host = host_with(text);
    let opacity = |host: &mut ShellHost, kind| {
        let id = opened(host, popup_of(kind));
        host.effects(id).unwrap().opacity()
    };
    // The kind beats its group, the group beats `all`, a rule beats the tables.
    assert_eq!(opacity(&mut host, PanelKind::Calendar), 0.7);
    assert_eq!(opacity(&mut host, PanelKind::Launcher), 0.8);
    assert_eq!(opacity(&mut host, PanelKind::Mixer), 0.6);
    assert_eq!(opacity(&mut host, PanelKind::Tooltip), 0.9);
    // The catch-all `Popup` is in the group `popups` and in `all`.
    assert_eq!(opacity(&mut host, PanelKind::Popup), 0.8);
    // A field no later table sets stays (blur_size from `all`), laid over `[blur]`.
    let id = opened(&mut host, popup_of(PanelKind::Calendar));
    assert_eq!(host.effects(id).unwrap().blur.size, 5.0);
    assert_eq!(host.effects(id).unwrap().blur.passes, 3);
    // The bar's one default: it blurs only what is below the windows.
    let bar = opened(&mut host, SurfaceSpec::bar(OUT));
    assert!(host.effects(bar).unwrap().blur.xray);
    assert!(!host.effects(id).unwrap().blur.xray);
}

#[test]
fn a_new_generation_resolves_again_and_only_a_changed_result_repaints() {
    let first = crate::config::parse("[panel.effects.launcher]\nopacity = 0.8\n").unwrap();
    let mut effects = Effects::new(&first);
    let mut host = ShellHost::new();
    host.set_output(OUT, (1280, 720).into(), 1.5, OutputView::default());
    host.set_effects(effects.panel_rules());
    let launcher = opened(&mut host, popup_of(PanelKind::Launcher));
    let calendar = opened(&mut host, popup_of(PanelKind::Calendar));
    let resolved = host.resolutions();
    assert_eq!(host.opacity(launcher), 0.8);
    host.take_repaints();

    // The same rules again (a reload that changed nothing here): the generation moved, so every
    // surface is resolved again, and nothing repaints.
    effects.apply_config(&first);
    assert_eq!(effects.generation(), 2);
    host.set_effects(effects.panel_rules());
    assert_eq!(host.resolutions(), resolved + 2);
    assert!(host.take_repaints().is_empty());

    // Another opacity for the launcher: one surface changed, the output repaints.
    let second = crate::config::parse("[panel.effects.launcher]\nopacity = 0.6\n").unwrap();
    effects.apply_config(&second);
    host.set_effects(effects.panel_rules());
    assert_eq!(host.opacity(launcher), 0.6);
    assert_eq!(host.opacity(calendar), 1.0);
    assert_eq!(host.take_repaints(), BTreeSet::from([OUT.to_owned()]));

    // Reading, painting and an update that keeps the kind and the output do not run the engine.
    let resolved = host.resolutions();
    host.update(launcher, |spec| spec.dismiss = Dismiss::Explicit);
    host.invalidate(launcher);
    assert_eq!(host.resolutions(), resolved);
    // A new kind does.
    host.update(launcher, |spec| spec.kind = PanelKind::Calendar);
    assert_eq!(host.resolutions(), resolved + 1);
    assert_eq!(host.opacity(launcher), 1.0);
}

#[test]
fn the_lock_screen_takes_opacity_and_never_blur() {
    let text = "[panel.effects.all]\nblur = true\nopacity = 0.9\n[[panel_rule]]\nkind = \"all\"\nblur_size = 30\n";
    let mut host = host_with(text);
    let lock = opened(&mut host, SurfaceSpec::new(Band::Secure, OUT, Place::Cover));
    let popup = opened(&mut host, popup_of(PanelKind::Launcher));
    let bar = opened(&mut host, SurfaceSpec::bar(OUT));
    assert!(!host.effects(lock).unwrap().blurred());
    assert_eq!(host.effects(lock).unwrap().resolved.blur, BlurMode::Off);
    assert_eq!(host.effects(lock).unwrap().opacity(), 0.9);
    assert!(host.effects(popup).unwrap().blurred());
    assert!(host.effects(bar).unwrap().blurred());
    assert_eq!(host.effects(popup).unwrap().blur.size, 30.0);
    // The tables refuse it outright where they can.
    let error = crate::config::parse("[panel.effects.lock]\nblur = true\n").unwrap_err();
    assert!(error.contains("nothing is drawn behind the lock screen"), "{error}");
    assert!(crate::config::parse("[panel.effects.lock]\nopacity = 0.9\n").is_ok());
    assert!(crate::config::parse("[panel.effects.bar]\nblur = \"client\"\n").is_err());
}

#[test]
fn the_compositors_config_apply_hands_the_host_its_rules() {
    let Some((mut harness, source)) = panel_harness() else {
        return;
    };
    let bar = harness.state.panel.host.bar(OUT).expect("the panel opened a bar");
    assert_eq!(harness.state.panel.host.opacity(bar), 1.0);
    let popup = opened(&mut harness.state.panel.host, popup_of(PanelKind::Calendar));
    source.set(popup, TestSurface::Popup);

    let mut config = panel(true, &Config::without_panel());
    config.panel.effects = toml::from_str("[popups]\nopacity = 0.75\n[bar]\nopacity = 0.95\n").unwrap();
    harness.state.effects_apply_config(&config);
    assert_eq!(harness.state.panel.host.opacity(bar), 0.95);
    assert_eq!(harness.state.panel.host.opacity(popup), 0.75);
    assert_eq!(harness.state.panel.host.effects(popup).unwrap().kind, PanelKind::Calendar);

    // A `[[panel_rule]]` is read with the tables, and a reload without either gives it back.
    config.panel_rule = crate::config::parse("[[panel_rule]]\nkind = \"calendar\"\nopacity = 0.5\n")
        .unwrap()
        .panel_rule;
    harness.state.effects_apply_config(&config);
    assert_eq!(harness.state.panel.host.opacity(popup), 0.5);
    harness.state.effects_apply_config(&panel(true, &Config::without_panel()));
    assert_eq!(harness.state.panel.host.opacity(popup), 1.0);
    assert_eq!(harness.state.panel.host.opacity(bar), 1.0);
}

/// The popup band's elements of the headless output, front to back: id, commit and the alpha of
/// a solid's colour.
fn popup_band(harness: &mut Harness, output: &Output) -> Vec<(Id, CommitCounter, Option<f32>)> {
    let now: Duration = harness.state.clock.now().into();
    let scale = smithay::utils::Scale::from(1.0);
    let sdr = crate::color::OutputColorState::SDR;
    let id = output.user_data().get::<OutputId>().copied().unwrap();
    let state = &mut harness.state;
    let device = state.backend.devices.get_mut(&id.node).unwrap();
    let mut shell = state.panel.scene(now, false).expect("the panel has surfaces");
    shell.begin(output, &mut device.renderer, &mut state.decorations);
    shell
        .band(Band::Popup, output, &mut device.renderer, &mut state.decorations, scale, &sdr, None)
        .iter()
        .map(|element| {
            let alpha = match element {
                crate::backend::render_elements::SkarnRenderElement::Solid(solid) => Some(solid.inner().color().a()),
                _ => None,
            };
            (element.id().clone(), element.current_commit(), alpha)
        })
        .collect()
}

#[test]
fn the_rules_opacity_multiplies_into_the_painted_alpha_and_damages_only_its_surface() {
    let Some((mut harness, output, source)) = rendering() else {
        return;
    };
    let now: Duration = harness.state.clock.now().into();
    let host = &mut harness.state.panel.host;
    let card = |place: Place| SurfaceSpec {
        kind: PanelKind::Launcher,
        ..SurfaceSpec::new(Band::Popup, HEADLESS, place)
    };
    let left = host.open(card(Place::Fixed((20, 20).into())), now);
    let right = SurfaceSpec {
        kind: PanelKind::Calendar,
        ..card(Place::Fixed((340, 20).into()))
    };
    let right = host.open(right, now);
    source.set(left, TestSurface::Popup);
    source.set(right, TestSurface::Popup);
    let before = popup_band(&mut harness, &output);
    // Three elements a card (the field's caret and fill, the card's), the later card in front:
    // the right one's first.
    assert_eq!(before.len(), 6, "{before:?}");
    let (front, back) = (&before[..3], &before[3..]);
    assert!(back[2].2.unwrap() > 0.9, "{back:?}");
    let again = popup_band(&mut harness, &output);
    assert_eq!(again, before, "an idle repaint changes nothing");

    // The launcher (`left`, the back one) gets a rule: the alpha of its fills follows, and the
    // other surface's elements are the very same at the same commits.
    let mut config = Config::without_panel();
    config.panel.effects = toml::from_str("[launcher]\nopacity = 0.5\n").unwrap();
    harness.state.effects_apply_config(&config);
    let after = popup_band(&mut harness, &output);
    assert_eq!(&after[..3], front, "the other surface is untouched");
    for (faded, plain) in after[3..].iter().zip(back) {
        assert_eq!(faded.0, plain.0);
        if let (Some(faded), Some(plain)) = (faded.2, plain.2) {
            assert!((faded - plain * 0.5).abs() < 1e-3, "{after:?} {before:?}");
        }
    }
    assert_ne!(after[5].1, back[2].1, "the launcher's card is a new commit");
    // And once more, unchanged.
    assert_eq!(popup_band(&mut harness, &output), after);
}
