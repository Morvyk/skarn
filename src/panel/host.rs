//! The non-modal host of the panel's surfaces (02 §7, §8): the bar, popups, menus, tooltips,
//! toasts, the wallpaper and the lock screen's secure band, on every output.
//!
//! A shell surface is a rectangle of kit-drawn UI Skarn places in one of its bands; it is not a
//! Wayland surface and no client can reach it. The host keeps each surface's geometry, widget
//! state and cached frame, and asks a [`ShellSource`] (the panel's components, CMP) for sizes and
//! frames lazily, when it paints a surface whose inputs changed: the modal manager's
//! `ensure_layout` pattern (`src/ui/mod.rs`). It never calls into the components through `&mut
//! Skarn`: what input does to them it queues ([`ShellHost::take_events`], [`ShellHost::take_keys`],
//! [`ShellHost::dismissed`]) for their owner to drain.
//!
//! # Bands
//!
//! Front to back on an output that shows no fullscreen window: the pointer, the overlays (the
//! modal dialogs and their scrim, then the **secure band**), the **popup band**, the overlay
//! layer, the **toast band**, the top layer, the **bar band**, the windows, the bottom and
//! background layers, the **wallpaper band**. A fullscreen window hides the bar, the toasts and
//! the wallpaper; an open popup is drawn over it. While the session is locked an output shows the
//! lock's colour and the secure band only, which is an overlay and never captured (A10, L3). The
//! scene ([`scene`]) assembles the bands into the display's and the captures' element lists;
//! [`Visible`] says which band shows on an output in which state.
//!
//! # Time
//!
//! Nothing here runs on a timer of its own while nothing moves: a surface that animates is painted
//! again at the display's own frames, one whose content changes at a later instant names it
//! ([`ShellSource::next_change`]) and the host wakes for it ([`timers`]), and the wall clock ticks
//! at the minute unless a visible surface shows seconds ([`ShellSource::wall_wants`], A15).
//!
//! # Life cycle
//!
//! With `[general] panel` on, the host opens a bar on every output `[panel] outputs` names and a
//! wallpaper surface on every output while `[panel.wallpaper] enable`; turning the panel off
//! closes every surface, so the S1 scene is what it was. What the host changes (a surface opened,
//! closed or invalidated) it marks for a repaint of the outputs where it shows, and a ping has
//! [`Skarn::panel_host_flush`] schedule them once the event loop polls again.
//!
//! # Input
//!
//! The pointer and the keyboard reach the surfaces without a Wayland client ([`input`]): the
//! pointer target has a place for each band, presses on a surface are swallowed, a popup chain
//! closes on a click outside it, and a surface that takes the keyboard holds the focus as
//! `KeyboardFocusTarget::Shell` ([`focus`]).
//!
//! # What the owner hears
//!
//! Input reaches the components only through three queues the owner drains (`panel_apply`, after
//! every input event and in `panel_refresh`): [`ShellHost::take_events`], the
//! [`ShellActivation`]s of widgets in the order input made them; [`ShellHost::take_keys`], the
//! keys the kit's navigation left; and [`ShellHost::dismissed`], the surfaces the host closed. A
//! typical path: a click on a bar button is `(bar, button, Click)`; the owner opens its popup
//! anchored to [`ShellHost::widget_rect`] of that button (`Place::Anchored`), and marks the
//! button's [anchor](anchors) `open`.
//!
//! # Anchors
//!
//! Each component names the places on its surfaces by a stable key ([`ShellSource::anchors`]);
//! [`ShellHost::anchors`] adds where they are and what the seat does to them, for the tests
//! (the `panel-layout` verb, the harness's `click(anchor)`) ([`anchors`]).

pub mod anchors;
pub mod focus;
pub mod input;
pub mod place;
pub mod preview;
pub mod react;
pub mod scene;
pub mod timers;

#[cfg(test)]
pub(crate) mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use smithay::{
    backend::renderer::element::Id,
    backend::renderer::utils::CommitCounter,
    output::Output,
    reexports::calloop::ping::Ping,
    utils::{Logical, Physical, Rectangle, Size},
};

// The components place their popups and toasts with these (CMP.*, KIT.11), and name their
// anchors with these (KIT.13).
#[allow(unused_imports)]
pub use self::anchors::{Anchor, AnchorSpec, AnchorState};
pub use self::input::ShellHit;
#[allow(unused_imports)]
pub use self::place::{BarShape, CrossAlign, Edge, Place, ToastStack};
use super::{
    react::{BarReact, Settings as ReactSettings},
    stats::PanelStats,
    theme::PanelTheme,
};
use crate::{
    decor::{Decorations, Rgba},
    effects::{
        rules::{BlurMode, BlurParams, Resolved},
        state::PanelRules,
        PanelKind,
    },
    state::Skarn,
    ui::{
        kit::{
            layout::LayoutCx,
            measure::{MeasureCache, TextMeasure},
            paint::{PainterSet, ThumbImage},
            rect,
            time::{Transition, WallTime},
            widget_id, Frame, Rect, ThumbKey, WidgetId, WidgetState,
        },
        Activation, UiKey,
    },
};

/// A shell surface's identity, allocated by the host in the order surfaces open (which is their
/// stacking order within a band).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ShellId(pub u64);

/// The bands shell surfaces are drawn in (see the module documentation).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Band {
    /// Behind the background layer: Skarn's wallpaper (L4).
    Wallpaper,
    /// Between the windows and the top layer: the bar.
    Bar,
    /// Between the top layer and the overlay layer: the notification toasts.
    Toast,
    /// In front of the overlay layer: popups, menus, tooltips.
    Popup,
    /// An overlay, behind the modal dialogs: the lock screen (A10), never captured.
    Secure,
}

/// Whether a surface takes the keyboard (02 §9.7, KIT.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyboardMode {
    /// Never: the bar, tooltips, toasts, the secure band (A10).
    #[default]
    None,
    /// As it opens (the launcher, the clipboard manager).
    OnOpen,
    /// Once it is clicked.
    OnClick,
}

/// How the light popup grab treats a surface (02 §9.4, KIT.8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dismiss {
    /// A click outside its chain closes it (and is consumed).
    #[default]
    Outside,
    /// Only its owner closes it.
    Explicit,
}

/// A soft shadow under a surface (02 §6.2): the card's box blurred by `blur` (σ, logical
/// pixels), grown by `spread` and moved by `offset`, in `color`, with the card's corner radii.
/// The host draws it behind the surface as a [`Prim::Shadow`](crate::ui::kit::Prim::Shadow) (`scene.rs`).
///
/// What a surface's spec holds is a *preset* (the popups', the bar's, the toasts'): what is
/// drawn is the preset under `[shadows]`'s look for the panel
/// ([`ShadowLook::of_panel`](crate::shadows::ShadowLook::of_panel)), which may scale it, centre
/// it or leave it out. With the default look a preset is drawn as it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShadowStyle {
    pub blur: f32,
    pub spread: i32,
    pub offset: (i32, i32),
    pub color: Rgba,
    pub radii: [f32; 4],
}

