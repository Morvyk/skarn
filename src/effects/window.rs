//! The effective effects of a window: where the rules' result lives and when it is recomputed
//! (contract §2.6).
//!
//! [`WindowEffects`] sits in the window's user data, next to [`crate::window::WindowFacts`], so it
//! lives exactly as long as the window. It keeps the rules' [`Resolution`], the IPC's override
//! (`set-window-opacity`, `set-window-blur`), which wins over every rule and survives reloads, and
//! the hash of the facts the rules read, which lets an evaluation be skipped. The renderer reads
//! [`resolved`]; it never runs the engine.
//!
//! The evaluation runs from [`Skarn::effects_window_changed`] (the body of
//! [`Skarn::on_window_changed`]: map, retitle, state, workspace, urgency, parent),
//! [`Skarn::effects_focus_changed`], [`Skarn::effects_tags_changed`] and
//! [`Skarn::effects_apply_config`], and only when a rule reads what changed.

use std::cell::RefCell;

use smithay::{desktop::Window, wayland::seat::WaylandFocus};

use super::{
    config::BlurSetting,
    rules::{resolve_window, BlurMode, EffectSet, Resolution, Resolved, WindowUses},
};
use crate::{hooks::WindowChange, state::Skarn};

/// What the IPC set on a window, over its rules (contract §2.5, §8.1): an opacity that replaces all
/// three variants, and a blur setting.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EffectOverride {
    pub opacity: Option<f32>,
    pub blur: Option<BlurSetting>,
}

impl EffectOverride {
    /// Whether nothing is overridden.
    #[allow(dead_code)] // Nothing asks yet: the IPC reads the two halves.
    pub fn is_empty(&self) -> bool {
        self.opacity.is_none() && self.blur.is_none()
    }

    /// The override as the top layer of the resolution.
    fn to_set(self) -> EffectSet {
        EffectSet {
            opacity: self.opacity,
            opacity_inactive: self.opacity,
            opacity_fullscreen: self.opacity,
            blur: self.blur,
            ..EffectSet::default()
        }
    }
}

/// What `set-window-blur` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlurRequest {
    On,
    Off,
    /// Only where the client asks.
    Client,
    /// Off when the window is blurred now (`on`), on otherwise.
    Toggle,
    /// Back to the rules.
    Reset,
}

#[derive(Debug, Default)]
struct Inner {
    /// The hash of the facts the rules read and the generation the resolution was made under;
    /// `None` until the window was evaluated once.
    stamp: Option<(u64, u64)>,
    /// What the window rules said.
    rules: Resolution,
    over: EffectOverride,
    /// The rules' effects with the override over them: what the renderer reads.
    effective: EffectSet,
}

impl Inner {
    fn restack(&mut self) {
        let mut effective = self.rules.effects;
        effective.overlay(&self.over.to_set());
        self.effective = effective;
    }
}

/// The effective effects of one window, in its user data.
#[derive(Debug, Default)]
pub struct WindowEffects {
    inner: RefCell<Inner>,
}

impl WindowEffects {
    /// The effects of `window`, empty the first time they are asked for.
    pub fn of(window: &Window) -> &WindowEffects {
        window.user_data().insert_if_missing(WindowEffects::default);
        window
            .user_data()
            .get::<WindowEffects>()
            .expect("the window effects were inserted above")
    }

    /// Whether the window was evaluated at least once.
    pub fn evaluated(&self) -> bool {
        self.inner.borrow().stamp.is_some()
    }

    /// What the renderer reads: the effective effects, the override included.
    pub fn resolved(&self) -> Resolved {
        self.inner.borrow().effective.resolved()
    }

    /// The effective effects, the override included.
    #[allow(dead_code)] // The renderer and the IPC read [`WindowEffects::resolved`].
    pub fn effects(&self) -> EffectSet {
        self.inner.borrow().effective
    }

