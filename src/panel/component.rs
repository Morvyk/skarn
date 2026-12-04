//! The component framework (03 §5.3, contract §1.6): what a panel component is, what it asks
//! for, and [`PanelUi`], the set of them that fills the host's surfaces.
//!
//! # Components
//!
//! A [`Component`] owns one item of the bar ([`Slot`]) and whatever that item opens: its popup
//! ([`PanelPopup`]), a menu. It draws from what it keeps and from the [`World`]: the wall time,
//! the panel's theme and config, and the compositor's facts ([`DeskView`]); what it reads of the
//! helper's model it copies when the model changes ([`Component::model_changed`]), because the
//! host lays surfaces out through `&self` of one [`ShellSource`] that cannot reach the panel
//! core. It never has effects: what the user did comes to it as a [`PanelActivation`], and what
//! should happen goes back as [`Intent`]s, which only [`Skarn::panel_apply`] turns into effects
//! (a request to the helper, an action, a launch, a popup opened).
//!
//! # PanelUi
//!
//! [`PanelUi`] is the panel's one [`ShellSource`]: for each surface of the host it knows what the
//! surface is (a bar, a wallpaper, the open popup, a menu level, the tooltip) and asks the right
//! component. It keeps each surface's revision, bumped (and the surface invalidated) whenever
//! something its layout reads changed, and the tweens of its buttons, which a layout moves: the
//! host lays out through `&self`, so they sit in a `RefCell` only layouts borrow.

// The later components use the whole of it (CMP.2–CMP.15).
#![allow(dead_code)]

use std::{cell::RefCell, collections::BTreeMap, fmt, sync::Arc, time::Duration};

use skarn_panel_proto::{
    common::DomainSet,
    panel::{ActivateKind, AppId, ItemId, MenuEventKind, NotifId, Req, Service, ServiceState, WatchSet},
};
use smithay::utils::{Logical, Point, Size};

pub use super::host::ShellActivation as PanelActivation;
use super::{
    bar::{self, BarItem, Slot, SlotPlace},
    config::PanelConfig,
    core::{model::PanelModel, ControlKey, ControlValue, PanelEvent, ReplyTarget, SecretOutbox},
    desk::DeskView,
    host::{AnchorSpec, KeyboardMode, Place, ShellHost, ShellId, ShellSource, Veil, WallWants},
    lock_screen::LockScreen,
    notifications::toasts::Toasts,
    strings,
    theme::PanelTheme,
};
use crate::effects::PanelKind;
use crate::ui::{
    kit::{
        layout::LayoutCx,
        measure::TextMeasure,
        time::{AnimState, WallTime},
        widgets::{
            menu::{MenuModel, MenuOutcome, MenuStack},
            tooltip::{tooltip, tooltip_size},
            Ctx,
        },
        Frame, Rect, RichText, Theme, WidgetId, WidgetState,
    },
    UiKey,
};

/// How soon a surface whose buttons are still fading is laid out again: at the display's next
/// frame (the host wishes a frame at that instant; the display paces it).
const ANIMATION_STEP: Duration = Duration::from_millis(1);

/// The popups of the panel (03 §5.3; A6: the tray menu names 01's typed ids).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PopupId {
    Launcher,
    Calendar,
    Notifications,
    Mixer,
    /// The Network button's popup (05 §2.8.2).
    Network,
    /// The Bluetooth button's popup (05 §2.8.3).
    Bluetooth,
    ControlCentre,
    /// A task group's hover preview and context menu, by the group's key (03 §6.4.1).
    TaskPreview(String),
    TaskMenu(String),
    TrayMenu {
        item: ItemId,
        generation: u32,
    },
    /// The opened apps that did not fit on the bar (03 §6.1).
    TaskOverflow,
    /// The wallpaper picker (CMP.13, 03 §6.13.2), over the whole output.
    WallpaperPicker,
    /// The power grid (CMP.11, 03 §6.8.6), over the whole output.
    PowerGrid,
    /// The clipboard manager, at the pointer (CMP.12, 03 §6.10.2).
    Clipboard,
    /// The window menu of a titlebar, by the window's id ([`super::window_menu`]).
    WindowMenu(String),
}