impl ShadowStyle {
    /// Popups and menus: σ 12, 4 px down, black at 40 %.
    pub const POPUP: ShadowStyle = ShadowStyle {
        blur: 12.0,
        spread: 0,
        offset: (0, 4),
        color: Rgba::rgba(0, 0, 0, 102),
        radii: [8.0; 4],
    };

    /// A floating bar of corner `radius`: the popups' shadow, a little tighter and closer, as
    /// the bar is always on screen.
    pub fn bar(radius: f32) -> ShadowStyle {
        ShadowStyle {
            blur: 8.0,
            offset: (0, 2),
            radii: [radius; 4],
            ..ShadowStyle::POPUP
        }
    }

    /// Toasts: σ 8.
    pub const TOAST: ShadowStyle = ShadowStyle {
        blur: 8.0,
        ..ShadowStyle::POPUP
    };
}

/// What a surface is and how it behaves (02 §7.1).
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceSpec {
    pub band: Band,
    /// The output it is on, by name.
    pub output: String,
    pub place: Place,
    pub keyboard: KeyboardMode,
    pub dismiss: Dismiss,
    /// Whether it takes the pointer; `false`: the pointer passes through (tooltips).
    pub input: bool,
    pub shadow: Option<ShadowStyle>,
    /// The surface it belongs to: a submenu's menu, a tooltip's surface. Closing a surface closes
    /// what belongs to it.
    pub parent: Option<ShellId>,
    /// How it opens (a fade and a slide); closing is immediate.
    pub animation: Option<Transition>,
    /// What the effects rules call it (`[panel.effects.<kind>]`, `[[panel_rule]]`): derived from
    /// the band by the constructors, refined by whoever opens a named popup, a menu or a tooltip
    /// ([`PopupId::kind`](super::component::PopupId::kind)). The wallpaper band has no kind
    /// (nothing is behind it) and [`PanelKind::Popup`] stands here, unused.
    pub kind: PanelKind,
    /// The card's corner radii (top-left, top-right, bottom-right, bottom-left; logical pixels):
    /// the shape of the blurred backdrop. The shadow style's radii for what casts one, 0 for the
    /// bar and what covers the output.
    pub corner_radii: [f32; 4],
}

impl SurfaceSpec {
    /// A surface of `band` on `output` placed as `place`, taking the pointer and not the keyboard,
    /// closed by an outside click, without shadow, parent or animation.
    pub fn new(band: Band, output: &str, place: Place) -> SurfaceSpec {
        SurfaceSpec {
            band,
            output: output.to_owned(),
            place,
            keyboard: KeyboardMode::None,
            dismiss: Dismiss::Outside,
            input: true,
            shadow: None,
            parent: None,
            animation: None,
            kind: match band {
                Band::Bar => PanelKind::Bar,
                Band::Toast => PanelKind::Toast,
                Band::Secure => PanelKind::Lock,
                Band::Popup | Band::Wallpaper => PanelKind::Popup,
            },
            corner_radii: match band {
                Band::Popup | Band::Toast => ShadowStyle::POPUP.radii,
                Band::Bar | Band::Wallpaper | Band::Secure => [0.0; 4],
            },
        }
    }

    /// The bar of `output`.
    pub fn bar(output: &str) -> SurfaceSpec {
        SurfaceSpec {
            dismiss: Dismiss::Explicit,
            ..SurfaceSpec::new(Band::Bar, output, Place::BarStrip)
        }
    }

    /// The wallpaper of `output`.
    pub fn wallpaper(output: &str) -> SurfaceSpec {
        SurfaceSpec {
            dismiss: Dismiss::Explicit,
            ..SurfaceSpec::new(Band::Wallpaper, output, Place::Cover)
        }
    }

    /// A menu level (02 §7.5, KIT.11) on `output` placed as `place`: a popup that takes the
    /// keyboard as it opens, with the popups' shadow. Its kind is `task_menu` until the opener of
    /// the menu says otherwise ([`ShellHost::open`] hands a submenu its parent's). A root menu (no `parent`, or the popup it
    /// was opened from) fades in; a submenu (`parent`: the menu level it opens from) appears at
    /// once, as KDE's do.
    pub fn menu(output: &str, place: Place, parent: Option<ShellId>, submenu: bool) -> SurfaceSpec {
        SurfaceSpec {
            keyboard: KeyboardMode::OnOpen,
            shadow: Some(ShadowStyle::POPUP),
            parent,
            animation: (!submenu).then_some(Transition::POPUP),
            kind: PanelKind::TaskMenu,
            ..SurfaceSpec::new(Band::Popup, output, place)
        }
    }

    /// The tooltip of a widget of `parent` at `anchor` (output-local) on `output` (02 §7.6): 5 px
    /// from it on its `edge` side (a bar item's lands 5 px from the bar, away from the output's
    /// edge: [`Edge::away_from`]), taking neither the pointer nor the keyboard, without a shadow.
    pub fn tooltip(output: &str, anchor: Rect, parent: ShellId, edge: Edge) -> SurfaceSpec {
        SurfaceSpec {
            input: false,
            parent: Some(parent),
            kind: PanelKind::Tooltip,
            ..SurfaceSpec::new(
                Band::Popup,
                output,
                Place::Anchored {
                    anchor,
                    edge,
                    gap: 5,
                    align: CrossAlign::Centre,
                },
            )
        }
    }

    /// Whether it is a tooltip: a popup-band surface of another surface that takes no input,
    /// stacked in front of every other popup.
    pub fn is_tooltip(&self) -> bool {
        self.band == Band::Popup && !self.input && self.parent.is_some()
    }
}

/// What a surface shows that depends on the wall clock (A15), asked after each paint: whether it
/// shows seconds, and the earliest instant (Unix ms) something it shows changes before the next
/// minute (an age turning from `1m` to `2m`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WallWants {
    pub seconds: bool,
    pub at_unix_ms: Option<i64>,
}

impl WallWants {
    /// Both wishes together: seconds when either wants them, the earlier instant.
    pub fn merge(self, other: WallWants) -> WallWants {
        WallWants {
            seconds: self.seconds || other.seconds,
            at_unix_ms: match (self.at_unix_ms, other.at_unix_ms) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            },
        }
    }
}

