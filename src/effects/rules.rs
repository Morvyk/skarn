//! The rule engine: pure functions from a subject's facts to its effects (contract EFX §2.5, §2.6).
//!
//! One engine, three subjects (L1): a window, a layer surface and a panel surface are described by
//! plain data ([`WindowSubject`], [`LayerSubject`], [`PanelSubject`]) that the packages that own
//! them fill in (EFX.4), and resolved against the compiled tables ([`Rules`]). Nothing here knows
//! Smithay or [`crate::state::Skarn`], so the engine is unit-tested with struct literals and a later
//! effect (float, size, position, ...) is a new field of [`EffectFields`], not a new mechanism.
//!
//! **Combination.** The rules of one table run in file order and every rule that matches
//! contributes the fields it sets; a later rule's field replaces an earlier rule's, per field
//! (cumulative, not first-match). `unset` first gives back what earlier rules accumulated, then the
//! rule's own fields apply, so one rule can reset a group and set a field of it. A rule's match
//! fields are ANDed, a list is any-of, and `exclude` negates: the rule applies only when the
//! subject does not match every present field of it (an `exclude` that names nothing excludes
//! nothing).
//!
//! **Cheap evaluation.** The result is stored by the caller and recomputed only when the subject's
//! facts that some rule reads changed: [`Rules::window_uses`] says which those are and
//! [`Rules::window_hash`] hashes exactly them, so a terminal that retitles itself ten times a
//! second costs nothing when no rule matches on `title`.

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
};

use serde::Serialize;

use super::config::short_option;
use super::config::{
    BlurConfig, BlurSetting, EffectFields, EffectName, LayerMatch, LayerName, LayerRule, PanelEffects, PanelKind,
    PanelMatch, PanelRule, SourceLine, WindowMatch, WindowRule,
};
use super::pattern::PatternList;

/// An X11 window's `WM_CLASS` and `_NET_WM_WINDOW_TYPE`: the facts no Wayland window has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct X11Subject {
    pub class: String,
    pub instance: String,
    /// The window type words (`normal`, `dialog`, `dropdown_menu`, `tooltip`, ...).
    pub types: Vec<String>,
}

/// What a `[[window_rule]]` can match (contract §2.3): the facts of one window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowSubject {
    /// The application id, the X11 class for an X window.
    pub app_id: String,
    pub title: String,
    /// `None` for a Wayland window: the `x11_*` fields never match it.
    pub x11: Option<X11Subject>,
    /// `/proc/<pid>/comm`, when known.
    pub program: Option<String>,
    /// The Flatpak app id of a security-context client.
    pub sandbox_app_id: Option<String>,
    pub xwayland: bool,
    pub focused: bool,
    pub fullscreen: bool,
    pub maximized: bool,
    pub minimized: bool,
    pub urgent: bool,
    /// Always true for a Skarn window.
    pub floating: bool,
    pub modal: bool,
    /// Has a transient parent.
    pub dialog: bool,
    pub server_decorated: bool,
    /// The IPC's reference to the workspace (`"3"`, `"special:magic"`).
    pub workspace: String,
    /// The output of the window's workspace.
    pub output: String,
    pub tags: Vec<String>,
}

impl Default for WindowSubject {
    fn default() -> Self {
        WindowSubject {
            app_id: String::new(),
            title: String::new(),
            x11: None,
            program: None,
            sandbox_app_id: None,
            xwayland: false,
            focused: false,
            fullscreen: false,
            maximized: false,
            minimized: false,
            urgent: false,
            floating: true,
            modal: false,
            dialog: false,
            server_decorated: false,
            workspace: String::new(),
            output: String::new(),
            tags: Vec::new(),
        }
    }
}

/// What a `[[layer_rule]]` can match: the facts of one layer surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LayerSubject {
    pub namespace: String,
    pub layer: LayerName,
    pub output: String,
    pub program: Option<String>,
}

/// What a `[[panel_rule]]` can match: the facts of one panel surface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelSubject {
    pub kind: PanelKind,
    pub output: String,
}

bitflags::bitflags! {
    /// The facts of a window some rule reads.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct WindowUses: u32 {
        const APP_ID = 1 << 0;
        const TITLE = 1 << 1;
        const X11_CLASS = 1 << 2;
        const X11_INSTANCE = 1 << 3;
        const X11_TYPE = 1 << 4;
        const PROGRAM = 1 << 5;
        const SANDBOX_APP_ID = 1 << 6;
        const XWAYLAND = 1 << 7;
        const FOCUSED = 1 << 8;
        const FULLSCREEN = 1 << 9;
        const MAXIMIZED = 1 << 10;
        const MINIMIZED = 1 << 11;
        const URGENT = 1 << 12;
        const FLOATING = 1 << 13;
        const MODAL = 1 << 14;
        const DIALOG = 1 << 15;
        const SERVER_DECORATED = 1 << 16;
        const WORKSPACE = 1 << 17;
        const OUTPUT = 1 << 18;
        const TAG = 1 << 19;
    }
}

bitflags::bitflags! {
    /// The facts of a layer surface some rule reads.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct LayerUses: u32 {
        const NAMESPACE = 1 << 0;
        const LAYER = 1 << 1;
        const OUTPUT = 1 << 2;
        const PROGRAM = 1 << 3;
    }
}

bitflags::bitflags! {
    /// The facts of a panel surface the resolution reads: the kind always (the `[panel.effects]`
    /// tables are keyed by it), the output when a rule matches on it.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct PanelUses: u32 {
        const KIND = 1 << 0;
        const OUTPUT = 1 << 1;
    }
}

/// A subject of the engine: what it hashes of itself for the evaluation skip.
pub trait Subject {
    /// Which of its facts to hash.
    type Uses: Copy;

    /// Feeds exactly the facts `uses` names to `hasher`.
    fn hash_used(&self, uses: Self::Uses, hasher: &mut impl Hasher);

    /// The hash over the facts `uses` names: equal for two subjects that differ only in facts no
    /// rule reads. (Deterministic within a process, which is all the skip needs.)
    fn used_hash(&self, uses: Self::Uses) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.hash_used(uses, &mut hasher);
        hasher.finish()
    }
}

impl Subject for WindowSubject {
    type Uses = WindowUses;

    fn hash_used(&self, uses: WindowUses, hasher: &mut impl Hasher) {
        if uses.contains(WindowUses::APP_ID) {
            self.app_id.hash(hasher);
        }
        if uses.contains(WindowUses::TITLE) {
            self.title.hash(hasher);
        }
        if uses.intersects(WindowUses::X11_CLASS | WindowUses::X11_INSTANCE | WindowUses::X11_TYPE) {
            self.x11.is_some().hash(hasher);
        }
        if let Some(x11) = &self.x11 {
            if uses.contains(WindowUses::X11_CLASS) {
                x11.class.hash(hasher);
            }
            if uses.contains(WindowUses::X11_INSTANCE) {
                x11.instance.hash(hasher);
            }
            if uses.contains(WindowUses::X11_TYPE) {
                x11.types.hash(hasher);
            }
        }
        if uses.contains(WindowUses::PROGRAM) {
            self.program.hash(hasher);
        }
        if uses.contains(WindowUses::SANDBOX_APP_ID) {
            self.sandbox_app_id.hash(hasher);
        }
        let bools = [
            (WindowUses::XWAYLAND, self.xwayland),
            (WindowUses::FOCUSED, self.focused),
            (WindowUses::FULLSCREEN, self.fullscreen),
            (WindowUses::MAXIMIZED, self.maximized),
            (WindowUses::MINIMIZED, self.minimized),
            (WindowUses::URGENT, self.urgent),
            (WindowUses::FLOATING, self.floating),
            (WindowUses::MODAL, self.modal),
            (WindowUses::DIALOG, self.dialog),
            (WindowUses::SERVER_DECORATED, self.server_decorated),
        ];
        for (flag, value) in bools {
            if uses.contains(flag) {
                value.hash(hasher);
            }
        }
        if uses.contains(WindowUses::WORKSPACE) {
            self.workspace.hash(hasher);
        }
        if uses.contains(WindowUses::OUTPUT) {
            self.output.hash(hasher);
        }
        if uses.contains(WindowUses::TAG) {
            self.tags.hash(hasher);
        }
    }
}

impl Subject for LayerSubject {
    type Uses = LayerUses;