impl PopupId {
    /// The kind the effects rules know the popup's surface by (`[panel.effects.<kind>]`,
    /// `[[panel_rule]] kind`): a task group's hover preview and its context menu are told apart,
    /// as are the tray's menus.
    pub fn kind(&self) -> PanelKind {
        match self {
            PopupId::Launcher => PanelKind::Launcher,
            PopupId::Calendar => PanelKind::Calendar,
            PopupId::Notifications => PanelKind::Notifications,
            PopupId::Mixer => PanelKind::Mixer,
            PopupId::Network => PanelKind::Network,
            PopupId::Bluetooth => PanelKind::Bluetooth,
            PopupId::ControlCentre => PanelKind::ControlCentre,
            PopupId::TaskPreview(_) => PanelKind::TaskPreview,
            PopupId::TaskMenu(_) => PanelKind::TaskMenu,
            PopupId::TrayMenu { .. } => PanelKind::TrayMenu,
            PopupId::TaskOverflow => PanelKind::TaskOverflow,
            PopupId::WallpaperPicker => PanelKind::WallpaperPicker,
            PopupId::PowerGrid => PanelKind::PowerGrid,
            PopupId::Clipboard => PanelKind::Clipboard,
            // A context menu like a task's, and drawn as one.
            PopupId::WindowMenu(_) => PanelKind::TaskMenu,
        }
    }

    /// The kind of a menu this popup opens: the tray's for a tray item's, else the task bar's
    /// (a menu of the launcher or the clipboard manager is a context menu like a task's).
    pub fn menu_kind(&self) -> PanelKind {
        match self {
            PopupId::TrayMenu { .. } => PanelKind::TrayMenu,
            _ => PanelKind::TaskMenu,
        }
    }
}

/// What the components draw from besides their own state (see the module documentation).
#[derive(Debug)]
pub struct World {
    /// The wall time the panel shows, as of the last tick.
    pub wall: WallTime,
    pub theme: PanelTheme,
    pub config: PanelConfig,
    pub desk: DeskView,
    /// The helpers' services as last reported (01 `Status`, CORE.2 and CORE.5).
    pub services: BTreeMap<Service, ServiceState>,
    /// The domains of the helper's model the last `Done` changed, for a component to skip a
    /// change that is not its own (every domain until the first).
    pub changed: DomainSet,
    /// What the core's latest-wins controls show instead of the model's values (CMP.10): a
    /// slider's own value while it is held and for 250 ms after, so the helper's echo of an older
    /// value never makes it jump back (01 §5.4). Refreshed at every UI turn and whenever an
    /// [`Intent::SetControl`] or [`Intent::ReleaseControl`] is applied.
    pub controls: BTreeMap<ControlKey, ControlValue>,
    /// Where the pointer was, on the output a popup opens on, when the popup opens: for the ones
    /// that open at the pointer (the clipboard manager, CMP.12). Output-local logical pixels.
    pub pointer: Point<i32, Logical>,
    /// Where a popup leaves a password, a PIN or a passkey for the helper (05 §4.2): never an
    /// [`Intent`], which is cloned and recorded. Sent at the end of the input event that made it.
    pub secrets: SecretOutbox,
}

impl World {
    /// A world with nothing in it yet: no time known, no windows, no service reported.
    pub fn new(theme: PanelTheme, config: PanelConfig) -> World {
        World {
            wall: WallTime {
                mono: Duration::ZERO,
                unix_ms: 0,
                utc_offset_s: 0,
                provisional: true,
            },
            theme,
            config,
            desk: DeskView::default(),
            services: BTreeMap::new(),
            changed: DomainSet::all(),
            controls: BTreeMap::new(),
            pointer: Point::default(),
            secrets: SecretOutbox::default(),
        }
    }

    /// The context of the surfaces of `output`, `open` the widget of that output's bar whose
    /// popup is open.
    pub fn cx<'a>(&'a self, output: &'a str, open: Option<WidgetId>) -> Cx<'a> {
        Cx {
            world: self,
            now: self.wall,
            theme: &self.theme,
            config: &self.config,
            desk: &self.desk,
            output,
            open,
        }
    }

    /// The line a component shows for `service` when another program holds its D-Bus name
    /// (03 C26, 04 PN-31): "Handled by another program".
    pub fn handled_elsewhere(&self, service: Service) -> Option<&'static str> {
        matches!(self.services.get(&service), Some(ServiceState::Taken { .. })).then_some(strings::HANDLED_ELSEWHERE)
    }
}

/// A component's view of the world on one output (03 §5.3).
#[derive(Clone, Copy, Debug)]
pub struct Cx<'a> {
    pub world: &'a World,
    pub now: WallTime,
    pub theme: &'a PanelTheme,
    pub config: &'a PanelConfig,
    pub desk: &'a DeskView,
    /// The output the surface is on.
    pub output: &'a str,
    /// The bar button of this output whose popup is open: it shows `card_active`.
    pub open: Option<WidgetId>,
}