/// What fills the host's surfaces: the panel's components (CMP), one implementation for the whole
/// panel that dispatches on the id. Every method is asked lazily, when the host lays out or
/// paints the surface.
pub trait ShellSource {
    /// The card's size for its host output (the host cuts it to the room its placement has).
    fn size(&self, id: ShellId, cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical>;

    /// The surface's frame at `size`.
    fn layout(&self, id: ShellId, size: Size<i32, Logical>, cx: &mut LayoutCx<'_, '_>) -> Frame;

    /// Bumped by the owner whenever what `layout` reads, other than the widget state, changed.
    fn revision(&self, id: ShellId) -> u64;

    /// The picture of a `Prim::Thumb` (hover previews), a live thumbnail of `capture`'s; never
    /// asked in captures.
    fn thumbnail<'a>(&'a self, _key: ThumbKey, _capture: &'a crate::capture::CaptureState) -> Option<ThumbImage<'a>> {
        None
    }

    /// The next monotonic instant the surface's content changes by itself (a toast's line
    /// stepping a pixel, a ring), or `None`; asked after every paint (02 §10.3).
    fn next_change(&self, _id: ShellId, _now: Duration, _scale: f64) -> Option<Duration> {
        None
    }

    /// What the surface shows of the wall clock (A15); asked after every paint.
    fn wall_wants(&self, _id: ShellId, _now: &WallTime) -> WallWants {
        WallWants::default()
    }

    /// What of surface `id` screen captures must not show ([`Veil`]): the notifications and the
    /// hover preview of a window marked "no screen cast" ([`crate::capture::shield`]). Asked by a
    /// capture's list only, each time it paints the surface; the display shows everything.
    fn veil(&self, _id: ShellId) -> Veil {
        Veil::None
    }

    /// The anchors of surface `id` (A13, 04 §2.2): its widgets and itself by their stable keys,
    /// with the text they show and the states only the owner knows. Asked when a test reads
    /// them, never while painting.
    fn anchors(&self, _id: ShellId) -> Vec<AnchorSpec> {
        Vec::new()
    }
}

/// The parts of a shell surface that a screen capture paints opaque black instead of what they
/// show ([`ShellSource::veil`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Veil {
    /// Nothing: the capture shows the surface as the display does.
    #[default]
    None,
    /// The whole card (a toast of a shielded window's application).
    All,
    /// These widgets, each where the surface's frame draws it (a card of the notification
    /// history, a tile of the hover preview). One the frame does not draw veils nothing.
    Widgets(Vec<WidgetId>),
}

/// The source while no component fills the surfaces: every card empty, so the host draws only
/// its own parts (the bar's strip, the wallpaper's backdrop). The components fill them since
/// CMP.1; a test or preview may still stand it in.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NoContent;

impl ShellSource for NoContent {
    fn size(&self, _id: ShellId, _cx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        Size::default()
    }

    fn layout(&self, _id: ShellId, size: Size<i32, Logical>, _cx: &mut LayoutCx<'_, '_>) -> Frame {
        Frame::new(size)
    }

    fn revision(&self, _id: ShellId) -> u64 {
        0
    }
}

/// What the user did to a widget of a shell surface (CMP's `PanelActivation`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ShellActivation {
    /// On release over the widget the button went down on.
    Click {
        button: MouseButton,
        double: bool,
    },
    /// Enter or Space on the focused widget.
    Key(Activation),
    Wheel {
        dx: f64,
        dy: f64,
        v120: Option<i32>,
    },
    /// Widget-local logical pixels.
    DragStart {
        x: f64,
        y: f64,
    },
    DragMove {
        x: f64,
        y: f64,
    },
    DragEnd,
    /// After the widget's hover delay (02 §9.3).
    HoverEnter,
    HoverLeave,
}

/// The mouse buttons shell surfaces act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

/// What an output is showing, for [`Visible`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputView {
    /// Switched on (DPMS).
    pub lit: bool,
    /// A fullscreen window is shown on it.
    pub fullscreen: bool,
    /// The session is locked.
    pub locked: bool,
}

impl Default for OutputView {
    fn default() -> OutputView {
        OutputView {
            lit: true,
            fullscreen: false,
            locked: false,
        }
    }
}

/// Which bands show on an output (02 §7.8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Visible {
    pub wallpaper: bool,
    pub bar: bool,
    pub toast: bool,
    pub popup: bool,
    pub secure: bool,
}

impl Visible {
    /// The bands `view` shows: everything but the secure band normally; only the popup band over
    /// a fullscreen window; only the secure band while locked; nothing while off.
    pub fn of(view: OutputView) -> Visible {
        let normal = view.lit && !view.locked && !view.fullscreen;
        Visible {
            wallpaper: normal,
            bar: normal,
            toast: normal,
            popup: view.lit && !view.locked,
            secure: view.lit && view.locked,
        }
    }

    /// Whether `band` shows.
    pub fn band(&self, band: Band) -> bool {
        match band {
            Band::Wallpaper => self.wallpaper,
            Band::Bar => self.bar,
            Band::Toast => self.toast,
            Band::Popup => self.popup,
            Band::Secure => self.secure,
        }
    }
}

/// What a layout was made from: the surface is laid out again when any of it changes.
#[derive(Clone, Debug, PartialEq)]
struct LayoutKey {
    revision: u64,
    /// The panel theme's and the decorations' generations (colours, fonts).
    theme: u64,
    fonts: u64,
    /// The host output's logical size, its scale (1/1000) and the bar's strip on it.
    host: Size<i32, Logical>,
    scale: u32,
    bar: Option<Rect>,
    /// The bar's own shape as drawn (it moves while the bar flattens), for the bar.
    shape: Option<BarShape>,
    state: WidgetState,
}

/// A surface's frame as last laid out.
#[derive(Debug)]
struct Laid {
    frame: Frame,
    key: LayoutKey,
    /// Counts layouts, so a paint knows whether it paints a new one.
    serial: u64,
}

/// One shell surface.
struct Surface {
    spec: SurfaceSpec,
    /// The monotonic time it opened (its open transition runs from here).
    opened: Duration,
    state: WidgetState,
    laid: Option<Laid>,
    /// Laid out again at its next use, whatever its key says.
    stale: bool,
    /// Where it was last placed (output-local logical).
    rect: Option<Rect>,
    painters: PainterSet,
    /// The layout serial and scale (1/1000) it was last painted with, for the `rasters` counter.
    painted: Option<(u64, u32)>,
    /// The instant its source said its content changes by itself: laid out again from then on.
    due: Option<Duration>,
    /// Cleared when it closes: its keyboard focus is dead then ([`focus::ShellFocus`]).
    alive: Arc<AtomicBool>,
    /// What the effects rules made of it, as of the rules' generation ([`ShellHost::effects`]).
    fx: Option<SurfaceEffects>,
    /// The owner of its blur backdrop: stable for the surface's life, so the backdrop keeps its
    /// element, its damage and its cached picture from frame to frame.
    backdrop: Id,
    /// The owners of the black rectangles captures paint over it ([`Veil`]), by their order: as
    /// stable as the backdrop's, so a capture that keeps showing one damages nothing.
    veils: Vec<Id>,
}

/// What the effects rules give one panel surface (contract §6.3): the stored result of
/// [`ShellHost::effects`], current for one [`PanelRules::generation`] and one subject.
#[derive(Clone, Debug, PartialEq)]
pub struct SurfaceEffects {
    /// The kind the surface was resolved as.
    pub kind: PanelKind,
    /// The 1-based indexes (file order) of the `[[panel_rule]]`s that matched.
    pub matched: Vec<u32>,
    /// Opacity and blur as the rules left them: `resolved.opacity_for(true, false)` is the
    /// multiplier of the whole surface ([`SurfaceEffects::opacity`]).
    pub resolved: Resolved,
    /// Every blur parameter, the rules' fields laid over `[blur]`.
    pub blur: BlurParams,
    /// The rules' generation it was made under.
    generation: u64,
    /// The subject hash it was made from (with the kind, which `[panel.effects]` reads even when
    /// no rule does).
    hash: u64,
}

impl SurfaceEffects {
    /// The multiplier of the surface's alpha, 0.1 ..= 1.0; the open transition's factor comes
    /// on top ([`PaintCx::opacity`](crate::ui::kit::paint::PaintCx::opacity)).
    pub fn opacity(&self) -> f32 {
        self.resolved.opacity_for(true, false)
    }