    /// The 1-based indexes (file order) of the `[[window_rule]]`s that matched.
    pub fn matched(&self) -> Vec<u32> {
        self.inner.borrow().rules.matched.clone()
    }

    /// What the IPC overrode.
    pub fn override_(&self) -> EffectOverride {
        self.inner.borrow().over
    }

    /// Whether a resolution made for `hash` under `generation` is already the stored one.
    fn is_current(&self, hash: u64, generation: u64) -> bool {
        self.inner.borrow().stamp == Some((hash, generation))
    }

    /// Stores a fresh resolution; `true` when the effective effects changed by it.
    fn store(&self, hash: u64, generation: u64, rules: Resolution) -> bool {
        let mut inner = self.inner.borrow_mut();
        let before = (inner.effective, inner.rules.matched.clone());
        inner.stamp = Some((hash, generation));
        inner.rules = rules;
        inner.restack();
        (inner.effective, inner.rules.matched.clone()) != before
    }

    /// Changes the override with `change`; `true` when the effective effects changed by it.
    fn set_override(&self, change: impl FnOnce(&mut EffectOverride)) -> bool {
        let mut inner = self.inner.borrow_mut();
        let before = inner.effective;
        change(&mut inner.over);
        inner.restack();
        inner.effective != before
    }
}

/// What the renderer reads for `window`: [`Resolved::NONE`] until it was evaluated.
pub fn resolved(window: &Window) -> Resolved {
    window
        .user_data()
        .get::<WindowEffects>()
        .map_or(Resolved::NONE, WindowEffects::resolved)
}

impl Skarn {
    /// Runs the window rules over `window` unless the facts they read are the ones the stored
    /// resolution was made from. `true` when the effective effects changed, which has repainted and
    /// marked the window for the IPC.
    pub fn effects_evaluate_window(&mut self, window: &Window) -> bool {
        let uses = self.effects.rules().window_uses();
        let data = WindowEffects::of(window);
        let generation = self.effects.generation();
        let subject = self.window_subject(window, uses);
        let hash = self.effects.rules().window_hash(&subject);
        if data.is_current(hash, generation) {
            self.effects.count_skip();
            return false;
        }
        self.effects.count_window();
        let resolution = resolve_window(self.effects.rules(), &subject);
        let changed = data.store(hash, generation, resolution);
        if changed {
            self.effects_window_repaint(window);
        }
        changed
    }

    /// A window's effects changed: Smithay damages the alpha change itself, but only once a frame
    /// is asked for; the IPC rebuilds the window's object.
    fn effects_window_repaint(&mut self, window: &Window) {
        match window.wl_surface() {
            Some(surface) => self.schedule_repaint_for_surface(&surface),
            None => self.schedule_repaint_all(),
        }
        self.ipc.touch_window(window);
    }

    /// Whether `change` of a window is one some rule reads (or the window was never evaluated):
    /// a retitle with no `title` match, a move or a resize costs nothing.
    fn effects_wants(&self, window: &Window, change: WindowChange) -> bool {
        let uses = self.effects.rules().window_uses();
        if !WindowEffects::of(window).evaluated() {
            return true;
        }
        let rules = self.effects.rules();
        (change.contains(WindowChange::TITLE) && rules.uses_title())
            || (change.contains(WindowChange::APP_ID)
                && uses.intersects(WindowUses::APP_ID | WindowUses::X11_CLASS | WindowUses::X11_INSTANCE))
            || (change.contains(WindowChange::STATE) && (rules.uses_state() || rules.uses_focus()))
            || (change.intersects(WindowChange::WORKSPACE | WindowChange::OUTPUTS) && rules.uses_workspace())
            || (change.contains(WindowChange::URGENT) && rules.uses_urgent())
            || (change.contains(WindowChange::PARENT) && rules.uses_parent())
    }

    /// The body of [`Skarn::on_window_changed`] for the effects. The first change a window reports
    /// (it is mapped by then) evaluates it.
    pub fn effects_window_changed(&mut self, window: &Window, change: WindowChange) {
        if self.effects_wants(window, change) {
            self.effects_evaluate_window(window);
        }
    }