    fn hash_used(&self, uses: LayerUses, hasher: &mut impl Hasher) {
        if uses.contains(LayerUses::NAMESPACE) {
            self.namespace.hash(hasher);
        }
        if uses.contains(LayerUses::LAYER) {
            self.layer.hash(hasher);
        }
        if uses.contains(LayerUses::OUTPUT) {
            self.output.hash(hasher);
        }
        if uses.contains(LayerUses::PROGRAM) {
            self.program.hash(hasher);
        }
    }
}

impl Subject for PanelSubject {
    type Uses = PanelUses;

    fn hash_used(&self, uses: PanelUses, hasher: &mut impl Hasher) {
        if uses.contains(PanelUses::KIND) {
            self.kind.hash(hasher);
        }
        if uses.contains(PanelUses::OUTPUT) {
            self.output.hash(hasher);
        }
    }
}

/// A list of patterns against a value that may be absent (no `comm` known, a Wayland window's
/// `WM_CLASS`): an absent value matches no pattern, however permissive.
fn pattern_matches(patterns: &Option<PatternList>, value: Option<&str>) -> bool {
    patterns
        .as_ref()
        .map_or(true, |patterns| value.is_some_and(|value| patterns.is_match(value)))
}

/// A boolean field: absent matches, present compares exactly.
fn flag_matches(wanted: Option<bool>, actual: bool) -> bool {
    wanted.map_or(true, |wanted| wanted == actual)
}

impl WindowMatch {
    /// Whether every present field matches `subject`.
    pub fn matches(&self, subject: &WindowSubject) -> bool {
        let x11 = subject.x11.as_ref();
        pattern_matches(&self.app_id, Some(&subject.app_id))
            && pattern_matches(&self.title, Some(&subject.title))
            && pattern_matches(&self.x11_class, x11.map(|x11| x11.class.as_str()))
            && pattern_matches(&self.x11_instance, x11.map(|x11| x11.instance.as_str()))
            && self.x11_type.as_ref().map_or(true, |patterns| {
                x11.is_some_and(|x11| x11.types.iter().any(|word| patterns.is_match(word)))
            })
            && pattern_matches(&self.program, subject.program.as_deref())
            && pattern_matches(&self.sandbox_app_id, subject.sandbox_app_id.as_deref())
            && flag_matches(self.xwayland, subject.xwayland)
            && flag_matches(self.focused, subject.focused)
            && flag_matches(self.fullscreen, subject.fullscreen)
            && flag_matches(self.maximized, subject.maximized)
            && flag_matches(self.minimized, subject.minimized)
            && flag_matches(self.urgent, subject.urgent)
            && flag_matches(self.floating, subject.floating)
            && flag_matches(self.modal, subject.modal)
            && flag_matches(self.dialog, subject.dialog)
            && flag_matches(self.server_decorated, subject.server_decorated)
            && pattern_matches(&self.workspace, Some(&subject.workspace))
            && pattern_matches(&self.output, Some(&subject.output))
            && self
                .tag
                .as_ref()
                .map_or(true, |patterns| subject.tags.iter().any(|tag| patterns.is_match(tag)))
    }

    /// The facts of a window this table reads.
    pub fn uses(&self) -> WindowUses {
        let mut uses = WindowUses::empty();
        uses.set(WindowUses::APP_ID, self.app_id.is_some());
        uses.set(WindowUses::TITLE, self.title.is_some());
        uses.set(WindowUses::X11_CLASS, self.x11_class.is_some());
        uses.set(WindowUses::X11_INSTANCE, self.x11_instance.is_some());
        uses.set(WindowUses::X11_TYPE, self.x11_type.is_some());
        uses.set(WindowUses::PROGRAM, self.program.is_some());
        uses.set(WindowUses::SANDBOX_APP_ID, self.sandbox_app_id.is_some());
        uses.set(WindowUses::XWAYLAND, self.xwayland.is_some());
        uses.set(WindowUses::FOCUSED, self.focused.is_some());
        uses.set(WindowUses::FULLSCREEN, self.fullscreen.is_some());
        uses.set(WindowUses::MAXIMIZED, self.maximized.is_some());
        uses.set(WindowUses::MINIMIZED, self.minimized.is_some());
        uses.set(WindowUses::URGENT, self.urgent.is_some());
        uses.set(WindowUses::FLOATING, self.floating.is_some());
        uses.set(WindowUses::MODAL, self.modal.is_some());
        uses.set(WindowUses::DIALOG, self.dialog.is_some());
        uses.set(WindowUses::SERVER_DECORATED, self.server_decorated.is_some());
        uses.set(WindowUses::WORKSPACE, self.workspace.is_some());
        uses.set(WindowUses::OUTPUT, self.output.is_some());
        uses.set(WindowUses::TAG, self.tag.is_some());
        uses
    }
}

impl LayerMatch {
    pub fn matches(&self, subject: &LayerSubject) -> bool {
        pattern_matches(&self.namespace, Some(&subject.namespace))
            && self
                .layer
                .as_ref()
                .map_or(true, |layers| layers.any(|layer| *layer == subject.layer))
            && pattern_matches(&self.output, Some(&subject.output))
            && pattern_matches(&self.program, subject.program.as_deref())
    }

    pub fn uses(&self) -> LayerUses {
        let mut uses = LayerUses::empty();
        uses.set(LayerUses::NAMESPACE, self.namespace.is_some());
        uses.set(LayerUses::LAYER, self.layer.is_some());
        uses.set(LayerUses::OUTPUT, self.output.is_some());
        uses.set(LayerUses::PROGRAM, self.program.is_some());
        uses
    }
}

impl PanelMatch {
    pub fn matches(&self, subject: &PanelSubject) -> bool {
        self.kind
            .as_ref()
            .map_or(true, |kinds| kinds.any(|sel| sel.contains(subject.kind)))
            && pattern_matches(&self.output, Some(&subject.output))
    }

    pub fn uses(&self) -> PanelUses {
        let mut uses = PanelUses::KIND;
        uses.set(PanelUses::OUTPUT, self.output.is_some());
        uses
    }
}

/// The fields the rules folded, each `None` where no rule had an opinion. `blur_*` fields are kept
/// even when `blur` is unset: they are overrides of `[blur]`, which a client's request may still
/// turn into a blur.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct EffectSet {
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "short_option")]
    pub opacity: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "short_option")]
    pub opacity_inactive: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "short_option")]
    pub opacity_fullscreen: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blur: Option<BlurSetting>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "short_option")]
    pub blur_size: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blur_passes: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "short_option")]
    pub blur_noise: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "short_option")]
    pub blur_brightness: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "short_option")]
    pub blur_contrast: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "short_option")]
    pub blur_vibrancy: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blur_xray: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "short_option")]
    pub blur_radius: Option<f32>,
}

impl EffectSet {
    /// Gives back what earlier rules accumulated under `name`.
    pub fn clear(&mut self, name: EffectName) {
        match name {
            EffectName::Opacity => {
                self.opacity = None;
                self.opacity_inactive = None;
                self.opacity_fullscreen = None;
            }
            EffectName::OpacityInactive => self.opacity_inactive = None,
            EffectName::OpacityFullscreen => self.opacity_fullscreen = None,
            EffectName::Blur => {
                self.blur = None;
                self.blur_size = None;
                self.blur_passes = None;
                self.blur_noise = None;
                self.blur_brightness = None;
                self.blur_contrast = None;
                self.blur_vibrancy = None;
                self.blur_xray = None;
                self.blur_radius = None;
            }
            EffectName::BlurSize => self.blur_size = None,
            EffectName::BlurPasses => self.blur_passes = None,
            EffectName::BlurNoise => self.blur_noise = None,
            EffectName::BlurBrightness => self.blur_brightness = None,
            EffectName::BlurContrast => self.blur_contrast = None,
            EffectName::BlurVibrancy => self.blur_vibrancy = None,
            EffectName::BlurXray => self.blur_xray = None,
            EffectName::BlurRadius => self.blur_radius = None,
        }
    }

    /// Folds one rule in: its `unset` first, then every field it sets (the later writer wins).
    pub fn apply(&mut self, fields: &EffectFields) {
        for &name in &fields.unset {
            self.clear(name);
        }
        self.overlay(&EffectSet {
            opacity: fields.opacity,
            opacity_inactive: fields.opacity_inactive,
            opacity_fullscreen: fields.opacity_fullscreen,
            blur: fields.blur,
            blur_size: fields.blur_size,
            blur_passes: fields.blur_passes,
            blur_noise: fields.blur_noise,
            blur_brightness: fields.blur_brightness,
            blur_contrast: fields.blur_contrast,
            blur_vibrancy: fields.blur_vibrancy,
            blur_xray: fields.blur_xray,
            blur_radius: fields.blur_radius,
        });
    }