    /// Whether the rules switch blur on for the surface: a `[panel.effects]` table or a
    /// `[[panel_rule]]` with `blur = true`. Never for the lock screen (the engine clears it).
    pub fn blurred(&self) -> bool {
        self.resolved.blur == BlurMode::On
    }
}

impl fmt::Debug for Surface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Surface")
            .field("spec", &self.spec)
            .field("rect", &self.rect)
            .field("stale", &self.stale)
            .finish_non_exhaustive()
    }
}

/// What the host knows of an output.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct HostOutput {
    /// Logical size.
    size: Size<i32, Logical>,
    /// Its own scale (a capture at another scale lays out for this one).
    scale: f64,
    view: OutputView,
}

/// A panel element as a display frame drew it, for the frame's damage (`last_damage`).
#[derive(Clone, Debug, PartialEq)]
struct Drawn {
    id: Id,
    commit: CommitCounter,
    geometry: Rectangle<i32, Physical>,
}

/// What the host keeps of an output's display frames.
#[derive(Debug, Default)]
struct Frames {
    /// The panel elements of the frame being built.
    current: Vec<Drawn>,
    /// Those of the last frame.
    last: Vec<Drawn>,
    /// The output's scale the current frame is drawn at.
    scale: f64,
    /// The earliest instant a visible surface wants a frame at (02 §10.2).
    wish: Option<Duration>,
    /// Whether the last display frame held a secure-band surface (A10).
    secure: bool,
}

/// The panel's non-modal host (see the module documentation).
pub struct ShellHost {
    next_id: u64,
    surfaces: BTreeMap<ShellId, Surface>,
    outputs: BTreeMap<String, HostOutput>,
    frames: BTreeMap<String, Frames>,
    measure: MeasureCache,
    layouts: u64,
    events: Vec<(ShellId, WidgetId, ShellActivation)>,
    keys: Vec<(ShellId, UiKey)>,
    dismissed: Vec<ShellId>,
    /// Outputs to repaint, for [`Skarn::panel_host_flush`].
    repaint: BTreeSet<String>,
    /// Pinged when there is something to flush (the event loop runs the flush next).
    wake: Option<Ping>,
    /// The host's own timer (frame wishes further than a frame away), see [`timers`].
    timer: timers::HostTimer,
    /// The seat on the surfaces: presses, drags, hover, the keyboard ([`input`], [`focus`]).
    pub(crate) input: input::HostInput,
    /// What surfaces are resolved against ([`ShellHost::set_effects`]).
    rules: PanelRules,
    /// How many surface resolutions the host ran, for the tests: a hover or a repaint must not
    /// run the engine.
    resolutions: u64,
    /// Each output's bar: how flat and how shown it is ([`react`]).
    react: BTreeMap<String, BarReact>,
    /// What the bars read of `[panel]`.
    react_settings: ReactSettings,
    /// The timer of a running hide delay, and when it fires.
    pub(crate) react_timer: Option<(smithay::reexports::calloop::RegistrationToken, Duration)>,
}

impl Default for ShellHost {
    fn default() -> ShellHost {
        ShellHost {
            next_id: 0,
            surfaces: BTreeMap::new(),
            outputs: BTreeMap::new(),
            frames: BTreeMap::new(),
            measure: MeasureCache::default(),
            layouts: 0,
            events: Vec::new(),
            keys: Vec::new(),
            dismissed: Vec::new(),
            repaint: BTreeSet::new(),
            wake: None,
            timer: timers::HostTimer::default(),
            input: input::HostInput::default(),
            rules: PanelRules::none(),
            resolutions: 0,
            react: BTreeMap::new(),
            react_settings: ReactSettings::default(),
            react_timer: None,
        }
    }
}

impl fmt::Debug for ShellHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellHost")
            .field("surfaces", &self.surfaces)
            .field("outputs", &self.outputs)
            .field("repaint", &self.repaint)
            .finish_non_exhaustive()
    }
}

/// The widget ids of what the host draws itself.
const STRIP: WidgetId = widget_id("shell/bar/strip");
const DESKTOP: WidgetId = widget_id("shell/wallpaper/desktop");

impl ShellHost {
    /// An empty host.
    pub fn new() -> ShellHost {
        ShellHost::default()
    }

    /// Opens a surface as `spec` says at monotonic time `now`. One that opens `OnOpen` takes the
    /// keyboard as soon as the seat is free ([`focus`]).
    pub fn open(&mut self, mut spec: SurfaceSpec, now: Duration) -> ShellId {
        // A submenu is a menu of its parent's kind (the tray's, the task bar's).
        if spec.kind == PanelKind::TaskMenu {
            if let Some(parent) = spec.parent.and_then(|parent| self.surfaces.get(&parent)) {
                if matches!(parent.spec.kind, PanelKind::TaskMenu | PanelKind::TrayMenu) {
                    spec.kind = parent.spec.kind;
                }
            }
        }
        self.next_id += 1;
        let id = ShellId(self.next_id);
        // A submenu of a menu that has the keyboard (or is about to) takes it by being where the
        // keys go ([`ShellHost::key_target`]): the keyboard stays with the chain, and goes back to
        // the menu under it when the submenu closes.
        let in_keyed_chain = spec.parent.is_some_and(|parent| self.leads_to_keys(parent));
        if spec.keyboard == KeyboardMode::OnOpen && !in_keyed_chain {
            self.input.wish = Some(id);
        }
        self.mark(&spec.output, spec.band);
        self.surfaces.insert(
            id,
            Surface {
                spec,
                opened: now,
                state: WidgetState::default(),
                laid: None,
                stale: true,
                rect: None,
                painters: PainterSet::new(),
                painted: None,
                due: None,
                alive: Arc::new(AtomicBool::new(true)),
                fx: None,
                backdrop: Id::new(),
                veils: Vec::new(),
            },
        );
        self.resolve(id);
        id
    }

    /// Closes `id` and what belongs to it; what belongs to it is reported in
    /// [`ShellHost::dismissed`] (its owner closed `id` itself).
    pub fn close(&mut self, id: ShellId) {
        self.close_tree(id, false);
    }

    /// Closes `id` and what belongs to it, children first, latest first; reports all of them when
    /// `report_root`, else only the children.
    fn close_tree(&mut self, id: ShellId, report_root: bool) {
        let children: Vec<ShellId> = self
            .surfaces
            .iter()
            .filter(|(_, surface)| surface.spec.parent == Some(id))
            .map(|(child, _)| *child)
            .rev()
            .collect();
        for child in children {
            self.close_tree(child, true);
        }
        if let Some(surface) = self.surfaces.remove(&id) {
            surface.alive.store(false, Ordering::Relaxed);
            self.input_closed(id);
            self.mark(&surface.spec.output, surface.spec.band);
            if report_root {
                self.dismissed.push(id);
            }
        }
    }