/// What a component wants done (03 §5.3; A6, A7): only [`Skarn::panel_apply`] turns these into
/// effects.
#[derive(Debug, PartialEq)]
pub enum Intent {
    /// A request to the panel helper; its answer comes back to `target`.
    Helper { body: Req, target: ReplyTarget },
    /// An action of S1's vocabulary, run as a bind runs it.
    Action(skarn_ipc::Action),
    /// A desktop entry (or one of its actions) launched by Skarn with a fresh activation token.
    Launch { app: AppId, action: Option<String> },
    /// Opens popup `id` above its button on `output`, or closes it when it is the open one
    /// there; another open popup closes first (one popup at a time, UX §1.3).
    TogglePopup { id: PopupId, output: String },
    /// Closes the open popup.
    ClosePopup,
    /// Opens popup `id` on the first output's bar when no popup is open; nothing when one is (a
    /// prompt of the network or Bluetooth agent that arrives while the user is elsewhere, 05
    /// §2.5: it never closes what the user opened).
    OpenPopup { id: PopupId },
    /// Opens `model` as a menu of `owner` on `output`, above `anchor` (output-local); an empty
    /// `anchor` from a bar widget: above that widget.
    Menu {
        owner: PopupId,
        model: MenuModel,
        output: String,
        anchor: Rect,
    },
    /// What the panel shows that the helper keeps fresh, joined with every component's
    /// [`Component::watch`].
    Watch(WatchSet),
    /// Invokes notification `id`'s action `key` (`"default"`: the notification itself) with a
    /// token minted for the click (CORE.6, CMP.9).
    NotifInvoke { id: NotifId, key: String },
    /// Opens a link of the panel (`http`, `https` and `mailto` only) with the opener (CORE.6).
    OpenUrl(String),
    /// A click on tray item `item` (`kind`): the helper calls the item with a token minted for
    /// the click, at the pointer's position ([`Skarn::panel_tray_activate`], ARC-9).
    TrayActivate {
        item: ItemId,
        generation: u32,
        kind: ActivateKind,
    },
    /// `event` on node `node` of tray item `item`'s open menu; a click carries a token minted
    /// for it ([`Skarn::panel_tray_menu_event`]).
    TrayMenuEvent {
        item: ItemId,
        generation: u32,
        node: i32,
        event: MenuEventKind,
    },
    /// Replaces the model of `owner`'s open menu, keeping open the submenus still in it (a
    /// D-Bus menu's answer or change).
    MenuModel { owner: PopupId, model: MenuModel },
    /// Closes `owner`'s open menu; its owner hears nothing more of it.
    CloseMenu { owner: PopupId },

    // ---- the mixer (CMP.10) ----
    /// Sets latest-wins control `key` to `value` (a slider dragged or wheeled, a volume key):
    /// held until [`Intent::ReleaseControl`] ([`Skarn::panel_set_control`], 01 §5.4).
    SetControl { key: ControlKey, value: ControlValue },
    /// Lets go of control `key` (the drag ended; a wheel notch or a key is a set and a release).
    ReleaseControl(ControlKey),
    /// Opens `model` as `owner`'s dropdown menu under widget `widget` of the open popup (02
    /// §12.5): the choice comes back to `owner`'s [`Component::menu_outcome`].
    Dropdown {
        owner: PopupId,
        widget: WidgetId,
        model: MenuModel,
    },
    /// Makes this text the clipboard, owned by Skarn (the launcher's calculator result, CMP.7,
    /// [`Skarn::panel_copy_text`]).
    CopyText(String),
    /// Searches the web for this query with `[panel.launcher] search_url` (the launcher's web
    /// row, CMP.7, [`Skarn::panel_web_search`]).
    WebSearch(String),

    // ---- the power grid (CMP.11) ----
    /// Locks the session with the panel's own lock screen (the power grid's Lock tile; Sleep and
    /// Hibernate set `then`), then asks logind for `then` ([`Skarn::panel_lock_then`]). A lock
    /// that skarn-auth refuses (contract A11) tells the user and does nothing more.
    Lock {
        then: Option<skarn_panel_proto::panel::PowerAction>,
    },
}

/// Where a component's bar item draws: the frame, the kit's theme, the bar's widget state, the
/// bar's tweens and the layout's time.
pub struct BarPaint<'a> {
    pub frame: &'a mut Frame,
    pub kit: &'a Theme,
    pub state: &'a WidgetState,
    pub anim: &'a mut AnimState,
    pub now: Duration,
    /// The bar is a column (along the left or the right edge of the output): the item's place
    /// is as wide as the bar and as tall as the item asked to be long ([`bar`], "A bar that is a
    /// column").
    pub vertical: bool,
}