    /// Every field `over` has replaces ours (a layer of precedence above: the IPC's override).
    pub fn overlay(&mut self, over: &EffectSet) {
        macro_rules! take {
            ($($field:ident),*) => { $( if over.$field.is_some() { self.$field = over.$field; } )* };
        }
        take!(
            opacity,
            opacity_inactive,
            opacity_fullscreen,
            blur,
            blur_size,
            blur_passes,
            blur_noise,
            blur_brightness,
            blur_contrast,
            blur_vibrancy,
            blur_xray,
            blur_radius
        );
    }

    /// What the renderer reads.
    pub fn resolved(&self) -> Resolved {
        Resolved {
            opacity: self.opacity,
            opacity_inactive: self.opacity_inactive,
            opacity_fullscreen: self.opacity_fullscreen,
            blur: match self.blur {
                None => BlurMode::Default,
                Some(BlurSetting::On) => BlurMode::On,
                Some(BlurSetting::Off) => BlurMode::Off,
                Some(BlurSetting::Client) => BlurMode::Client,
            },
            look: BlurOverrides {
                size: self.blur_size,
                passes: self.blur_passes,
                noise: self.blur_noise,
                brightness: self.blur_brightness,
                contrast: self.blur_contrast,
                vibrancy: self.blur_vibrancy,
                xray: self.blur_xray,
                radius: self.blur_radius,
            },
        }
    }
}

/// What the rules say about blurring a surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlurMode {
    /// No rule had an opinion: the client's request applies if `[blur] client_requests`.
    Default,
    /// Blur the whole surface, whatever the client asks.
    On,
    /// Never, and deny the client.
    Off,
    /// Only where and if the client asks, even when `[blur] client_requests` is false.
    Client,
}

/// The per-rule overrides of `[blur]`'s parameters: a field a rule set, else `[blur]`'s
/// ([`BlurOverrides::over`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BlurOverrides {
    pub size: Option<f32>,
    pub passes: Option<u32>,
    pub noise: Option<f32>,
    pub brightness: Option<f32>,
    pub contrast: Option<f32>,
    pub vibrancy: Option<f32>,
    pub xray: Option<bool>,
    /// The corner radius of the blurred shape in logical pixels; `None`: the surface's own (a
    /// panel card's) or 0.
    pub radius: Option<f32>,
}

/// Every blur parameter of one surface, the overrides laid over `[blur]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlurParams {
    pub size: f32,
    pub passes: u32,
    pub noise: f32,
    pub brightness: f32,
    pub contrast: f32,
    pub vibrancy: f32,
    pub vibrancy_darkness: f32,
    pub xray: bool,
    pub radius: Option<f32>,
}

impl BlurOverrides {
    /// The parameters of a surface: the rule field, else `[blur]`'s.
    pub fn over(&self, global: &BlurConfig) -> BlurParams {
        BlurParams {
            size: self.size.unwrap_or(global.size),
            passes: self.passes.unwrap_or(global.passes),
            noise: self.noise.unwrap_or(global.noise),
            brightness: self.brightness.unwrap_or(global.brightness),
            contrast: self.contrast.unwrap_or(global.contrast),
            vibrancy: self.vibrancy.unwrap_or(global.vibrancy),
            vibrancy_darkness: global.vibrancy_darkness,
            xray: self.xray.unwrap_or(global.xray),
            radius: self.radius,
        }
    }
}

/// The small `Copy` value the renderer reads for one surface: opacity by variant, the blur mode
/// and the overrides.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Resolved {
    pub opacity: Option<f32>,
    pub opacity_inactive: Option<f32>,
    pub opacity_fullscreen: Option<f32>,
    pub blur: BlurMode,
    pub look: BlurOverrides,
}

impl Resolved {
    /// What a surface no rule touches resolves to.
    pub const NONE: Resolved = Resolved {
        opacity: None,
        opacity_inactive: None,
        opacity_fullscreen: None,
        blur: BlurMode::Default,
        look: BlurOverrides {
            size: None,
            passes: None,
            noise: None,
            brightness: None,
            contrast: None,
            vibrancy: None,
            xray: None,
            radius: None,
        },
    };

    /// The alpha multiplier of a window (contract §3.2): fullscreen and `opacity_fullscreen` set
    /// wins, then not focused and `opacity_inactive` set, then `opacity`, else 1. Fullscreen beats
    /// inactive. A layer or panel surface has one value (`opacity_for(true, false)`).
    pub fn opacity_for(&self, focused: bool, fullscreen: bool) -> f32 {
        if fullscreen {
            if let Some(opacity) = self.opacity_fullscreen {
                return opacity;
            }
        }
        if !focused {
            if let Some(opacity) = self.opacity_inactive {
                return opacity;
            }
        }
        self.opacity.unwrap_or(1.0)
    }

    /// Whether any opacity field is set (a surface that may be drawn translucent).
    pub fn sets_opacity(&self) -> bool {
        self.opacity.is_some() || self.opacity_inactive.is_some() || self.opacity_fullscreen.is_some()
    }
}

/// The outcome of resolving one subject.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Resolution {
    pub effects: EffectSet,
    /// The 1-based indexes, in file order, of the rules of the subject's table that matched: what
    /// the IPC and `--check-config` show. (`[panel.effects]` tables are not rules.)
    pub matched: Vec<u32>,
}

impl Resolution {
    pub fn resolved(&self) -> Resolved {
        self.effects.resolved()
    }
}

/// One rule as compiled: its matchers (the `exclude` only when it names something), what it sets,
/// its 1-based place in its table and how `--check-config` shows it.
#[derive(Clone, Debug)]
struct Entry<M> {
    index: u32,
    matcher: M,
    exclude: Option<M>,
    effects: EffectFields,
    line: SourceLine,
    shown: String,
}

impl<M> Entry<M> {
    /// A rule applies when its match fields all hold and its `exclude` (if it names anything) does
    /// not.
    fn applies<S>(&self, subject: &S, matches: impl Fn(&M, &S) -> bool) -> bool {
        matches(&self.matcher, subject) && !self.exclude.as_ref().is_some_and(|exclude| matches(exclude, subject))
    }

    /// `window_rule 3 (line 40): <match> -> <effects>`.
    fn describe(&self, table: &str) -> String {
        let place = if self.line.0 == 0 {
            String::new()
        } else {
            format!(" (line {})", self.line.0)
        };
        format!(
            "  {table} {}{place}: {} -> {}",
            self.index,
            self.shown,
            self.effects.describe()
        )
    }
}

/// Folds the entries that apply over `set` in file order; the indexes of those that did.
fn fold<M, S>(entries: &[Entry<M>], subject: &S, matches: impl Fn(&M, &S) -> bool, set: &mut EffectSet) -> Vec<u32> {
    let mut matched = Vec::new();
    for entry in entries {
        if entry.applies(subject, &matches) {
            set.apply(&entry.effects);
            matched.push(entry.index);
        }
    }
    matched
}

/// The compiled rule tables: what [`resolve_window`], [`resolve_layer`] and [`resolve_panel`] run
/// over, built from the configuration by [`Rules::new`] (cloned: a reload builds a new one).
#[derive(Clone, Debug, Default)]
pub struct Rules {
    windows: Vec<Entry<WindowMatch>>,
    /// What each window rule says about opening ([`super::opening`]), beside `windows`.
    openings: Vec<super::opening::OpenFields>,
    layers: Vec<Entry<LayerMatch>>,
    panels: Vec<Entry<PanelMatch>>,
    panel_effects: PanelEffects,
    window_uses: WindowUses,
    layer_uses: LayerUses,
    panel_uses: PanelUses,
}