    /// A tag of `window` was added or removed (`tag-window`).
    pub fn effects_tags_changed(&mut self, window: &Window) {
        if self.effects.rules().uses_tag() || !WindowEffects::of(window).evaluated() {
            self.effects_evaluate_window(window);
        }
    }

    /// The body of [`Skarn::on_focus_changed`]: the window that lost the focus and the one that
    /// got it are evaluated again when a rule matches on `focused`. Runs after the IPC followed the
    /// focus, which is where the subject reads it from.
    pub fn effects_focus_changed(&mut self) {
        let new = self.ipc.active.get().cloned();
        let old = std::mem::replace(&mut self.effects.focused, new.clone());
        if old == new || !self.effects.rules().uses_focus() {
            return;
        }
        for window in old.iter().chain(new.iter()) {
            self.effects_evaluate_window(window);
        }
    }

    /// `window` is gone: the evaluation must not keep it alive as the focused one.
    pub fn effects_window_closed(&mut self, window: &Window) {
        if self.effects.focused.as_ref() == Some(window) {
            self.effects.focused = None;
        }
    }

    /// The configuration was applied (startup and every reload): the rules are rebuilt, the
    /// generation moves on, and every window and layer surface is evaluated again (their overrides
    /// stay). Panel surfaces notice the generation when they next paint.
    pub fn effects_apply_config(&mut self, config: &crate::config::Config) {
        self.effects.apply_config(config);
        // The globals are made before the file is read (`Skarn::new` has the defaults), and startup
        // does not go through `reload_config`: bring what they advertise in line with `[blur]`, so a
        // client binding after startup is not told `blur` under `client_requests = false`.
        if self
            .background_effect
            .set_blur_capability(crate::effects::client::client_requests_allowed(&config.blur))
        {
            self.schedule_repaint_all();
        }
        // The panel's surfaces resolve against their own share of the rules (EFX.9).
        self.panel.host.set_effects(self.effects.panel_rules());
        let windows: Vec<Window> = self.managed_windows().cloned().collect();
        for window in &windows {
            self.effects_evaluate_window(window);
        }
        self.effects_reevaluate_layers();
    }

    /// `skarn msg set-window-opacity`: `Some(opacity)` overrides all three opacity variants of
    /// `window` until `None` (reset) or until it closes; it wins over rules and survives reloads.
    /// An opacity outside `0.1 ..= 1.0` (or not a number) is refused, as the config refuses it.
    /// `Ok(true)` when the effective effects changed.
    pub fn set_window_opacity(&mut self, window: &Window, opacity: Option<f32>) -> Result<bool, String> {
        if let Some(opacity) = opacity {
            if !(0.1..=1.0).contains(&opacity) {
                return Err(format!("opacity {opacity} is outside 0.1 ..= 1.0"));
            }
        }
        let changed = WindowEffects::of(window).set_override(|over| over.opacity = opacity);
        if changed {
            self.effects_window_repaint(window);
        }
        Ok(changed)
    }

    /// `skarn msg set-window-blur`: overrides the blur setting of `window` (the rule's `blur_*`
    /// parameters stay). `true` when the effective effects changed.
    pub fn set_window_blur(&mut self, window: &Window, request: BlurRequest) -> bool {
        let data = WindowEffects::of(window);
        let setting = match request {
            BlurRequest::On => Some(BlurSetting::On),
            BlurRequest::Off => Some(BlurSetting::Off),
            BlurRequest::Client => Some(BlurSetting::Client),
            BlurRequest::Toggle => Some(if data.resolved().blur == BlurMode::On {
                BlurSetting::Off
            } else {
                BlurSetting::On
            }),
            BlurRequest::Reset => None,
        };
        let changed = data.set_override(|over| over.blur = setting);
        if changed {
            self.effects_window_repaint(window);
        }
        changed
    }
}