/// A panel component (see the module documentation). Every method but the first five has a
/// default doing nothing.
pub trait Component {
    /// Its item's place on the bar.
    fn slot(&self) -> Slot;

    /// The room its item asks for on the bar of `cx.output`, or `None` for no item there.
    fn bar_item(&self, cx: &Cx<'_>, measure: &mut TextMeasure<'_>) -> Option<BarItem>;

    /// Draws its item where the bar put it.
    fn draw_bar(&self, cx: &Cx<'_>, place: &SlotPlace, paint: &mut BarPaint<'_>);

    /// The anchors of its item (A13, 04 §2.2: `launcher`, `pill:<n>`, `clock`, …) with the states
    /// only it knows.
    fn bar_anchors(&self, cx: &Cx<'_>) -> Vec<AnchorSpec>;

    /// Whether `widget` of the bar is one of its own.
    fn owns(&self, widget: WidgetId) -> bool;

    /// The user did `how` to its `widget` on the bar of `cx.output`.
    fn activate(&mut self, _cx: &Cx<'_>, _widget: WidgetId, _how: PanelActivation) -> Vec<Intent> {
        Vec::new()
    }

    /// The tooltip of its `widget`, when the pointer rested there (UX §1.3).
    fn tooltip(&self, _cx: &Cx<'_>, _widget: WidgetId) -> Option<String> {
        None
    }

    /// What its `widget`'s tooltip shows of the wall clock while it is open (A15).
    fn tooltip_wants(&self, _cx: &Cx<'_>, _widget: WidgetId) -> WallWants {
        WallWants::default()
    }

    /// What its item shows of the wall clock (A15).
    fn wall_wants(&self, _cx: &Cx<'_>) -> WallWants {
        WallWants::default()
    }

    /// The wall clock ticked (or jumped): whether its item shows something else now.
    fn wall_changed(&mut self, _world: &World) -> bool {
        false
    }

    /// The [`DeskView`] changed: whether its item shows something else now.
    fn desk_changed(&mut self, _world: &World) -> bool {
        false
    }

    /// The config or the theme changed (its item is laid out again whatever this does).
    fn config_changed(&mut self, _world: &World) {}

    /// The helper's replicas changed (a `Done`): whether its item shows something else now. It
    /// copies what it draws from `model`.
    fn model_changed(&mut self, _model: &PanelModel, _world: &World) -> bool {
        false
    }

    /// A transient event of the core (L32: a reply, a menu's change, …), after the model changed:
    /// whether its item shows something else now.
    fn panel_event(&mut self, _event: &PanelEvent, _world: &World) -> bool {
        false
    }

    /// Its popup `id` for `cx.output`, if it is the one that has it.
    fn popup(&mut self, _id: &PopupId, _cx: &Cx<'_>) -> Option<Box<dyn PanelPopup>> {
        None
    }

    /// The widget of its item that popup `id` opens from (its button, marked `open`).
    fn button_of(&self, _id: &PopupId) -> Option<WidgetId> {
        None
    }

    /// What became of a menu it opened as `owner`.
    fn menu_outcome(&mut self, _owner: &PopupId, _outcome: MenuOutcome, _cx: &Cx<'_>) -> Vec<Intent> {
        Vec::new()
    }

    /// The helper's transient events the components take (answers to their requests, a tray
    /// menu's changes), after [`Component::model_changed`]: what should happen now. Called at
    /// every turn the helper had news, with no events too, so a component can act on what
    /// `model_changed` found (a menu whose item went away closes).
    fn helper_events(&mut self, _events: &[PanelEvent], _world: &World) -> Vec<Intent> {
        Vec::new()
    }

    /// What it shows that the helper keeps fresh only while shown (A6's `Watch`): the panel
    /// tells the helper the union of the components' sets.
    fn watch(&self) -> WatchSet {
        WatchSet::empty()
    }
}

/// A popup of a component (03 §5.3), shown in the popup band above its button.
pub trait PanelPopup {
    fn id(&self) -> PopupId;