    /// Closes surfaces the host decides to close (the lock, a dialog, an output gone), each
    /// reported in [`ShellHost::dismissed`].
    fn dismiss_where(&mut self, mut which: impl FnMut(&SurfaceSpec) -> bool) {
        let roots: Vec<ShellId> = self
            .surfaces
            .iter()
            .filter(|(_, surface)| which(&surface.spec))
            .map(|(id, _)| *id)
            .rev()
            .collect();
        for id in roots {
            self.close_tree(id, true);
        }
    }

    /// Closes every popup chain (on `output`, or on every output), reported in
    /// [`ShellHost::dismissed`]: the session locked, a modal dialog opened (KR-21).
    pub fn dismiss_chains(&mut self, output: Option<&str>) {
        self.dismiss_where(|spec| spec.band == Band::Popup && output.map_or(true, |output| spec.output == output));
    }

    /// Closes everything on `output` (it went away), reported in [`ShellHost::dismissed`].
    pub fn dismiss_output(&mut self, output: &str) {
        self.dismiss_where(|spec| spec.output == output);
        self.outputs.remove(output);
        self.react.remove(output);
        self.frames.remove(output);
        self.repaint.remove(output);
    }

    /// Closes every surface (the panel was turned off), reported in [`ShellHost::dismissed`].
    pub fn dismiss_all(&mut self) {
        self.dismiss_where(|_| true);
    }

    /// Changes `id`'s spec (a popup following its button, a toast's new place).
    pub fn update(&mut self, id: ShellId, f: impl FnOnce(&mut SurfaceSpec)) {
        let Some(surface) = self.surfaces.get_mut(&id) else {
            return;
        };
        let before = (surface.spec.output.clone(), surface.spec.band);
        f(&mut surface.spec);
        surface.stale = true;
        let after = (surface.spec.output.clone(), surface.spec.band);
        self.mark(&before.0, before.1);
        self.mark(&after.0, after.1);
        // Its kind or its output may be another now.
        self.resolve(id);
    }

    /// Lays `id` out again at its next use.
    pub fn invalidate(&mut self, id: ShellId) {
        let Some(surface) = self.surfaces.get_mut(&id) else {
            return;
        };
        surface.stale = true;
        let (output, band) = (surface.spec.output.clone(), surface.spec.band);
        self.mark(&output, band);
    }

    /// Lays every surface out again (the fonts arrived, the theme or the clock changed).
    pub fn invalidate_all(&mut self) {
        let ids: Vec<ShellId> = self.surfaces.keys().copied().collect();
        for id in ids {
            self.invalidate(id);
        }
    }

    /// `id`'s widget state.
    pub fn state(&self, id: ShellId) -> Option<&WidgetState> {
        self.surfaces.get(&id).map(|surface| &surface.state)
    }

    /// `id`'s widget state, for its owner to change (focus, scroll): its output is repainted, and
    /// the surface laid out again if the state differs.
    pub fn state_mut(&mut self, id: ShellId) -> Option<&mut WidgetState> {
        let (output, band) = {
            let surface = self.surfaces.get(&id)?;
            (surface.spec.output.clone(), surface.spec.band)
        };
        self.mark(&output, band);
        self.surfaces.get_mut(&id).map(|surface| &mut surface.state)
    }

    /// `id`'s spec.
    pub fn spec(&self, id: ShellId) -> Option<&SurfaceSpec> {
        self.surfaces.get(&id).map(|surface| &surface.spec)
    }

    /// What the effects rules give `id` (contract §6.3), always current: a surface is resolved as
    /// it opens, when its spec changes ([`ShellHost::update`]) and when the compositor hands the
    /// host new rules ([`ShellHost::set_effects`]). `None` for the wallpaper, which has no kind,
    /// and for a surface that is gone. This is what panel blur (EFX.10) reads: [`SurfaceEffects::
    /// blurred`], [`SurfaceEffects::blur`], with the card's radii in [`SurfaceSpec::corner_radii`].
    pub fn effects(&self, id: ShellId) -> Option<&SurfaceEffects> {
        self.surfaces.get(&id)?.fx.as_ref()
    }

    /// The alpha multiplier the rules give `id`: 1.0 for what they do not touch.
    pub(crate) fn opacity(&self, id: ShellId) -> f32 {
        self.effects(id).map_or(1.0, SurfaceEffects::opacity)
    }

    /// Hands the host the rules of a new [`Effects::generation`](crate::effects::Effects::generation)
    /// (every config apply): every surface is resolved again, and the outputs of those whose
    /// result changed are repainted, the others not. Nothing else runs the engine: painting
    /// reads the stored results.
    pub fn set_effects(&mut self, rules: PanelRules) {
        self.rules = rules;
        let ids: Vec<ShellId> = self.surfaces.keys().copied().collect();
        for id in ids {
            self.resolve(id);
        }
    }

    /// How many surface resolutions the host ran (for the tests).
    #[cfg(test)]
    pub(crate) fn resolutions(&self) -> u64 {
        self.resolutions
    }

    /// Resolves `id` if what its result was made from changed: the rules' generation, its kind,
    /// or the facts the rules read of it (its output). Marks its output for a repaint when the
    /// result changed.
    fn resolve(&mut self, id: ShellId) {
        let Some(surface) = self.surfaces.get(&id) else {
            return;
        };
        let Some(subject) = crate::effects::subject::panel_subject(&surface.spec) else {
            return;
        };
        let (generation, hash) = (self.rules.generation(), self.rules.rules().panel_hash(&subject));
        let current = |fx: &SurfaceEffects| fx.generation == generation && fx.kind == subject.kind && fx.hash == hash;
        if surface.fx.as_ref().is_some_and(current) {
            return;
        }
        let resolution = self.rules.resolve(&subject);
        self.resolutions += 1;
        let resolved = resolution.resolved();
        let fx = SurfaceEffects {
            kind: subject.kind,
            matched: resolution.matched,
            resolved,
            blur: resolved.look.over(self.rules.blur()),
            generation,
            hash,
        };
        let surface = self.surfaces.get_mut(&id).expect("looked up above");
        let changed = surface
            .fx
            .as_ref()
            .map_or(Resolved::NONE != fx.resolved, |old| old.resolved != fx.resolved || old.blur != fx.blur);
        surface.fx = Some(fx);
        if changed {
            let (output, band) = (surface.spec.output.clone(), surface.spec.band);
            self.mark(&output, band);
        }
    }

    /// Where `id` was last placed (output-local logical).
    pub fn rect(&self, id: ShellId) -> Option<Rect> {
        self.surfaces.get(&id).and_then(|surface| surface.rect)
    }

    /// `id`'s frame as last laid out.
    pub fn frame(&self, id: ShellId) -> Option<&Frame> {
        self.surfaces.get(&id)?.laid.as_ref().map(|laid| &laid.frame)
    }

    /// What input did to widgets since the last call, in the order it happened, across every
    /// surface: a surface's owner drains it after each input event (`panel_apply`). It may name
    /// a surface that closed after it was queued (a drag's `DragEnd` is queued as its surface
    /// closes): the owner drops those.
    pub fn take_events(&mut self) -> Vec<(ShellId, WidgetId, ShellActivation)> {
        std::mem::take(&mut self.events)
    }

    /// Keys the kit's navigation did not use, for the focused surface's owner (KIT.8).
    pub fn take_keys(&mut self) -> Vec<(ShellId, UiKey)> {
        std::mem::take(&mut self.keys)
    }