impl Rules {
    pub fn new(
        windows: &[WindowRule],
        layers: &[LayerRule],
        panels: &[PanelRule],
        panel_effects: &PanelEffects,
    ) -> Rules {
        let (mut window_uses, mut layer_uses, mut panel_uses) =
            (WindowUses::empty(), LayerUses::empty(), PanelUses::KIND);
        let windows_in = windows;
        let windows = windows
            .iter()
            .enumerate()
            .map(|(at, rule)| {
                let exclude = rule.exclude.clone().filter(|exclude| !exclude.is_empty());
                window_uses |= rule.matcher().uses() | exclude.as_ref().map_or(WindowUses::empty(), WindowMatch::uses);
                Entry {
                    index: at as u32 + 1,
                    matcher: rule.matcher(),
                    exclude,
                    effects: rule.effects(),
                    line: rule.line,
                    shown: rule.describe_match(),
                }
            })
            .collect();
        let openings = windows_in.iter().map(WindowRule::opening).collect();
        let layers = layers
            .iter()
            .enumerate()
            .map(|(at, rule)| {
                let exclude = rule.exclude.clone().filter(|exclude| !exclude.is_empty());
                layer_uses |= rule.matcher().uses() | exclude.as_ref().map_or(LayerUses::empty(), LayerMatch::uses);
                Entry {
                    index: at as u32 + 1,
                    matcher: rule.matcher(),
                    exclude,
                    effects: rule.effects(),
                    line: rule.line,
                    shown: rule.describe_match(),
                }
            })
            .collect();
        let panels = panels
            .iter()
            .enumerate()
            .map(|(at, rule)| {
                let exclude = rule.exclude.clone().filter(|exclude| !exclude.is_empty());
                panel_uses |= rule.matcher().uses() | exclude.as_ref().map_or(PanelUses::empty(), PanelMatch::uses);
                Entry {
                    index: at as u32 + 1,
                    matcher: rule.matcher(),
                    exclude,
                    effects: rule.effects(),
                    line: rule.line,
                    shown: rule.describe_match(),
                }
            })
            .collect();
        Rules {
            windows,
            openings,
            layers,
            panels,
            panel_effects: panel_effects.clone(),
            window_uses,
            layer_uses,
            panel_uses,
        }
    }

    /// The tables of a configuration, `[panel.effects]` given by the caller (it lives in
    /// `[panel]`, which EFX.9 extends).
    pub fn from_config(config: &crate::config::Config, panel_effects: &PanelEffects) -> Rules {
        Rules::new(
            &config.window_rule,
            &config.layer_rule,
            &config.panel_rule,
            panel_effects,
        )
    }

    /// Whether any window rule says how a window opens ([`resolve_opening`]).
    pub fn has_openings(&self) -> bool {
        self.openings.iter().any(|opening| !opening.is_empty())
    }

    pub fn window_rule_count(&self) -> usize {
        self.windows.len()
    }

    pub fn layer_rule_count(&self) -> usize {
        self.layers.len()
    }

    pub fn panel_rule_count(&self) -> usize {
        self.panels.len()
    }

    /// Whether no rule exists at all (every resolution is empty).
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
            && self.layers.is_empty()
            && self.panels.is_empty()
            && self.panel_effects == PanelEffects::default()
    }

    /// The facts of a window some rule reads.
    pub fn window_uses(&self) -> WindowUses {
        self.window_uses
    }

    pub fn layer_uses(&self) -> LayerUses {
        self.layer_uses
    }

    pub fn panel_uses(&self) -> PanelUses {
        self.panel_uses
    }

    /// Some rule matches on the title: a retitle needs an evaluation.
    pub fn uses_title(&self) -> bool {
        self.window_uses.contains(WindowUses::TITLE)
    }

    /// Some rule matches on the focus: a focus change needs an evaluation of the old and the new
    /// focus.
    pub fn uses_focus(&self) -> bool {
        self.window_uses.contains(WindowUses::FOCUSED)
    }

    pub fn uses_urgent(&self) -> bool {
        self.window_uses.contains(WindowUses::URGENT)
    }

    /// Some rule matches on the workspace or the output.
    pub fn uses_workspace(&self) -> bool {
        self.window_uses.intersects(WindowUses::WORKSPACE | WindowUses::OUTPUT)
    }

    pub fn uses_tag(&self) -> bool {
        self.window_uses.contains(WindowUses::TAG)
    }

    /// Some rule matches on `fullscreen`, `maximized` or `minimized`.
    pub fn uses_state(&self) -> bool {
        self.window_uses
            .intersects(WindowUses::FULLSCREEN | WindowUses::MAXIMIZED | WindowUses::MINIMIZED)
    }

    /// Some rule matches on `modal` or `dialog` (the transient parent).
    pub fn uses_parent(&self) -> bool {
        self.window_uses.intersects(WindowUses::MODAL | WindowUses::DIALOG)
    }

    /// The hash of the facts of `subject` some window rule reads.
    pub fn window_hash(&self, subject: &WindowSubject) -> u64 {
        subject.used_hash(self.window_uses)
    }

    pub fn layer_hash(&self, subject: &LayerSubject) -> u64 {
        subject.used_hash(self.layer_uses)
    }

    pub fn panel_hash(&self, subject: &PanelSubject) -> u64 {
        subject.used_hash(self.panel_uses)
    }

    /// `--check-config`'s lines for the tables, without the base indent: the count of each table
    /// followed by one more-indented line per rule, then `[panel.effects]`.
    pub fn describe(&self) -> Vec<String> {
        let mut lines = vec![format!("window_rules: {}", self.windows.len())];
        lines.extend(self.windows.iter().zip(&self.openings).map(|(entry, opening)| {
            let line = entry.describe("window_rule");
            if opening.is_empty() {
                line
            } else {
                // A rule that only says how the window opens sets no effect: its `-` goes.
                format!("{} {}", line.strip_suffix(" -").unwrap_or(&line), opening.describe())
            }
        }));
        lines.push(format!("layer_rules: {}", self.layers.len()));
        lines.extend(self.layers.iter().map(|entry| entry.describe("layer_rule")));
        lines.push(format!("panel_rules: {}", self.panels.len()));
        lines.extend(self.panels.iter().map(|entry| entry.describe("panel_rule")));
        lines.push(format!("panel effects: {}", self.panel_effects.describe()));
        lines
    }
}

/// Resolves a window: the window rules in file order (the IPC override, a layer above, is the
/// caller's: [`EffectSet::overlay`]). Defaults: no opacity change, the client's blur request.
pub fn resolve_window(rules: &Rules, subject: &WindowSubject) -> Resolution {
    let mut effects = EffectSet::default();
    let matched = fold(&rules.windows, subject, WindowMatch::matches, &mut effects);
    Resolution { effects, matched }
}

/// What the window rules say about `subject` opening: the `open_*` keys of those that match it,
/// in file order ([`super::opening`]).
pub fn resolve_opening(rules: &Rules, subject: &WindowSubject) -> super::opening::OpenFields {
    let mut open = super::opening::OpenFields::default();
    for (entry, opening) in rules.windows.iter().zip(&rules.openings) {
        if !opening.is_empty() && entry.applies(subject, WindowMatch::matches) {
            open.apply(opening);
        }
    }
    open
}

/// Resolves a layer surface: the layer rules in file order.
pub fn resolve_layer(rules: &Rules, subject: &LayerSubject) -> Resolution {
    let mut effects = EffectSet::default();
    let matched = fold(&rules.layers, subject, LayerMatch::matches, &mut effects);
    Resolution { effects, matched }
}