    /// Its card's size for `cx.output` (the host cuts it to the room above the bar).
    fn size(&self, cx: &Cx<'_>, lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical>;

    /// Its frame at `size`.
    fn layout(&self, cx: &Cx<'_>, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame;

    /// What of it screen captures must not show ([`Veil`], [`crate::capture::shield`]): the parts
    /// that show a window marked "no screen cast" or what its application sent.
    fn veil(&self, _cx: &Cx<'_>) -> Veil {
        Veil::None
    }

    /// The user did `how` to its `widget`.
    fn activate(&mut self, _cx: &Cx<'_>, _widget: WidgetId, _how: PanelActivation) -> Vec<Intent> {
        Vec::new()
    }

    /// A key the kit's navigation left (Escape closes the popup when this does not use it).
    /// Returns whether it used it, and what should happen.
    fn key(&mut self, _cx: &Cx<'_>, _key: &UiKey) -> (bool, Vec<Intent>) {
        (false, Vec::new())
    }

    /// Text pasted into its focused field.
    fn paste(&mut self, _cx: &Cx<'_>, _text: String) -> bool {
        false
    }

    /// How it takes the keyboard (most popups as they open, 03 §1.3).
    fn keyboard(&self) -> KeyboardMode {
        KeyboardMode::OnOpen
    }

    /// The wall clock ticked: whether it shows something else now.
    fn wall_changed(&mut self, _world: &World) -> bool {
        false
    }

    /// What it shows of the wall clock (A15).
    fn wall_wants(&self, _cx: &Cx<'_>) -> WallWants {
        WallWants::default()
    }

    /// The helper's replicas changed: whether it shows something else now.
    fn model_changed(&mut self, _model: &PanelModel, _world: &World) -> bool {
        false
    }

    /// A transient event of the core (L32): whether it shows something else now.
    fn panel_event(&mut self, _event: &PanelEvent, _world: &World) -> bool {
        false
    }

    /// Its anchors (04 §2.2).
    fn anchors(&self, _cx: &Cx<'_>) -> Vec<AnchorSpec> {
        Vec::new()
    }

    /// It closed (Escape, an outside click, its button, the lock): what should happen then.
    fn closed(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        Vec::new()
    }

    /// The next monotonic instant it changes by itself (a slider's knob growing, CMP.10), or
    /// `None`; asked after every paint.
    fn next_change(&self, _now: Duration) -> Option<Duration> {
        None
    }

    /// What it wants done that came of neither a click nor a key: a paste, a helper's answer
    /// ([`PanelPopup::panel_event`]). Taken after those (CMP.7).
    fn take_intents(&mut self) -> Vec<Intent> {
        Vec::new()
    }

    // ---- CMP.13: a popup placed on its own, and told it opened ----

    /// Where it goes, when not above its button (`None`, the default): a popup that places itself
    /// (the wallpaper picker covers the output) opens without the popups' shadow and slide.
    fn place(&self) -> Option<Place> {
        None
    }

    /// It opened on `cx.output`: what should happen then (the picker asks for its thumbnails).
    fn opened(&mut self, _cx: &Cx<'_>) -> Vec<Intent> {
        Vec::new()
    }

    /// A widget it wants the keyboard focus on after its next layout (a password field that just
    /// appeared); asked once after every change ([`PanelUi::bump`]), and the request is spent.
    fn focus_request(&mut self) -> Option<WidgetId> {
        None
    }
}

/// What a surface of the host is to the panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UiSurface {
    Bar(String),
    Wallpaper(String),
    Popup,
    Menu,
    Tooltip,
    /// A notification's toast ([`Toasts`], CMP.9).
    Toast,
    /// The lock screen on an output, in the secure band ([`LockScreen`], CMP.14).
    Lock(String),
}

/// The open popup.
pub(crate) struct OpenPopup {
    pub id: ShellId,
    pub output: String,
    /// The bar button it opened from.
    pub button: Option<(ShellId, WidgetId)>,
    pub popup: Box<dyn PanelPopup>,
}

/// An open menu and the component it belongs to.
pub(crate) struct OpenMenu {
    pub owner: usize,
    pub popup: PopupId,
    pub output: String,
    pub stack: MenuStack,
}

/// The open tooltip: its surface, the widget it is for, and its text.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OpenTooltip {
    pub id: ShellId,
    pub output: String,
    pub owner: (ShellId, WidgetId),
    pub text: Arc<RichText>,
    pub wants: WallWants,
}

/// The components and the surfaces they fill (see the module documentation).
pub struct PanelUi {
    pub(crate) world: World,
    pub(crate) components: Vec<Box<dyn Component>>,
    pub(crate) surfaces: BTreeMap<ShellId, UiSurface>,
    revisions: BTreeMap<ShellId, u64>,
    anim: RefCell<BTreeMap<ShellId, AnimState>>,
    pub(crate) popup: Option<OpenPopup>,
    pub(crate) menus: Vec<OpenMenu>,
    pub(crate) tooltip: Option<OpenTooltip>,
    /// The notifications' toasts (CMP.9).
    pub(crate) toasts: Toasts,
    /// The lock screen, one state for every output (CMP.14).
    pub(crate) lock: LockScreen,
    /// What each output's wallpaper band shows, and its cross-fade (CMP.13).
    pub(crate) wallpapers: super::wallpaper::Wallpapers,
    /// A hook reported a change the [`DeskView`] reflects.
    pub(crate) desk_dirty: bool,
    /// `panel_apply` is running (an effect it applies may flush the host again).
    pub(crate) applying: bool,
    /// What [`Intent::Watch`] last asked for, joined with the components' [`Component::watch`].
    pub(crate) watch: WatchSet,
    /// The last Bluetooth prompt the panel opened the popup for (bt_* block, 05 §2.8.3).
    pub(crate) bt_prompt_seen: u64,
    /// The intents applied, in order, for the tests.
    #[cfg(test)]
    pub(crate) applied: Vec<Intent>,
    /// What `panel_ui_refresh` took from the core, for the tests (`Skarn::panel_take_heard`).
    #[cfg(test)]
    pub(crate) heard: (DomainSet, Vec<PanelEvent>),
    /// The live thumbnails of the open task preview's windows (CMP.6), kept by
    /// `Skarn::panel_task_preview_sync`.
    pub(crate) task_preview: super::tasks::preview::PreviewThumbs,
}

impl Default for PanelUi {
    fn default() -> Self {
        PanelUi {
            world: World::new(PanelTheme::default(), PanelConfig::default()),
            components: bar::components(),
            surfaces: BTreeMap::new(),
            revisions: BTreeMap::new(),
            anim: RefCell::new(BTreeMap::new()),
            popup: None,
            menus: Vec::new(),
            tooltip: None,
            toasts: Toasts::default(),
            lock: LockScreen::default(),
            wallpapers: Default::default(),
            desk_dirty: true,
            applying: false,
            watch: WatchSet::empty(),
            bt_prompt_seen: 0,
            #[cfg(test)]
            applied: Vec::new(),
            #[cfg(test)]
            heard: (DomainSet::empty(), Vec::new()),
            task_preview: Default::default(),
        }
    }
}

impl fmt::Debug for PanelUi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PanelUi")
            .field("surfaces", &self.surfaces)
            .field("revisions", &self.revisions)
            .field("tooltip", &self.tooltip)
            .field("desk_dirty", &self.desk_dirty)
            .finish_non_exhaustive()
    }
}