    /// Surfaces the host closed since the last call (a chain the lock or a dialog closed, an
    /// output gone, the panel off, children of a surface its owner closed).
    pub fn dismissed(&mut self) -> Vec<ShellId> {
        std::mem::take(&mut self.dismissed)
    }

    /// Asks the event loop to flush the host soon (a hook saw a change the panel's components
    /// draw from, CMP.1): the flush lets them catch up.
    pub fn wake(&self) {
        self.ping();
    }

    /// Whether a surface of `band` is open (on `output`, or anywhere).
    pub fn is_open(&self, band: Band, output: Option<&str>) -> bool {
        self.surfaces
            .values()
            .any(|surface| surface.spec.band == band && output.map_or(true, |output| surface.spec.output == output))
    }

    /// Whether any surface is open.
    pub fn is_empty(&self) -> bool {
        self.surfaces.is_empty()
    }

    /// The open surfaces, in opening order.
    pub fn ids(&self) -> impl Iterator<Item = ShellId> + '_ {
        self.surfaces.keys().copied()
    }

    /// The bar of `output`, if it has one.
    pub fn bar(&self, output: &str) -> Option<ShellId> {
        self.find(Band::Bar, output)
    }

    /// Whether `id` is a bar.
    pub fn bar_surface(&self, id: ShellId) -> bool {
        self.surfaces
            .get(&id)
            .is_some_and(|surface| surface.spec.band == Band::Bar)
    }

    /// The wallpaper surface of `output`, if it has one.
    pub fn wallpaper(&self, output: &str) -> Option<ShellId> {
        self.find(Band::Wallpaper, output)
    }

    fn find(&self, band: Band, output: &str) -> Option<ShellId> {
        self.surfaces
            .iter()
            .find(|(_, surface)| surface.spec.band == band && surface.spec.output == output)
            .map(|(id, _)| *id)
    }

    /// Where the keys of `holder`, the surface with the keyboard, go (KIT.11): down its chain to
    /// the latest surface of each level that took the keyboard as it opened, so a submenu gets
    /// the keys of the menu it opened from while it is open, and the menu gets them back once it
    /// closes, without the keyboard focus moving.
    pub(crate) fn key_target(&self, holder: ShellId) -> ShellId {
        let mut target = holder;
        while let Some(child) = self
            .surfaces
            .iter()
            .rev()
            .find(|(_, surface)| surface.spec.parent == Some(target) && surface.spec.keyboard == KeyboardMode::OnOpen)
            .map(|(id, _)| *id)
        {
            target = child;
        }
        target
    }

    /// Whether `id` has the keyboard (or asked for it) or is where its holder's keys go, through
    /// surfaces that took the keyboard as they opened.
    fn leads_to_keys(&self, mut id: ShellId) -> bool {
        let holder = self.input.keyboard.as_ref().map(|hold| hold.id);
        loop {
            if Some(id) == holder || Some(id) == self.input.wish {
                return true;
            }
            match self.surfaces.get(&id) {
                Some(surface) if surface.spec.keyboard == KeyboardMode::OnOpen => match surface.spec.parent {
                    Some(parent) => id = parent,
                    None => return false,
                },
                _ => return false,
            }
        }
    }

    /// Whether `output`'s last display frame held a secure-band surface: a lock counts that
    /// output as locked once it presented one (A10, `lock_ready`).
    pub fn secure_drawn(&self, output: &str) -> bool {
        self.frames.get(output).is_some_and(|frames| frames.secure)
    }

    /// The bands `output` shows, as last seen (everything but the secure band before that).
    pub fn visible(&self, output: &str) -> Visible {
        Visible::of(self.outputs.get(output).map(|known| known.view).unwrap_or_default())
    }

    /// Records what `output` is and shows.
    pub fn set_output(&mut self, output: &str, size: Size<i32, Logical>, scale: f64, view: OutputView) {
        let known = HostOutput { size, scale, view };
        let before = self.outputs.insert(output.to_owned(), known);
        if before.is_some_and(|before| before.view != view && Visible::of(before.view) != Visible::of(view)) {
            // Bands that come back are drawn again.
            self.repaint.insert(output.to_owned());
        }
    }

    /// The earliest monotonic instant a visible surface of `output` wanted a frame at, as its
    /// last display frame found.
    pub fn wish(&self, output: &str) -> Option<Duration> {
        self.frames.get(output).and_then(|frames| frames.wish)
    }

    /// Whether an output is marked for a repaint that has not been taken yet.
    pub(crate) fn repaints_pending(&self) -> bool {
        !self.repaint.is_empty()
    }

    /// The outputs to repaint since the last call.
    pub(crate) fn take_repaints(&mut self) -> BTreeSet<String> {
        std::mem::take(&mut self.repaint)
    }

    /// Marks `output` for a repaint if `band` shows there.
    fn mark(&mut self, output: &str, band: Band) {
        let shows = self
            .outputs
            .get(output)
            .map_or(true, |known| Visible::of(known.view).band(band));
        if shows {
            self.repaint.insert(output.to_owned());
            if let Some(wake) = &self.wake {
                wake.ping();
            }
        }
    }

    /// The surfaces of `band` on `output`, back to front: in opening order (a submenu above its
    /// menu), tooltips in front.
    fn stack(&self, band: Band, output: &str) -> Vec<ShellId> {
        let mut ids: Vec<(bool, ShellId)> = self
            .surfaces
            .iter()
            .filter(|(_, surface)| surface.spec.band == band && surface.spec.output == output)
            .map(|(id, surface)| (surface.spec.is_tooltip(), *id))
            .collect();
        ids.sort();
        ids.into_iter().map(|(_, id)| id).collect()
    }

    /// The bar's strip on `output` while it shows a bar: popups keep off it.
    fn bar_strip(&self, output: &str, theme: &PanelTheme) -> Option<Rect> {
        let known = self.outputs.get(output)?;
        if !Visible::of(known.view).bar || self.bar(output).is_none() {
            return None;
        }
        let bounds = Rectangle::from_size(known.size);
        Some(self.bar_target_shape(output, theme).strip(bounds))
    }

    /// Lays `id` out if anything it is laid out from changed; false when it cannot be (its output
    /// is unknown).
    #[allow(clippy::too_many_arguments)]
    fn ensure_layout(
        &mut self,
        id: ShellId,
        source: &dyn ShellSource,
        deco: &mut Decorations,
        theme: &PanelTheme,
        now: Duration,
        stats: &mut PanelStats,
    ) -> bool {
        let Some(surface) = self.surfaces.get(&id) else {
            return false;
        };
        let Some(known) = self.outputs.get(&surface.spec.output).copied() else {
            return false;
        };
        let bar = if surface.spec.band == Band::Bar {
            None
        } else {
            self.bar_strip(&surface.spec.output, theme)
        };
        // The bar is laid out at the shape it has now, which moves while it flattens.
        let shape = self.bar_shape_at(&surface.spec.output, theme, now);
        let key = LayoutKey {
            revision: source.revision(id),
            theme: theme.generation,
            fonts: deco.generation(),
            host: known.size,
            scale: (known.scale * 1000.0).round() as u32,
            bar,
            shape: (surface.spec.band == Band::Bar).then_some(shape),
            state: surface.state.clone(),
        };
        let due = surface.due.is_some_and(|due| due <= now);
        let current = !surface.stale && !due && surface.laid.as_ref().is_some_and(|laid| laid.key == key);
        if current {
            return true;
        }
        let kit = theme.kit();
        let bounds = Rectangle::from_size(known.size);
        let mut spec = surface.spec.clone();
        let state = surface.state.clone();
        let mut measure = TextMeasure::new(deco, &mut self.measure);
        let mut cx = LayoutCx {
            theme: &kit,
            state: &state,
            measure: &mut measure,
            now,
            host: known.size,
            scale: known.scale,
        };
        let mut placed = match spec.place {
            // The bar's strip is its shape's: along the edge `[panel] position` names.
            Place::BarStrip => shape.strip(bounds),
            Place::Cover => place::place(&spec.place, known.size, bounds, bar),
            _ => {
                let asked = source.size(id, &mut cx);
                place::place(&spec.place, asked, bounds, bar)
            }
        };
        // The bar's card inside its strip, and what shapes it: the shadow and the blurred
        // backdrop follow the theme, so a reload needs no other hook.
        let corner = if spec.band == Band::Bar && shape.floating {
            placed = shape.card(placed);
            shape.corner(placed)
        } else {
            0.0
        };
        let scale = known.scale;
        let mut frame = source.layout(id, placed.size, &mut cx);
        frame.size = placed.size;
        match spec.band {
            Band::Bar if shape.floating => {
                float_backdrop(&mut frame, STRIP, theme.bar, theme.border, corner, scale);
                spec.shadow = Some(ShadowStyle::bar(corner));
                spec.corner_radii = [corner; 4];
            }
            Band::Bar => {
                backdrop(&mut frame, STRIP, theme.bar, Some((theme.border, shape.edge)));
                spec.shadow = None;
                spec.corner_radii = [0.0; 4];
            }
            Band::Wallpaper => backdrop(&mut frame, DESKTOP, theme.desktop, None),
            _ => {}
        }
        self.layouts += 1;
        stats.layouts += 1;
        let serial = self.layouts;
        let surface = self.surfaces.get_mut(&id).expect("looked up above");
        if spec.band == Band::Bar {
            (surface.spec.shadow, surface.spec.corner_radii) = (spec.shadow, spec.corner_radii);
        }
        surface.rect = Some(placed);
        surface.stale = false;
        if due {
            surface.due = None;
        }
        surface.laid = Some(Laid { frame, key, serial });
        true
    }

    /// Lays out every surface that shows and whose layout is stale (before input acts on them).
    pub(crate) fn ensure_layouts(
        &mut self,
        source: &dyn ShellSource,
        deco: &mut Decorations,
        theme: &PanelTheme,
        now: Duration,
        stats: &mut PanelStats,
    ) {
        let ids: Vec<ShellId> = self
            .surfaces
            .iter()
            .filter(|(_, surface)| self.visible(&surface.spec.output).band(surface.spec.band))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.ensure_layout(id, source, deco, theme, now, stats);
        }
    }

    /// The wall-clock wishes of every surface that shows (A15).
    pub fn wall_wants(&self, source: &dyn ShellSource, now: &WallTime) -> WallWants {
        self.surfaces
            .iter()
            .filter(|(_, surface)| self.visible(&surface.spec.output).band(surface.spec.band))
            .fold(WallWants::default(), |wants, (id, _)| {
                wants.merge(source.wall_wants(*id, now))
            })
    }

    /// A wall-clock tick (`stepped`: the time jumped, or an override was set): the surfaces that
    /// show and whose source moved on, or all that show when the time jumped, are laid out again
    /// at their next paint.
    pub fn wall_tick(&mut self, source: &dyn ShellSource, stepped: bool) {
        let changed: Vec<ShellId> = self
            .surfaces
            .iter()
            .filter(|(_, surface)| self.visible(&surface.spec.output).band(surface.spec.band))
            .filter(|(id, surface)| {
                stepped
                    || surface
                        .laid
                        .as_ref()
                        .map_or(true, |laid| laid.key.revision != source.revision(**id))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in changed {
            self.invalidate(id);
        }
    }
}

/// Puts a fill of `color` over the whole frame behind everything in it, with a 1 px line along
/// the side that faces the windows when `line` gives its colour and the output's edge the frame
/// is along (the top of a bar along the bottom, the right of one along the left): the docked
/// bar's strip and its edge, the wallpaper's backdrop. The host draws them, so the drawn strip
/// and the reserved one can never disagree (02 §8.2).
fn backdrop(frame: &mut Frame, id: WidgetId, color: Rgba, line: Option<(Rgba, super::config::PanelPosition)>) {
    use super::config::PanelPosition;
    let mut back = Frame::new(frame.size);
    let bounds = frame.bounds();
    back.fill((id, 0), bounds, color, [0.0; 4]);
    if let Some((edge, along)) = line {
        let (w, h) = (bounds.size.w, bounds.size.h);
        let (thin_w, thin_h) = (1.min(w), 1.min(h));
        let at = match along {
            PanelPosition::Bottom => rect(0, 0, w, thin_h),
            PanelPosition::Top => rect(0, h - thin_h, w, thin_h),
            PanelPosition::Left => rect(w - thin_w, 0, thin_w, h),
            PanelPosition::Right => rect(0, 0, thin_w, h),
        };
        back.fill((id, 1), at, edge, [0.0; 4]);
    }
    back.prims.append(&mut frame.prims);
    frame.prims = back.prims;
}

/// The floating bar's card: `color` rounded by `radius`, and on it a hairline of `edge` along
/// its rim. The host draws them, as it does the docked strip.
///
/// The rim is the kit's ([`rimmed_card`](crate::ui::kit::widgets::rimmed_card)): one stroke on
/// the card, a whole number of physical pixels wide at the output's `scale`, the same on every
/// side, where two nested fills left a ring of uneven width on the bare desktop, a pale seam
/// between the card and its shadow.
fn float_backdrop(frame: &mut Frame, id: WidgetId, color: Rgba, edge: Rgba, radius: f32, scale: f64) {
    let mut back = Frame::new(frame.size);
    let bounds = frame.bounds();
    crate::ui::kit::widgets::rimmed_card(&mut back, id, bounds, color, edge, radius, scale);
    back.prims.append(&mut frame.prims);
    frame.prims = back.prims;
}

// ---- the compositor's side ----------------------------------------------------------------

impl Skarn {
    /// Lays out the panel's surfaces that show and are stale, before input acts on them.
    pub(crate) fn panel_ensure_layouts(&mut self) {
        if self.panel.host.is_empty() {
            return;
        }
        let now: Duration = self.clock.now().into();
        let panel = &mut self.panel;
        let source = super::source(&panel.stand_in, &panel.ui);
        panel
            .host
            .ensure_layouts(source, &mut self.decorations, &panel.theme, now, &mut panel.stats);
    }

    /// What `output` is showing, for the host.
    pub(crate) fn panel_output_view(&self, output: &Output) -> OutputView {
        OutputView {
            lit: self.output_power(output) == crate::power::OutputPower::On,
            fullscreen: crate::shell::fullscreen_window(output).is_some(),
            locked: crate::lock::lock_view(output).is_some(),
        }
    }

    /// Tells the host what every output is and shows.
    fn panel_host_outputs(&mut self) {
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in outputs {
            let Some((size, scale)) = crate::ui::output_logical(&output) else {
                continue;
            };
            let view = self.panel_output_view(&output);
            self.panel.host.set_output(&output.name(), size, scale, view);
        }
    }

    /// Brings the rest of the compositor up to date with the host: the outputs to repaint, the
    /// wall clock's resolution and the instant it is wanted at (A15), the local offsets the
    /// raster thread answered. Runs after each change the host made (from its ping), after each
    /// display frame and from the hooks; cheap when nothing changed.
    pub fn panel_host_flush(&mut self) {
        // The keyboard moves as the host asked (also after the panel's last surface closed).
        self.panel_focus_refresh();
        if !self.panel.enabled && self.panel.host.is_empty() {
            return;
        }
        self.panel_host_outputs();
        // The bars follow the windows and the pointer (`[panel] visibility`, `reactive_maximized`).
        self.panel_react_update();
        let now: Duration = self.clock.now().into();
        if self.panel.clock.is_attached() && self.panel.clock.sync_offsets(&mut self.decorations) {
            // The local offset is known now (or changed): whatever shows the time is redrawn.
            let (host, source) = self.panel.host_and_source();
            host.wall_tick(source, true);
        }
        // The components hear what input and the hooks queued for them (CMP.1).
        self.panel_apply();
        let wall = self.panel.clock.now(now);
        let (host, source) = self.panel.host_and_source();
        let wants = host.wall_wants(source, &wall);
        self.panel.clock.set_resolution(if wants.seconds {
            crate::ui::kit::time::Resolution::Second
        } else {
            crate::ui::kit::time::Resolution::Minute
        });
        self.panel.clock.want_at(wants.at_unix_ms);
        let repaint = self.panel.host.take_repaints();
        if repaint.is_empty() {
            return;
        }
        let outputs: Vec<Output> = self
            .space
            .outputs()
            .filter(|output| repaint.contains(&output.name()))
            .cloned()
            .collect();
        for output in outputs {
            self.schedule_repaint_output(&output);
        }
    }

    /// The panel was switched on (at start or by a reload): the theme, the wall clock, the
    /// wake-ups, and a bar and a wallpaper on the outputs that get them.
    fn panel_host_start(&mut self) {
        self.panel_host_theme();
        self.panel_attach_timers();
        self.panel_host_sync_surfaces();
        self.schedule_repaint_all();
        self.panel_host_flush();
    }

    /// The panel was switched off: every surface closes, the clock stops.
    fn panel_host_stop(&mut self) {
        self.panel.host.dismiss_all();
        self.panel_zone_sync();
        self.panel_detach_timers();
        self.schedule_repaint_all();
    }

    /// Rebuilds the panel's theme from `[decorations]` and `[panel]`, moving its generation when
    /// anything drawn from it changed.
    fn panel_host_theme(&mut self) {
        let generation = self.panel.theme.generation + 1;
        let theme = super::theme::PanelTheme::from_config(&self.config.decorations, &self.panel.config, generation)
            .with_shadows(self.config.shadows.panel_look());
        if theme.differs(&self.panel.theme) {
            // The bar moved to another edge: what is open was placed beside the old one.
            if theme.bar_edge != self.panel.theme.bar_edge {
                self.panel.host.end_drag();
                self.panel.host.dismiss_chains(None);
            }
            self.panel.theme = theme;
            self.panel.host.invalidate_all();
        }
    }

    /// Opens the bars and wallpapers the outputs should have and closes those they should not;
    /// the windows' work area follows the bars (KIT.9).
    fn panel_host_sync_surfaces(&mut self) {
        let now: Duration = self.clock.now().into();
        let outputs: Vec<String> = self.space.outputs().map(|output| output.name()).collect();
        let bars = self.panel.enabled;
        let wallpaper = self.panel.enabled && self.panel.config.wallpaper.enable;
        let host = &mut self.panel.host;
        for name in &outputs {
            let want_bar = bars && self.panel.config.outputs.includes(name);
            match (host.bar(name), want_bar) {
                (None, true) => {
                    host.open(SurfaceSpec::bar(name), now);
                }
                (Some(id), false) => host.close_tree(id, true),
                _ => {}
            }
            match (host.wallpaper(name), wallpaper) {
                (None, true) => {
                    host.open(SurfaceSpec::wallpaper(name), now);
                }
                (Some(id), false) => host.close_tree(id, true),
                _ => {}
            }
        }
        self.panel_zone_sync();
    }

    /// The body of `on_panel_config_changed` for the host: the surfaces, the theme and the clock.
    pub(crate) fn panel_host_config_changed(&mut self, diff: &super::config::PanelConfigDiff) {
        match diff.enabled {
            Some(true) => return self.panel_host_start(),
            Some(false) => return self.panel_host_stop(),
            None => {}
        }
        if !self.panel.enabled {
            return;
        }
        if diff.layout || diff.theme || diff.effects {
            self.panel_host_theme();
        }
        if diff.layout {
            self.panel_host_sync_surfaces();
            self.panel_react_update();
        }
        if diff.layout || diff.clock {
            // A new height moves every placement; a new clock format changes the bar.
            self.panel.host.invalidate_all();
        }
        self.panel_host_flush();
    }

    /// The body of `on_output_added` for the host: its bar and wallpaper.
    pub(crate) fn panel_host_output_added(&mut self, _output: &Output) {
        if !self.panel.enabled {
            return;
        }
        self.panel_host_sync_surfaces();
        self.panel_host_flush();
    }

    /// The body of `on_output_removed` for the host: what was on it closes, reported.
    pub(crate) fn panel_host_output_removed(&mut self, output: &Output) {
        if self.panel.host.is_empty() {
            return;
        }
        self.panel.host.dismiss_output(&output.name());
        self.panel_host_flush();
    }

    /// The body of `on_output_power_changed` for the host: an output that comes back on is drawn
    /// again, and the clock follows what now shows.
    pub(crate) fn panel_host_power_changed(&mut self, _output: &Output) {
        if self.panel.host.is_empty() {
            return;
        }
        self.panel_host_flush();
    }

    /// The body of `on_lock_changed` for the host: popups close as the session locks (KR-21);
    /// the secure band shows instead of everything else.
    pub(crate) fn panel_host_lock_changed(&mut self, locked: bool) {
        if self.panel.host.is_empty() {
            return;
        }
        if locked {
            self.panel.host.end_drag();
            self.panel.host.dismiss_chains(None);
        }
        self.panel.host.invalidate_all();
        self.panel_host_flush();
    }

    /// The body of `on_modal_changed` for the host: a modal dialog closes the popup chains first
    /// (KR-21), so its session records the window, not a popup, as the focus to give back.
    pub(crate) fn panel_host_modal_changed(&mut self, modal: bool) {
        if modal && !self.panel.host.is_empty() {
            self.panel.host.end_drag();
            self.panel.host.dismiss_chains(None);
            self.panel_host_flush();
        }
    }
}