/// Resolves a panel surface: the built-in kind defaults (the bar's `blur_xray = true`), then
/// `[panel.effects]` `all`, its group, its kind, then the `[[panel_rule]]`s in file order, each
/// later value replacing an earlier one. The lock screen is never blurred (contract L6, §6.4):
/// whatever was accumulated, its blur fields are cleared and `blur` is `off`.
pub fn resolve_panel(rules: &Rules, subject: &PanelSubject) -> Resolution {
    let mut effects = EffectSet::default();
    if subject.kind == PanelKind::Bar {
        effects.blur_xray = Some(true);
    }
    let tables = &rules.panel_effects;
    effects.apply(&tables.all.effects());
    if let Some(group) = subject.kind.group() {
        effects.apply(&tables.group(group).effects());
    }
    if let Some(table) = tables.kind(subject.kind) {
        effects.apply(&table.effects());
    }
    let matched = fold(&rules.panels, subject, PanelMatch::matches, &mut effects);
    if subject.kind == PanelKind::Lock {
        effects.clear(EffectName::Blur);
        effects.blur = Some(BlurSetting::Off);
    }
    Resolution { effects, matched }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse, Config};

    fn config(text: &str) -> Config {
        parse(text).unwrap_or_else(|err| panic!("{err}\n{text}"))
    }

    fn rules(text: &str) -> Rules {
        Rules::from_config(&config(text), &PanelEffects::default())
    }

    fn window(app_id: &str, title: &str) -> WindowSubject {
        WindowSubject {
            app_id: app_id.to_owned(),
            title: title.to_owned(),
            ..WindowSubject::default()
        }
    }

    fn layer(namespace: &str, layer: LayerName) -> LayerSubject {
        LayerSubject {
            namespace: namespace.to_owned(),
            layer,
            output: "DP-1".to_owned(),
            program: None,
        }
    }

    fn panel(kind: PanelKind) -> PanelSubject {
        PanelSubject {
            kind,
            output: "DP-1".to_owned(),
        }
    }

    #[test]
    fn the_rules_that_match_a_window_say_how_it_opens() {
        let rules = rules(
            r#"
            [[window_rule]]
            app_id = "mail"
            opacity = 0.9
            open_workspace = 9
            open_size = "800x600"
            open_focus = false

            [[window_rule]]
            title = "Picture-in-Picture"
            open_position = "100%,100%"
            open_on_top = true
            open_pinned = true

            [[window_rule]]
            app_id = "mail"
            title = "Compose.*"
            open_workspace = "special:compose"
            open_output = "DP-2"
            open_maximized = true

            [[window_rule]]
            app_id = "mail"
            exclude = { title = "Compose.*" }
            open_fullscreen = true
            "#,
        );
        assert!(rules.has_openings());
        let open = |app_id: &str, title: &str| resolve_opening(&rules, &window(app_id, title)).describe();
        assert_eq!(open("mail", "Inbox"), "open_workspace=9 open_size=800x600 open_fullscreen=true open_focus=false");
        // A later rule's key replaces an earlier one's, key by key.
        assert_eq!(
            open("mail", "Compose: hello"),
            "open_workspace=special:compose open_output=DP-2 open_size=800x600 open_maximized=true open_focus=false"
        );
        assert_eq!(open("firefox", "Picture-in-Picture"), "open_position=100%,100% open_on_top=true open_pinned=true");
        assert_eq!(open("kitty", "zsh"), "");
        // Rules that only say how windows look open nothing.
        assert!(!super::tests::rules("[[window_rule]]\napp_id = \"kitty\"\nopacity = 0.9\n").has_openings());
        assert!(!Rules::default().has_openings());
        // What an opening key may hold is checked when the file is read.
        for wrong in [
            "open_size = \"wide\"",
            "open_position = \"left\"",
            "open_workspace = 0",
            "open_output = \"\"",
            "open_focus = \"no\"",
        ] {
            let text = format!("[[window_rule]]\napp_id = \"x\"\n{wrong}\n");
            assert!(parse(&text).is_err(), "{wrong}");
        }
    }

    #[test]
    fn no_rules_resolve_to_nothing() {
        let none = Rules::default();
        assert!(none.is_empty());
        let resolution = resolve_window(&none, &window("kitty", "x"));
        assert_eq!(resolution, Resolution::default());
        assert_eq!(resolution.resolved(), Resolved::NONE);
        assert_eq!(
            resolve_layer(&none, &layer("rofi", LayerName::Top)),
            Resolution::default()
        );
        assert_eq!(resolve_panel(&none, &panel(PanelKind::Toast)), Resolution::default());
    }

    #[test]
    fn rules_run_in_file_order_and_the_later_field_wins() {
        let rules = rules(
            "[[window_rule]]\nopacity = 0.9\nblur_size = 6\n\
             [[window_rule]]\napp_id = \"kitty\"\nopacity = 0.8\nopacity_inactive = 0.7\n\
             [[window_rule]]\napp_id = \"other\"\nopacity = 0.1\n\
             [[window_rule]]\napp_id = \"kitty\"\nblur = true\nblur_size = 9\n",
        );
        let resolution = resolve_window(&rules, &window("kitty", "t"));
        assert_eq!(resolution.matched, [1, 2, 4]);
        let effects = resolution.effects;
        assert_eq!(effects.opacity, Some(0.8), "rule 2 replaced rule 1");
        assert_eq!(effects.opacity_inactive, Some(0.7));
        assert_eq!(effects.blur_size, Some(9.0), "rule 4 replaced rule 1");
        assert_eq!(effects.blur, Some(BlurSetting::On));
        let other = resolve_window(&rules, &window("other", "t"));
        assert_eq!(other.matched, [1, 3]);
        assert_eq!(other.effects.opacity, Some(0.1));
        assert_eq!(other.effects.blur_size, Some(6.0));
        // Fields are per-field, not per-rule: an earlier rule's field survives a later rule that
        // does not mention it.
        let first = resolve_window(&rules, &window("zzz", ""));
        assert_eq!(first.matched, [1]);
    }

    #[test]
    fn a_rule_without_match_fields_matches_everything() {
        let rules = rules("[[window_rule]]\nopacity_inactive = 0.92\n");
        for subject in [
            window("", ""),
            window("kitty", "x"),
            WindowSubject {
                x11: Some(X11Subject::default()),
                ..window("a", "b")
            },
        ] {
            assert_eq!(resolve_window(&rules, &subject).matched, [1]);
        }
    }

    #[test]
    fn unset_gives_earlier_values_back() {
        let rules = rules(
            "[[window_rule]]\nopacity = 0.9\nopacity_inactive = 0.8\nopacity_fullscreen = 0.7\nblur = true\nblur_size = 6\nblur_xray = true\n\
             [[window_rule]]\napp_id = \"a\"\nunset = [\"opacity\"]\n\
             [[window_rule]]\napp_id = \"b\"\nunset = [\"blur\"]\n\
             [[window_rule]]\napp_id = \"c\"\nunset = [\"blur_size\", \"opacity_inactive\"]\n\
             [[window_rule]]\napp_id = \"d\"\nunset = [\"blur\"]\nblur_size = 40\n\
             [[window_rule]]\napp_id = \"e\"\nunset = [\"opacity\"]\n\
             [[window_rule]]\napp_id = \"e\"\nopacity = 0.5\n",
        );
        let effects = |app_id: &str| resolve_window(&rules, &window(app_id, "")).effects;
        let a = effects("a");
        assert_eq!(
            (a.opacity, a.opacity_inactive, a.opacity_fullscreen),
            (None, None, None)
        );
        assert_eq!(a.blur, Some(BlurSetting::On), "`opacity` does not touch blur");
        let b = effects("b");
        assert_eq!(b.opacity, Some(0.9));
        assert_eq!((b.blur, b.blur_size, b.blur_xray), (None, None, None));
        let c = effects("c");
        assert_eq!((c.blur_size, c.opacity_inactive), (None, None));
        assert_eq!(
            (c.blur, c.opacity, c.opacity_fullscreen, c.blur_xray),
            (Some(BlurSetting::On), Some(0.9), Some(0.7), Some(true))
        );
        let d = effects("d");
        assert_eq!(
            (d.blur, d.blur_size, d.blur_xray),
            (None, Some(40.0), None),
            "unset first, then the rule's own"
        );
        let e = effects("e");
        assert_eq!(e.opacity, Some(0.5), "set again after an unset");
        assert_eq!(e.opacity_inactive, None);
    }

    #[test]
    fn lists_are_any_of_and_fields_are_anded() {
        let rules = rules(
            "[[window_rule]]\napp_id = [\"kitty\", \"foot\"]\ntitle = \"vim.*\"\nopacity = 0.5\n\
             [[window_rule]]\napp_id = [\"kitty\", \"foot\"]\nopacity_inactive = 0.6\n",
        );
        assert_eq!(resolve_window(&rules, &window("foot", "vim x")).matched, [1, 2]);
        assert_eq!(resolve_window(&rules, &window("kitty", "bash")).matched, [2]);
        assert!(resolve_window(&rules, &window("alacritty", "vim x")).matched.is_empty());
        assert!(
            resolve_window(&rules, &window("kitty2", "vim x")).matched.is_empty(),
            "whole-value"
        );
    }

    #[test]
    fn exclude_negates() {
        let rules = rules(
            "[[window_rule]]\napp_id = \"firefox\"\nexclude = { title = \"Picture-in-Picture\" }\nopacity = 0.9\n\
             [[window_rule]]\nexclude = { app_id = [\"a\", \"b\"], focused = true }\nblur = true\n\
             [[window_rule]]\nexclude = {}\nopacity_inactive = 0.3\n",
        );
        assert_eq!(resolve_window(&rules, &window("firefox", "Home")).matched, [1, 2, 3]);
        assert_eq!(
            resolve_window(&rules, &window("firefox", "Picture-in-Picture")).matched,
            [2, 3]
        );
        // `exclude` needs every present field: an unfocused `a` is not excluded.
        assert_eq!(resolve_window(&rules, &window("a", "")).matched, [2, 3]);
        let focused = WindowSubject {
            focused: true,
            ..window("a", "")
        };
        assert_eq!(resolve_window(&rules, &focused).matched, [3]);
        let other = WindowSubject {
            focused: true,
            ..window("c", "")
        };
        assert_eq!(resolve_window(&rules, &other).matched, [2, 3]);
        // An `exclude` that names nothing excludes nothing.
        assert_eq!(resolve_window(&rules, &window("x", "")).matched, [2, 3]);
    }

    #[test]
    fn state_fields_compare_exactly() {
        let rules = rules(
            "[[window_rule]]\nfocused = true\nopacity = 0.99\n\
             [[window_rule]]\nfocused = false\nopacity = 0.5\n\
             [[window_rule]]\nurgent = true\nblur = true\n\
             [[window_rule]]\nfullscreen = true\nmaximized = false\nblur = false\n\
             [[window_rule]]\nminimized = true\nxwayland = true\nmodal = true\ndialog = false\nserver_decorated = true\nfloating = true\nopacity_inactive = 0.2\n",
        );
        let matched = |subject: &WindowSubject| resolve_window(&rules, subject).matched;
        assert_eq!(matched(&window("", "")), [2]);
        assert_eq!(
            matched(&WindowSubject {
                focused: true,
                urgent: true,
                ..window("", "")
            }),
            [1, 3]
        );
        assert_eq!(
            matched(&WindowSubject {
                fullscreen: true,
                ..window("", "")
            }),
            [2, 4]
        );
        assert_eq!(
            matched(&WindowSubject {
                fullscreen: true,
                maximized: true,
                ..window("", "")
            }),
            [2]
        );
        let all = WindowSubject {
            minimized: true,
            xwayland: true,
            modal: true,
            server_decorated: true,
            ..window("", "")
        };
        assert_eq!(matched(&all), [2, 5]);
        assert!(!matched(&WindowSubject {
            floating: false,
            ..all.clone()
        })
        .contains(&5));
        assert!(!matched(&WindowSubject { dialog: true, ..all }).contains(&5));
    }

    #[test]
    fn every_window_match_field_matches() {
        let x11 = X11Subject {
            class: "Steam".to_owned(),
            instance: "steamwebhelper".to_owned(),
            types: vec!["normal".to_owned(), "dialog".to_owned()],
        };
        let subject = WindowSubject {
            x11: Some(x11),
            program: Some("steam".to_owned()),
            sandbox_app_id: Some("com.valvesoftware.Steam".to_owned()),
            workspace: "special:magic".to_owned(),
            output: "DP-1".to_owned(),
            tags: vec!["work".to_owned(), "chat".to_owned()],
            xwayland: true,
            ..window("Steam", "Friends List")
        };
        for (key, value, expected) in [
            ("app_id", "Steam", true),
            ("app_id", "steam", false),
            ("title", "Friends.*", true),
            ("title", "Friends", false),
            ("x11_class", "Steam", true),
            ("x11_class", "Stea", false),
            ("x11_instance", "steam.*", true),
            ("x11_type", "dialog", true),
            ("x11_type", "tooltip", false),
            ("program", "steam", true),
            ("program", "stea", false),
            ("sandbox_app_id", "com\\\\.valvesoftware\\\\..*", true),
            ("sandbox_app_id", "org.*", false),
            ("workspace", "special:.*", true),
            ("workspace", "3", false),
            ("output", "DP-1", true),
            ("output", "HDMI-A-1", false),
            ("tag", "chat", true),
            ("tag", "ch", false),
            ("tag", "[wx]ork", true),
        ] {
            let rules = rules(&format!("[[window_rule]]\n{key} = \"{value}\"\nopacity = 0.5\n"));
            let matched = !resolve_window(&rules, &subject).matched.is_empty();
            assert_eq!(matched, expected, "{key} = {value}");
        }
    }

    #[test]
    fn x11_fields_never_match_a_wayland_window() {
        let subject = window("Steam", "x");
        for key in [
            "x11_class",
            "x11_instance",
            "x11_type",
            "program",
            "sandbox_app_id",
            "tag",
        ] {
            // Even the most permissive pattern: the fact does not exist.
            let rules = rules(&format!("[[window_rule]]\n{key} = \".*\"\nopacity = 0.5\n"));
            assert!(resolve_window(&rules, &subject).matched.is_empty(), "{key}");
        }
        // `app_id`, `title`, `workspace` and `output` exist on every window, possibly empty.
        let steam = rules("[[window_rule]]\nx11_class = \".*\"\nexclude = { app_id = \"nope\" }\nopacity = 0.5\n");
        assert!(resolve_window(&steam, &subject).matched.is_empty());
        // An `exclude` on a fact the subject lacks does not match, so the rule applies.
        let steam = rules("[[window_rule]]\nexclude = { x11_class = \"Steam\" }\nopacity = 0.5\n");
        assert_eq!(resolve_window(&steam, &subject).matched, [1]);
        let x11 = WindowSubject {
            x11: Some(X11Subject {
                class: "Steam".to_owned(),
                ..X11Subject::default()
            }),
            ..subject
        };
        assert!(resolve_window(&steam, &x11).matched.is_empty());
    }

    #[test]
    fn layers_match_on_namespace_layer_output_and_program() {
        let rules = rules(
            "[[layer_rule]]\nnamespace = \"rofi\"\nlayer = \"overlay\"\nblur = true\nblur_size = 20\nopacity = 0.95\n\
             [[layer_rule]]\nnamespace = \"quickshell.*\"\nblur = \"client\"\n\
             [[layer_rule]]\nlayer = [\"top\", \"bottom\"]\noutput = \"DP-1\"\nopacity = 0.9\n\
             [[layer_rule]]\nprogram = \"waybar\"\nexclude = { layer = \"background\" }\nblur = false\n",
        );
        let rofi = resolve_layer(&rules, &layer("rofi", LayerName::Overlay));
        assert_eq!(rofi.matched, [1]);
        assert_eq!(rofi.effects.blur_size, Some(20.0));
        assert!(resolve_layer(&rules, &layer("rofi", LayerName::Top)).matched == [3]);
        let qs = resolve_layer(&rules, &layer("quickshell.bar", LayerName::Top));
        assert_eq!(qs.matched, [2, 3]);
        assert_eq!(qs.resolved().blur, BlurMode::Client);
        assert_eq!(qs.effects.opacity, Some(0.9));
        let elsewhere = LayerSubject {
            output: "HDMI-A-1".to_owned(),
            ..layer("x", LayerName::Top)
        };
        assert!(resolve_layer(&rules, &elsewhere).matched.is_empty());
        let bar = LayerSubject {
            program: Some("waybar".to_owned()),
            ..layer("bar", LayerName::Top)
        };
        assert_eq!(resolve_layer(&rules, &bar).matched, [3, 4]);
        let background = LayerSubject {
            program: Some("waybar".to_owned()),
            ..layer("bar", LayerName::Background)
        };
        assert!(resolve_layer(&rules, &background).matched.is_empty());
        let unknown = layer("other", LayerName::Bottom);
        assert!(
            resolve_layer(
                &rules,
                &LayerSubject {
                    program: None,
                    ..unknown
                }
            )
            .matched
                == [3]
        );
    }

    #[test]
    fn panel_rules_match_on_kind_groups_and_output() {
        let rules = rules(
            "[[panel_rule]]\nkind = [\"toast\", \"tooltip\"]\noutput = \"DP-1\"\nopacity = 0.9\n\
             [[panel_rule]]\nkind = \"popups\"\nblur = true\n\
             [[panel_rule]]\nkind = \"all\"\nexclude = { kind = \"lock\" }\nblur_size = 30\n\
             [[panel_rule]]\nkind = [\"menus\", \"covers\"]\nopacity = 0.8\n",
        );
        let matched = |kind| resolve_panel(&rules, &panel(kind)).matched;
        assert_eq!(matched(PanelKind::Toast), [1, 3]);
        assert_eq!(matched(PanelKind::Launcher), [2, 3]);
        assert_eq!(
            matched(PanelKind::Popup),
            [2, 3],
            "the catch-all is in `popups` and `all`"
        );
        assert_eq!(matched(PanelKind::TrayMenu), [3, 4]);
        assert_eq!(matched(PanelKind::PowerGrid), [3, 4]);
        assert_eq!(matched(PanelKind::Bar), [3]);
        assert_eq!(matched(PanelKind::Lock), Vec::<u32>::new());
        let other_output = PanelSubject {
            output: "HDMI-A-1".to_owned(),
            ..panel(PanelKind::Toast)
        };
        assert_eq!(resolve_panel(&rules, &other_output).matched, [3]);
    }

    #[test]
    fn panel_resolution_order_is_defaults_all_group_kind_rules() {
        let text = "[[panel_rule]]\nkind = \"launcher\"\nblur_size = 50\n";
        let effects: PanelEffects = toml::from_str(
            "[all]\nblur = true\nblur_size = 10\nopacity = 0.99\n[popups]\nblur_size = 20\nopacity = 0.98\n\
             [launcher]\nblur_size = 30\n[bar]\nblur_xray = false\n[task_menu]\nopacity = 0.5\n",
        )
        .unwrap();
        let with = Rules::from_config(&config(text), &effects);
        let launcher = resolve_panel(&with, &panel(PanelKind::Launcher));
        assert_eq!(launcher.effects.blur, Some(BlurSetting::On), "from all");
        assert_eq!(launcher.effects.opacity, Some(0.98), "the group over all");
        assert_eq!(
            launcher.effects.blur_size,
            Some(50.0),
            "the rule over the kind over the group over all"
        );
        assert_eq!(launcher.matched, [1]);
        let calendar = resolve_panel(&with, &panel(PanelKind::Calendar));
        assert_eq!(calendar.effects.blur_size, Some(20.0));
        assert!(calendar.matched.is_empty());
        let popup = resolve_panel(&with, &panel(PanelKind::Popup));
        assert_eq!(
            (popup.effects.blur_size, popup.effects.opacity),
            (Some(20.0), Some(0.98))
        );
        assert_eq!(
            resolve_panel(&with, &panel(PanelKind::TaskMenu)).effects.opacity,
            Some(0.5)
        );
        assert_eq!(
            resolve_panel(&with, &panel(PanelKind::Toast)).effects.blur_size,
            Some(10.0)
        );
        // The bar's built-in `blur_xray = true`, overridable by a table and unset-able.
        assert_eq!(
            resolve_panel(&Rules::default(), &panel(PanelKind::Bar))
                .effects
                .blur_xray,
            Some(true)
        );
        assert_eq!(
            resolve_panel(&with, &panel(PanelKind::Bar)).effects.blur_xray,
            Some(false)
        );
        assert_eq!(
            resolve_panel(&Rules::default(), &panel(PanelKind::Launcher))
                .effects
                .blur_xray,
            None
        );
        let unset = rules("[[panel_rule]]\nkind = \"bar\"\nunset = [\"blur_xray\"]\n");
        assert_eq!(resolve_panel(&unset, &panel(PanelKind::Bar)).effects.blur_xray, None);
    }

    #[test]
    fn the_lock_screen_is_never_blurred() {
        let effects: PanelEffects = toml::from_str("[all]\nblur = true\nopacity = 0.9\nblur_size = 40\n").unwrap();
        let rules = Rules::from_config(&config("[[panel_rule]]\nkind = \"popups\"\nblur = true\n"), &effects);
        let lock = resolve_panel(&rules, &panel(PanelKind::Lock));
        assert_eq!(lock.effects.opacity, Some(0.9), "opacity is supported");
        assert_eq!(lock.effects.blur, Some(BlurSetting::Off));
        assert_eq!(lock.effects.blur_size, None);
        assert_eq!(lock.resolved().blur, BlurMode::Off);
        assert_eq!(
            resolve_panel(&rules, &panel(PanelKind::Launcher)).resolved().blur,
            BlurMode::On
        );
    }

    #[test]
    fn uses_bits_follow_the_rules() {
        let none = rules("[[window_rule]]\napp_id = \"kitty\"\nopacity = 0.9\n");
        assert_eq!(none.window_uses(), WindowUses::APP_ID);
        assert!(!none.uses_title() && !none.uses_focus() && !none.uses_urgent() && !none.uses_workspace());
        assert!(!none.uses_tag() && !none.uses_state() && !none.uses_parent());
        let all = rules(
            "[[window_rule]]\ntitle = \"a\"\nopacity = 0.9\n\
             [[window_rule]]\nexclude = { focused = true, urgent = false }\nopacity = 0.9\n\
             [[window_rule]]\nworkspace = \"1\"\ntag = \"t\"\nmodal = true\nopacity = 0.9\n\
             [[window_rule]]\nfullscreen = true\nopacity = 0.9\n",
        );
        assert!(all.uses_title() && all.uses_focus() && all.uses_urgent() && all.uses_workspace());
        assert!(
            all.uses_tag() && all.uses_state() && all.uses_parent(),
            "exclude counts too"
        );
        let output = rules("[[window_rule]]\noutput = \"DP-1\"\nopacity = 0.9\n");
        assert!(output.uses_workspace());
        let layers = rules("[[layer_rule]]\nnamespace = \"a\"\nlayer = \"top\"\nopacity = 0.9\n");
        assert_eq!(layers.layer_uses(), LayerUses::NAMESPACE | LayerUses::LAYER);
        let panels = rules("[[panel_rule]]\nkind = \"bar\"\nopacity = 0.9\n");
        assert_eq!(panels.panel_uses(), PanelUses::KIND);
        let panels = rules("[[panel_rule]]\noutput = \"DP-1\"\nopacity = 0.9\n");
        assert_eq!(panels.panel_uses(), PanelUses::KIND | PanelUses::OUTPUT);
    }

    #[test]
    fn the_hash_ignores_what_no_rule_reads() {
        let by_app = rules("[[window_rule]]\napp_id = \"kitty\"\nopacity = 0.9\n");
        let before = window("kitty", "one");
        let retitled = window("kitty", "two");
        assert_eq!(
            by_app.window_hash(&before),
            by_app.window_hash(&retitled),
            "a retitle costs nothing"
        );
        let focused = WindowSubject {
            focused: true,
            urgent: true,
            tags: vec!["x".to_owned()],
            ..before.clone()
        };
        assert_eq!(by_app.window_hash(&before), by_app.window_hash(&focused));
        assert_ne!(by_app.window_hash(&before), by_app.window_hash(&window("foot", "one")));
        let by_title = rules("[[window_rule]]\ntitle = \".*vim\"\nopacity = 0.9\n");
        assert_ne!(by_title.window_hash(&before), by_title.window_hash(&retitled));
        assert_eq!(
            by_title.window_hash(&before),
            by_title.window_hash(&window("other", "one"))
        );
        let by_focus = rules("[[window_rule]]\nfocused = true\nopacity = 0.9\n");
        assert_ne!(by_focus.window_hash(&before), by_focus.window_hash(&focused));
        assert_eq!(by_focus.window_hash(&before), by_focus.window_hash(&retitled));
        let by_tag = rules("[[window_rule]]\ntag = \"t\"\nopacity = 0.9\n");
        let tagged = WindowSubject {
            tags: vec!["t".to_owned()],
            ..before.clone()
        };
        assert_ne!(by_tag.window_hash(&before), by_tag.window_hash(&tagged));
        let by_x11 = rules("[[window_rule]]\nx11_class = \"a\"\nopacity = 0.9\n");
        let x11 = WindowSubject {
            x11: Some(X11Subject {
                class: "a".to_owned(),
                ..X11Subject::default()
            }),
            ..before.clone()
        };
        assert_ne!(by_x11.window_hash(&before), by_x11.window_hash(&x11));
        // Equal hashes never mean a different resolution: the hash covers every fact a rule reads.
        let everything = rules(
            "[[window_rule]]\napp_id = \"a\"\ntitle = \"b\"\nprogram = \"c\"\nsandbox_app_id = \"d\"\nxwayland = true\nfocused = true\n\
             fullscreen = true\nmaximized = true\nminimized = true\nurgent = true\nfloating = true\nmodal = true\ndialog = true\n\
             server_decorated = true\nworkspace = \"1\"\noutput = \"o\"\ntag = \"t\"\nx11_instance = \"i\"\nx11_type = \"normal\"\nopacity = 0.9\n",
        );
        assert_eq!(everything.window_uses(), WindowUses::all() & !WindowUses::X11_CLASS);
        let base = everything.window_hash(&before);
        let variants = [
            WindowSubject {
                app_id: "z".into(),
                ..before.clone()
            },
            WindowSubject {
                title: "z".into(),
                ..before.clone()
            },
            WindowSubject {
                program: Some("z".into()),
                ..before.clone()
            },
            WindowSubject {
                sandbox_app_id: Some("z".into()),
                ..before.clone()
            },
            WindowSubject {
                xwayland: true,
                ..before.clone()
            },
            WindowSubject {
                focused: true,
                ..before.clone()
            },
            WindowSubject {
                fullscreen: true,
                ..before.clone()
            },
            WindowSubject {
                maximized: true,
                ..before.clone()
            },
            WindowSubject {
                minimized: true,
                ..before.clone()
            },
            WindowSubject {
                urgent: true,
                ..before.clone()
            },
            WindowSubject {
                floating: false,
                ..before.clone()
            },
            WindowSubject {
                modal: true,
                ..before.clone()
            },
            WindowSubject {
                dialog: true,
                ..before.clone()
            },
            WindowSubject {
                server_decorated: true,
                ..before.clone()
            },
            WindowSubject {
                workspace: "z".into(),
                ..before.clone()
            },
            WindowSubject {
                output: "z".into(),
                ..before.clone()
            },
            WindowSubject {
                tags: vec!["z".into()],
                ..before.clone()
            },
            WindowSubject {
                x11: Some(X11Subject {
                    instance: "z".into(),
                    ..X11Subject::default()
                }),
                ..before.clone()
            },
            WindowSubject {
                x11: Some(X11Subject {
                    types: vec!["z".into()],
                    ..X11Subject::default()
                }),
                ..before.clone()
            },
        ];
        for (at, variant) in variants.iter().enumerate() {
            assert_ne!(everything.window_hash(variant), base, "variant {at}");
        }
        assert_eq!(everything.window_hash(&before), base, "stable");
    }

    #[test]
    fn layer_and_panel_hashes_cover_what_their_rules_read() {
        let layers = rules("[[layer_rule]]\nnamespace = \"a\"\nopacity = 0.9\n");
        let base = layer("a", LayerName::Top);
        assert_eq!(
            layers.layer_hash(&base),
            layers.layer_hash(&layer("a", LayerName::Overlay))
        );
        assert_ne!(layers.layer_hash(&base), layers.layer_hash(&layer("b", LayerName::Top)));
        let by_layer = rules("[[layer_rule]]\nlayer = \"top\"\nopacity = 0.9\n");
        assert_ne!(
            by_layer.layer_hash(&base),
            by_layer.layer_hash(&layer("a", LayerName::Overlay))
        );
        let panels = rules("[[panel_rule]]\nkind = \"bar\"\nopacity = 0.9\n");
        let moved = PanelSubject {
            output: "HDMI-A-1".to_owned(),
            ..panel(PanelKind::Bar)
        };
        assert_eq!(panels.panel_hash(&panel(PanelKind::Bar)), panels.panel_hash(&moved));
        assert_ne!(
            panels.panel_hash(&panel(PanelKind::Bar)),
            panels.panel_hash(&panel(PanelKind::Toast))
        );
        let by_output = rules("[[panel_rule]]\noutput = \"DP-1\"\nopacity = 0.9\n");
        assert_ne!(
            by_output.panel_hash(&panel(PanelKind::Bar)),
            by_output.panel_hash(&moved)
        );
    }

    #[test]
    fn opacity_variants_pick_fullscreen_then_inactive_then_opacity() {
        let resolved = |text: &str| resolve_window(&rules(text), &window("", "")).resolved();
        let all = resolved("[[window_rule]]\nopacity = 0.9\nopacity_inactive = 0.8\nopacity_fullscreen = 0.7\n");
        assert_eq!(all.opacity_for(true, false), 0.9);
        assert_eq!(all.opacity_for(false, false), 0.8);
        assert_eq!(all.opacity_for(true, true), 0.7);
        assert_eq!(all.opacity_for(false, true), 0.7, "fullscreen beats inactive");
        let inactive_only = resolved("[[window_rule]]\nopacity_inactive = 0.8\n");
        assert_eq!(inactive_only.opacity_for(true, false), 1.0);
        assert_eq!(inactive_only.opacity_for(false, false), 0.8);
        assert_eq!(
            inactive_only.opacity_for(false, true),
            0.8,
            "no fullscreen value: the inactive one"
        );
        let fullscreen_only = resolved("[[window_rule]]\nopacity = 0.6\nopacity_fullscreen = 1.0\n");
        assert_eq!(fullscreen_only.opacity_for(true, true), 1.0);
        assert_eq!(fullscreen_only.opacity_for(false, true), 1.0);
        assert_eq!(fullscreen_only.opacity_for(false, false), 0.6);
        assert_eq!(Resolved::NONE.opacity_for(false, true), 1.0);
        assert!(all.sets_opacity() && !Resolved::NONE.sets_opacity());
    }

    #[test]
    fn blur_modes_and_parameters_fall_back_to_the_global_look() {
        let resolved = |text: &str| resolve_window(&rules(text), &window("", "")).resolved();
        assert_eq!(resolved("").blur, BlurMode::Default);
        assert_eq!(resolved("[[window_rule]]\nblur = true\n").blur, BlurMode::On);
        assert_eq!(resolved("[[window_rule]]\nblur = \"off\"\n").blur, BlurMode::Off);
        assert_eq!(resolved("[[window_rule]]\nblur = \"client\"\n").blur, BlurMode::Client);
        let global = BlurConfig::default();
        let untouched = Resolved::NONE.look.over(&global);
        assert_eq!((untouched.size, untouched.passes, untouched.xray), (12.0, 3, false));
        assert_eq!(
            (untouched.noise, untouched.brightness, untouched.contrast),
            (0.0117, 0.8172, 0.8916)
        );
        assert_eq!(
            (untouched.vibrancy, untouched.vibrancy_darkness, untouched.radius),
            (0.1696, 0.0, None)
        );
        let look = resolved(
            "[[window_rule]]\nblur_size = 6\nblur_passes = 2\nblur_noise = 0.05\nblur_brightness = 1\nblur_contrast = 1\n\
             blur_vibrancy = 0\nblur_xray = true\nblur_radius = 8\n",
        )
        .look
        .over(&global);
        assert_eq!(
            (look.size, look.passes, look.noise, look.brightness),
            (6.0, 2, 0.05, 1.0)
        );
        assert_eq!(
            (look.contrast, look.vibrancy, look.xray, look.radius),
            (1.0, 0.0, true, Some(8.0))
        );
        let partial = resolved("[[window_rule]]\nblur_size = 40\n").look.over(&global);
        assert_eq!((partial.size, partial.passes), (40.0, 3), "field by field");
    }

    #[test]
    fn an_override_laid_over_a_resolution_wins_per_field() {
        let mut set = resolve_window(&rules("[[window_rule]]\nopacity = 0.9\nblur = true\n"), &window("", "")).effects;
        set.overlay(&EffectSet {
            opacity: Some(0.4),
            ..EffectSet::default()
        });
        assert_eq!((set.opacity, set.blur), (Some(0.4), Some(BlurSetting::On)));
    }

    #[test]
    fn describe_lists_the_tables_with_lines_and_effects() {
        let mut config = config(
            "[[window_rule]]\napp_id = \"kitty\"\nopacity = 0.92\nopacity_inactive = 0.85\nblur = true\nblur_size = 6\n\
             [[layer_rule]]\nnamespace = \"rofi\"\nlayer = \"overlay\"\nblur = true\nblur_size = 20\nopacity = 0.95\n",
        );
        config.window_rule[0].line.0 = 40;
        let effects: PanelEffects =
            toml::from_str("[bar]\nblur = true\nblur_size = 30\n[popups]\nblur = true\n").unwrap();
        let lines = Rules::from_config(&config, &effects).describe();
        assert_eq!(
            lines,
            [
                "window_rules: 1",
                "  window_rule 1 (line 40): app_id=^(?:kitty)$ -> opacity=0.92 opacity_inactive=0.85 blur=on blur_size=6",
                "layer_rules: 1",
                "  layer_rule 1 (line 7): namespace=^(?:rofi)$ layer=[overlay] -> opacity=0.95 blur=on blur_size=20",
                "panel_rules: 0",
                "panel effects: popups(blur=on) bar(blur=on blur_size=30)",
            ]
        );
    }
}