impl PanelUi {
    /// Surface `id`'s layout reads something new: its revision moves on and the host lays it out
    /// again at its next paint.
    pub(crate) fn bump(&mut self, host: &mut ShellHost, id: ShellId) {
        *self.revisions.entry(id).or_default() += 1;
        host.invalidate(id);
        if let Some(open) = self.popup.as_mut().filter(|open| open.id == id) {
            if let Some(widget) = open.popup.focus_request() {
                if let Some(state) = host.state_mut(id) {
                    state.focused = Some(widget);
                }
            }
        }
    }

    /// Every bar is laid out again.
    pub(crate) fn bump_bars(&mut self, host: &mut ShellHost) {
        let bars: Vec<ShellId> = self.bars().map(|(id, _)| id).collect();
        for id in bars {
            self.bump(host, id);
        }
    }

    /// Every surface the panel fills is laid out again.
    pub(crate) fn bump_all(&mut self, host: &mut ShellHost) {
        let ids: Vec<ShellId> = self.surfaces.keys().copied().collect();
        for id in ids {
            self.bump(host, id);
        }
    }

    /// The bars, with their outputs.
    pub(crate) fn bars(&self) -> impl Iterator<Item = (ShellId, &str)> + '_ {
        self.surfaces.iter().filter_map(|(id, surface)| match surface {
            UiSurface::Bar(output) => Some((*id, output.as_str())),
            _ => None,
        })
    }

    /// The bar of `output`, as the panel knows it.
    pub(crate) fn bar_of(&self, output: &str) -> Option<ShellId> {
        self.bars().find(|(_, on)| *on == output).map(|(id, _)| id)
    }

    /// Forgets surface `id` (it closed).
    pub(crate) fn forget(&mut self, id: ShellId) {
        self.surfaces.remove(&id);
        self.revisions.remove(&id);
        self.anim.borrow_mut().remove(&id);
    }

    /// Forgets every surface and what was open (the panel was switched off: the host closed
    /// them all).
    pub(crate) fn reset(&mut self) {
        self.surfaces.clear();
        self.revisions.clear();
        self.anim.borrow_mut().clear();
        self.popup = None;
        self.menus.clear();
        self.tooltip = None;
        self.toasts.clear();
    }

    /// The widget of bar `id` whose popup is open.
    pub(crate) fn open_button(&self, id: ShellId) -> Option<WidgetId> {
        self.popup
            .as_ref()
            .and_then(|popup| popup.button)
            .filter(|(bar, _)| *bar == id)
            .map(|(_, widget)| widget)
    }

    /// The component that owns `widget` of the bar.
    pub(crate) fn owner_of(&self, widget: WidgetId) -> Option<usize> {
        self.components.iter().position(|component| component.owns(widget))
    }

    /// The line a component shows for `service` when another program holds its D-Bus name.
    pub fn handled_elsewhere(&self, service: Service) -> Option<&'static str> {
        self.world.handled_elsewhere(service)
    }

    /// The bar of `output` at `size`.
    fn bar_frame(&self, id: ShellId, output: &str, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        let cx = self.world.cx(output, self.open_button(id));
        let mut frame = Frame::new(size);
        let mut anims = self.anim.borrow_mut();
        let anim = anims.entry(id).or_default();
        let mut paint = BarPaint {
            frame: &mut frame,
            kit: lcx.theme,
            state: lcx.state,
            anim,
            now: lcx.now,
            vertical: cx.theme.bar_vertical(),
        };
        bar::draw(&self.components, &cx, size, lcx.measure, &mut paint);
        frame
    }

    /// The open popup when it is surface `id`.
    fn popup_of(&self, id: ShellId) -> Option<&OpenPopup> {
        self.popup.as_ref().filter(|popup| popup.id == id)
    }

    /// The open menu that has surface `id` as a level.
    fn menu_of(&self, id: ShellId) -> Option<&OpenMenu> {
        self.menus.iter().find(|menu| menu.stack.owns(id))
    }
}

impl ShellSource for PanelUi {
    fn size(&self, id: ShellId, lcx: &mut LayoutCx<'_, '_>) -> Size<i32, Logical> {
        match self.surfaces.get(&id) {
            Some(UiSurface::Tooltip) => match &self.tooltip {
                Some(open) if open.id == id => tooltip_size(&open.text, lcx.theme, lcx.measure, 0),
                _ => Size::default(),
            },
            Some(UiSurface::Popup) => match self.popup_of(id) {
                Some(open) => open.popup.size(&self.world.cx(&open.output, None), lcx),
                None => Size::default(),
            },
            Some(UiSurface::Menu) => self
                .menu_of(id)
                .and_then(|menu| menu.stack.size(id, lcx))
                .unwrap_or_default(),
            Some(UiSurface::Toast) => self.toasts.size(id, &self.world, lcx),
            // The host sizes the bar and the wallpaper itself.
            _ => Size::default(),
        }
    }

    fn layout(&self, id: ShellId, size: Size<i32, Logical>, lcx: &mut LayoutCx<'_, '_>) -> Frame {
        match self.surfaces.get(&id) {
            Some(UiSurface::Bar(output)) => self.bar_frame(id, output, size, lcx),
            Some(UiSurface::Tooltip) => {
                let mut frame = Frame::new(size);
                if let Some(open) = self.tooltip.as_ref().filter(|open| open.id == id) {
                    let ctx = Ctx {
                        theme: lcx.theme,
                        state: lcx.state,
                    };
                    tooltip(&mut frame, &ctx, &open.text);
                }
                frame
            }
            Some(UiSurface::Popup) => match self.popup_of(id) {
                Some(open) => open.popup.layout(&self.world.cx(&open.output, None), size, lcx),
                None => Frame::new(size),
            },
            Some(UiSurface::Menu) => self
                .menu_of(id)
                .and_then(|menu| menu.stack.layout(id, size, lcx))
                .unwrap_or_else(|| Frame::new(size)),
            Some(UiSurface::Toast) => self.toasts.layout(id, &self.world, size, lcx),
            Some(UiSurface::Lock(output)) => self.lock.layout(output, &self.world, size, lcx),
            // The wallpaper's picture over the host's backdrop (CMP.13).
            Some(UiSurface::Wallpaper(output)) => self.wallpapers.layout(output, size, lcx.now),
            // A surface not known yet is laid out again once it is (its revision moves).
            None => Frame::new(size),
        }
    }

    fn thumbnail<'a>(
        &'a self,
        key: crate::ui::kit::ThumbKey,
        capture: &'a crate::capture::CaptureState,
    ) -> Option<crate::ui::kit::paint::ThumbImage<'a>> {
        self.task_preview.picture(key, capture)
    }

    fn veil(&self, id: ShellId) -> Veil {
        match self.surfaces.get(&id) {
            Some(UiSurface::Toast) => self.toasts.veil(id, &self.world),
            Some(UiSurface::Popup) => match self.popup_of(id) {
                Some(open) => open.popup.veil(&self.world.cx(&open.output, None)),
                None => Veil::None,
            },
            _ => Veil::None,
        }
    }

    fn revision(&self, id: ShellId) -> u64 {
        let own = self.revisions.get(&id).copied().unwrap_or(0);
        match self.menu_of(id) {
            // A menu level moves on as its stack says, and as the panel says.
            Some(menu) => own.wrapping_add(menu.stack.revision(id).unwrap_or(0)),
            None => own,
        }
    }

    fn next_change(&self, id: ShellId, now: Duration, _scale: f64) -> Option<Duration> {
        match self.surfaces.get(&id) {
            Some(UiSurface::Toast) => return self.toasts.next_change(id, now),
            Some(UiSurface::Lock(_)) => return self.lock.next_change(now),
            // A cross-fade runs at the display's frames (CMP.13).
            Some(UiSurface::Wallpaper(output)) => return self.wallpapers.next_change(output, now),
            _ => {}
        }
        if let Some(open) = self.popup_of(id) {
            return open.popup.next_change(now);
        }
        let running = self.anim.borrow().get(&id).is_some_and(|anim| anim.running(now));
        running.then_some(now + ANIMATION_STEP)
    }

    fn wall_wants(&self, id: ShellId, _now: &WallTime) -> WallWants {
        match self.surfaces.get(&id) {
            Some(UiSurface::Bar(output)) => {
                let cx = self.world.cx(output, None);
                self.components.iter().fold(WallWants::default(), |wants, component| {
                    wants.merge(component.wall_wants(&cx))
                })
            }
            Some(UiSurface::Tooltip) => self
                .tooltip
                .as_ref()
                .filter(|open| open.id == id)
                .map(|open| open.wants)
                .unwrap_or_default(),
            Some(UiSurface::Popup) => self
                .popup_of(id)
                .map(|open| open.popup.wall_wants(&self.world.cx(&open.output, None)))
                .unwrap_or_default(),
            Some(UiSurface::Toast) => self.toasts.wall_wants(id, self.world.wall.unix_ms),
            _ => WallWants::default(),
        }
    }

    fn anchors(&self, id: ShellId) -> Vec<AnchorSpec> {
        match self.surfaces.get(&id) {
            Some(UiSurface::Bar(output)) => {
                let cx = self.world.cx(output, self.open_button(id));
                self.components
                    .iter()
                    .flat_map(|component| component.bar_anchors(&cx))
                    .collect()
            }
            Some(UiSurface::Tooltip) => self
                .tooltip
                .iter()
                .filter(|open| open.id == id)
                .map(|open| AnchorSpec::surface("tooltip").label(open.text.to_plain()))
                .collect(),
            Some(UiSurface::Popup) => self
                .popup_of(id)
                .map(|open| open.popup.anchors(&self.world.cx(&open.output, None)))
                .unwrap_or_default(),
            Some(UiSurface::Toast) => self.toasts.anchors(id, &self.world),
            Some(UiSurface::Menu) => self.menu_of(id).map(|menu| menu.stack.anchors(id)).unwrap_or_default(),
            Some(UiSurface::Lock(_)) => self.lock.anchors(&self.world),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_panel_proto::panel::Service;

    use super::*;

    #[test]
    fn a_taken_service_is_handled_by_another_program() {
        let mut world = World::new(PanelTheme::default(), PanelConfig::default());
        assert_eq!(world.handled_elsewhere(Service::Polkit), None);
        world.services.insert(
            Service::Polkit,
            ServiceState::Taken {
                owner_pid: Some(42),
                owner: Some("polkit-kde-agent".into()),
            },
        );
        world.services.insert(Service::Notifications, ServiceState::Ready);
        assert_eq!(
            world.handled_elsewhere(Service::Polkit),
            Some("Handled by another program")
        );
        assert_eq!(world.handled_elsewhere(Service::Notifications), None);
    }
}
