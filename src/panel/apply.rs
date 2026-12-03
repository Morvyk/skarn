//! Where the panel's intents become effects, and the UI's look at what changed (03 §5, contract
//! A2): the one place the components' wishes touch the compositor.
//!
//! [`Skarn::panel_apply`] runs whenever the host flushes (after every input event on a panel
//! surface, a hover timer, a hook's wake-up) and from [`Skarn::panel_ui_refresh`]. It brings the
//! components' [`World`](super::component::World) up to date (the theme, the surfaces the host
//! opened, the [`DeskView`](super::desk::DeskView) a hook marked dirty, the wall time), then
//! drains what input queued, in order: the widgets' activations ([`ShellHost::take_events`]), the
//! keys the kit's navigation left ([`ShellHost::take_keys`]), the text pasted into fields
//! ([`Skarn::take_pastes`]) and the surfaces the host closed ([`ShellHost::dismissed`]); each goes
//! to the component, popup or menu whose surface it names, and what that returns is applied at
//! once. Queued items naming a surface that is gone are dropped. Last, the tooltip follows the
//! host's hover timing ([`super::tooltip`]).
//!
//! While a stand-in fills the surfaces (the host's own tests and previews), the queues are its
//! owner's and nothing here runs.
//!
//! [`ShellHost::take_events`]: super::host::ShellHost::take_events
//! [`ShellHost::take_keys`]: super::host::ShellHost::take_keys
//! [`ShellHost::dismissed`]: super::host::ShellHost::dismissed

use std::time::Duration;

use skarn_ipc::action::PanelPopupName;
use skarn_panel_proto::panel::{Service, ServiceState};
use smithay::{input::keyboard::Keysym, utils::Point};
use tracing::{debug, info, warn};

use super::{
    component::{Intent, OpenMenu, OpenPopup, PanelActivation, PopupId, UiSurface},
    config::PanelConfigDiff,
    core::PanelEvent,
    host::{Band, CrossAlign, Edge, KeyboardMode, Place, ShadowStyle, ShellId, SurfaceSpec},
};
use crate::{
    ipc::actions::{ActionContext, ActionStart},
    selection::{PASTE_LIMIT, PASTE_TIMEOUT},
    state::Skarn,
    ui::{
        kit::{
            text_edit::{FieldKey, TextEdit},
            time::Transition,
            widgets::menu::{MenuInput, MenuStack},
            WidgetId,
        },
        UiKey,
    },
};

/// What [`Skarn::panel_toggle_action`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelToggle {
    /// The popup opened, or closed as the one open there.
    Toggled,
    /// The output has no bar (`[panel] outputs`, or not set up yet).
    NoBar,
    /// No component of this build has that popup yet.
    NotYet,
}

impl Skarn {
    /// The UI's turn: called by [`Skarn::panel_refresh`] at most once per main-loop turn, when
    /// the helper's replicas changed or a transient event arrived. The components copy what they
    /// draw from the replicas ([`Component::model_changed`](super::component::Component)), told
    /// which domains changed ([`World::changed`](super::component::World)); then the UI takes the
    /// core's transient events ([`Skarn::panel_take_changes`], L32), gives each to every component
    /// and the open popup, lets the components act on them
    /// ([`Component::helper_events`](super::component::Component): the tray's menus), and gives a
    /// notification that arrived to the toasts (CMP.9).
    pub fn panel_ui_refresh(&mut self) {
        if self.panel.stand_in.is_some() {
            return;
        }
        let (changed, events) = self.panel_take_changes();
        // What the latest-wins controls show, before the components look (CMP.10).
        self.panel.ui.world.controls = self.panel_controls_shown();
        #[cfg(test)]
        {
            let heard = &mut self.panel.ui.heard;
            heard.0 |= changed;
            heard.1.extend(events.iter().cloned());
        }
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        ui.world.changed = changed;
        let model = &panel.core.model;
        let mut bars = false;
        for component in &mut ui.components {
            bars |= component.model_changed(model, &ui.world);
        }
        let mut popup = ui
            .popup
            .as_mut()
            .is_some_and(|open| open.popup.model_changed(model, &ui.world));
        for event in &events {
            for component in &mut ui.components {
                bars |= component.panel_event(event, &ui.world);
            }
            if let Some(open) = ui.popup.as_mut() {
                popup |= open.popup.panel_event(event, &ui.world);
            }
        }
        if bars {
            ui.bump_bars(&mut panel.host);
        }
        if let Some(id) = ui.popup.as_ref().map(|open| open.id).filter(|_| popup) {
            ui.bump(&mut panel.host, id);
        }
        // What the components do about the events (the tray's menus answer and change).
        let mut intents = Vec::new();
        let ui = &mut self.panel.ui;
        for component in &mut ui.components {
            intents.extend(component.helper_events(&events, &ui.world));
        }
        // What the open popup wants done of the events (the launcher's answers, CMP.7).
        if let Some(open) = ui.popup.as_mut() {
            intents.extend(open.popup.take_intents());
        }
        self.panel_apply_intents(intents, None);
        self.panel_toasts_model_changed();
        // A Bluetooth prompt a nearby device caused opens the popup (bt_* block).
        if changed.contains(skarn_panel_proto::common::DomainSet::BLUETOOTH) {
            self.panel_bt_prompt_open();
        }
        // The lock screen's (CMP.14): logind's `Lock`, the sleep notice, the unlock attempts.
        self.panel_lock_events(&events);
        // The polkit dialog's (CMP.15): a request to show, PAM's prompts, the results.
        self.panel_polkit_events(&events);
        for event in events {
            match event {
                PanelEvent::NotificationArrived { id, replaced } => self.panel_notification_arrived(id, replaced),
                // The Bluetooth popup says it itself while it is open (bt_* block).
                PanelEvent::BtAttemptFailed { name, op, failure } => self.panel_bt_attempt_failed(&name, op, &failure),
                PanelEvent::NetAttemptFailed { name, failure } => self.panel_net_failed(&name, &failure),
                _ => {}
            }
        }
        self.panel_apply();
    }

    /// Brings the components' world up to date and drains what input queued for them (see the
    /// module documentation). Cheap when nothing happened; never re-entered (an effect it
    /// applies may flush the host, whose flush calls it: that call returns at once and the
    /// flush that follows picks up what is left).
    pub fn panel_apply(&mut self) {
        if self.panel.stand_in.is_some() || self.panel.ui.applying {
            return;
        }
        if !self.panel.enabled && self.panel.ui.surfaces.is_empty() {
            return;
        }
        self.panel.ui.applying = true;
        self.panel_ui_sync();

        let events = self.panel.host.take_events();
        for (id, widget, how) in events {
            self.panel_ui_event(id, widget, how);
        }
        let keys = self.panel.host.take_keys();
        for (id, key) in keys {
            self.panel_ui_key(id, key);
        }
        for (id, text) in self.take_pastes() {
            self.panel_ui_paste(id, text);
        }
        let dismissed = self.panel.host.dismissed();
        for id in dismissed {
            self.panel_ui_dismissed(id);
        }
        self.panel_toasts_sync();
        self.panel_task_preview_sync();
        self.panel_tooltip_refresh();
        let ui = &self.panel.ui;
        let watch = ui
            .components
            .iter()
            .fold(ui.watch, |watch, component| watch | component.watch());
        self.panel_set_watch(watch);
        // The passwords and PINs the popups typed this turn go out now, and nowhere else.
        self.panel_secrets_drain();
        self.panel.ui.applying = false;
    }

    /// A tick of the wall clock: the time the components show moves on, and what shows something
    /// else is laid out again, the tooltip's text with it.
    pub fn panel_ui_tick(&mut self) {
        self.panel_ui_tick_of(true);
    }

    /// [`Skarn::panel_ui_tick`], for the wall clock's timer and a jump of it (`ticked`), or for
    /// an apply, which only catches up with a time the components have not seen: within the same
    /// second (and zone) nothing they show changes, and a component that always asks to be laid
    /// out again (the control centre's ring) would otherwise invalidate its surface with every
    /// apply, which repaints, which applies: a loop that pinned a core while it was open. The
    /// moments in between are the surfaces' own wishes (`ShellHost::wall_tick`, the host timer).
    fn panel_ui_tick_of(&mut self, ticked: bool) {
        if self.panel.stand_in.is_some() || self.panel.ui.surfaces.is_empty() {
            return;
        }
        let mono: Duration = self.clock.now().into();
        let wall = self.panel.clock.now(mono);
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        let previous = std::mem::replace(&mut ui.world.wall, wall);
        let same_second = previous.unix_s() == wall.unix_s()
            && previous.utc_offset_s == wall.utc_offset_s
            && previous.provisional == wall.provisional;
        if same_second && !ticked {
            return;
        }
        if previous == wall {
            return;
        }
        let mut bars = false;
        for component in &mut ui.components {
            bars |= component.wall_changed(&ui.world);
        }
        let popup = ui.popup.as_mut().is_some_and(|open| open.popup.wall_changed(&ui.world));
        if bars {
            ui.bump_bars(&mut panel.host);
        }
        if let Some(id) = ui.popup.as_ref().map(|open| open.id).filter(|_| popup) {
            ui.bump(&mut panel.host, id);
        }
        for id in ui.toasts.wall_changed(&ui.world) {
            ui.bump(&mut panel.host, id);
        }
        // The lock screen's time and date (CMP.14).
        if ui.lock.wall_changed(&ui.world) {
            ui.bump_lock(&mut panel.host);
        }
        if !self.panel.ui.applying {
            self.panel_tooltip_refresh();
        }
    }

    /// The world before the queues are drained: the theme, the surfaces the host opened or
    /// closed on its own (a bar per output, a wallpaper), the desk, the time.
    fn panel_ui_sync(&mut self) {
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        if ui.world.theme.generation != panel.theme.generation || ui.world.theme.differs(&panel.theme) {
            ui.world.theme = panel.theme.clone();
            for component in &mut ui.components {
                component.config_changed(&ui.world);
            }
            ui.bump_all(&mut panel.host);
        }

        // The host opens the bars and wallpapers itself (KIT.7): the panel learns them here.
        let gone: Vec<ShellId> = ui
            .surfaces
            .keys()
            .copied()
            .filter(|id| panel.host.spec(*id).is_none())
            .collect();
        for id in gone {
            self.panel_ui_dismissed(id);
        }
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        let outputs: Vec<String> = self.space.outputs().map(|output| output.name()).collect();
        for output in outputs {
            let found = [
                (panel.host.bar(&output), UiSurface::Bar(output.clone())),
                (panel.host.wallpaper(&output), UiSurface::Wallpaper(output.clone())),
            ];
            for (id, kind) in found {
                let Some(id) = id else { continue };
                if ui.surfaces.get(&id) != Some(&kind) {
                    ui.surfaces.insert(id, kind);
                    ui.bump(&mut panel.host, id);
                }
            }
        }

        if std::mem::take(&mut self.panel.ui.desk_dirty) {
            let mut desk = self.panel_desk_view();
            let panel = &mut self.panel;
            let ui = &mut panel.ui;
            if !desk.same_as(&ui.world.desk) {
                desk.generation = ui.world.desk.generation + 1;
                ui.world.desk = desk;
                let mut bars = false;
                for component in &mut ui.components {
                    bars |= component.desk_changed(&ui.world);
                }
                if bars {
                    ui.bump_bars(&mut panel.host);
                }
            }
        }
        // The lock screen follows the lock (CMP.14).
        self.panel_lock_sync();
        self.panel_ui_tick_of(false);
    }

    /// What input did to `widget` of surface `id`.
    fn panel_ui_event(&mut self, id: ShellId, widget: WidgetId, how: PanelActivation) {
        let ui = &mut self.panel.ui;
        match ui.surfaces.get(&id).cloned() {
            Some(UiSurface::Bar(output)) => {
                let Some(owner) = ui.owner_of(widget) else {
                    return;
                };
                let open = ui.open_button(id);
                let cx = ui.world.cx(&output, open);
                let intents = ui.components[owner].activate(&cx, widget, how);
                // A drag on the bar (a pinned cell's) changes what it shows as it goes.
                if matches!(how, PanelActivation::DragMove { .. } | PanelActivation::DragEnd) {
                    ui.bump(&mut self.panel.host, id);
                }
                self.panel_apply_intents(intents, Some((id, widget)));
            }
            Some(UiSurface::Popup) => {
                let Some(open) = ui.popup.as_mut().filter(|open| open.id == id) else {
                    return;
                };
                let cx = ui.world.cx(&open.output, None);
                let intents = open.popup.activate(&cx, widget, how);
                ui.bump(&mut self.panel.host, id);
                let intents = self.panel_popup_menus(id, intents);
                self.panel_apply_intents(intents, None);
            }
            Some(UiSurface::Menu) => self.panel_menu_input(MenuInput::Activation(id, widget, how)),
            Some(UiSurface::Toast) => self.panel_toast_event(id, widget, how),
            _ => {}
        }
    }

    /// A key the kit's navigation left for surface `id`.
    fn panel_ui_key(&mut self, id: ShellId, key: UiKey) {
        let ui = &mut self.panel.ui;
        match ui.surfaces.get(&id) {
            Some(UiSurface::Popup) => {
                if !ui.popup.as_ref().is_some_and(|open| open.id == id) {
                    return;
                }
                // A paste into its field: the clipboard is read without waiting, and the text
                // comes back through `take_pastes` (CMP.7).
                if TextEdit::field_key(&key) == Some(FieldKey::Paste) && self.panel_text_focused(id) {
                    self.read_selection_text(PASTE_LIMIT, PASTE_TIMEOUT, id);
                }
                let ui = &mut self.panel.ui;
                let Some(open) = ui.popup.as_mut().filter(|open| open.id == id) else {
                    return;
                };
                let cx = ui.world.cx(&open.output, None);
                let (used, intents) = open.popup.key(&cx, &key);
                ui.bump(&mut self.panel.host, id);
                let intents = self.panel_popup_menus(id, intents);
                self.panel_apply_intents(intents, None);
                if !used && key.modified == Keysym::Escape {
                    self.panel_close_popup();
                }
            }
            Some(UiSurface::Menu) => self.panel_menu_input(MenuInput::Key(id, key)),
            _ => {}
        }
    }

    /// Text pasted into a field of surface `id`; dropped when the surface is gone.
    fn panel_ui_paste(&mut self, id: ShellId, text: String) {
        let ui = &mut self.panel.ui;
        let Some(open) = ui.popup.as_mut().filter(|open| open.id == id) else {
            return;
        };
        let cx = ui.world.cx(&open.output, None);
        if open.popup.paste(&cx, text) {
            let intents = open.popup.take_intents();
            ui.bump(&mut self.panel.host, id);
            self.panel_apply_intents(intents, None);
        }
    }

    /// Surface `id` closed (the host closed it, or it is gone).
    fn panel_ui_dismissed(&mut self, id: ShellId) {
        let kind = self.panel.ui.surfaces.get(&id).cloned();
        match kind {
            Some(UiSurface::Popup) if self.panel.ui.popup.as_ref().is_some_and(|open| open.id == id) => {
                self.panel_popup_gone();
            }
            Some(UiSurface::Menu) => self.panel_menu_input(MenuInput::Dismissed(id)),
            Some(UiSurface::Tooltip) => {
                self.panel.ui.tooltip.take_if(|open| open.id == id);
            }
            Some(UiSurface::Toast) => self.panel.ui.toasts.forget_surface(id),
            _ => {}
        }
        self.panel.ui.forget(id);
    }

    /// Feeds a menu what the host queued for one of its levels (L27), and its owner what came of
    /// it.
    fn panel_menu_input(&mut self, input: MenuInput) {
        let id = match &input {
            MenuInput::Activation(id, ..) | MenuInput::Key(id, _) | MenuInput::Dismissed(id) => *id,
        };
        let now: Duration = self.clock.now().into();
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        let Some(index) = ui.menus.iter().position(|menu| menu.stack.owns(id)) else {
            return;
        };
        let before: Vec<ShellId> = ui.menus[index].stack.levels().collect();
        let outcome = ui.menus[index].stack.event(&mut panel.host, input, now);
        // Levels the stack opened are the panel's surfaces too; closed ones are forgotten.
        let after: Vec<ShellId> = ui.menus[index].stack.levels().collect();
        for level in &after {
            ui.surfaces.insert(*level, UiSurface::Menu);
        }
        for level in before.iter().filter(|level| !after.contains(level) && **level != id) {
            ui.forget(*level);
        }
        let Some(outcome) = outcome else {
            return;
        };
        let menu = &ui.menus[index];
        let (owner, popup, output) = (menu.owner, menu.popup.clone(), menu.output.clone());
        if !ui.menus[index].stack.is_open() {
            let closed = ui.menus.remove(index);
            for level in before.iter().chain(closed.stack.levels().collect::<Vec<_>>().iter()) {
                ui.forget(*level);
            }
        }
        let cx = ui.world.cx(&output, None);
        let intents = ui.components[owner].menu_outcome(&popup, outcome, &cx);
        // A popup's own menu may change what it shows (the launcher's favourites, CMP.7).
        if let Some(open) = ui.popup.as_ref().filter(|open| open.popup.id() == popup) {
            let id = open.id;
            ui.bump(&mut panel.host, id);
        }
        self.panel_apply_intents(intents, None);
    }

    /// Applies `intents` in order; `origin` is the bar widget they came from (a popup opens above
    /// it).
    pub(crate) fn panel_apply_intents(&mut self, intents: Vec<Intent>, origin: Option<(ShellId, WidgetId)>) {
        for intent in intents {
            match &intent {
                Intent::Helper { body, target } => {
                    if self.panel_request(body.clone(), target.clone()).is_err() {
                        debug!("the panel helper is not connected; a request of the panel is dropped");
                    }
                }
                Intent::Action(action) => {
                    if let ActionStart::Done(Err(err)) = self.run_action(action, &ActionContext::bind()) {
                        warn!("the panel's {} failed: {}", action.name(), err.message);
                    }
                }
                Intent::Launch { app, action } => {
                    self.panel_launch(app, action.as_deref());
                }
                Intent::TogglePopup { id, output } => {
                    self.panel_toggle_popup(id, output, origin);
                }
                Intent::ClosePopup => self.panel_close_popup(),
                Intent::OpenPopup { id } => {
                    if self.panel.ui.popup.is_none() {
                        let output = self.panel.ui.bars().next().map(|(_, output)| output.to_owned());
                        if let Some(output) = output {
                            self.panel_toggle_popup(id, &output, None);
                        }
                    }
                }
                Intent::Menu {
                    owner,
                    model,
                    output,
                    anchor,
                } => self.panel_open_menu(owner, model.clone(), output, *anchor, origin),
                Intent::Watch(watch) => {
                    self.panel.ui.watch = *watch;
                    let ui = &self.panel.ui;
                    let all = ui
                        .components
                        .iter()
                        .fold(*watch, |all, component| all | component.watch());
                    self.panel_set_watch(all);
                }
                Intent::NotifInvoke { id, key } => {
                    if self.panel_notification_invoke(*id, key).is_err() {
                        debug!("the panel helper is not connected; a notification's action is dropped");
                    }
                }
                Intent::OpenUrl(url) => {
                    self.panel_open_url(url);
                }
                Intent::TrayActivate { item, generation, kind } => {
                    let at = self.pointer.current_location().to_i32_round();
                    if self.panel_tray_activate(*item, *generation, *kind, at).is_err() {
                        debug!("the panel helper is not connected; a tray click is dropped");
                    }
                }
                Intent::TrayMenuEvent {
                    item,
                    generation,
                    node,
                    event,
                } => {
                    if self.panel_tray_menu_event(*item, *generation, *node, *event).is_err() {
                        debug!("the panel helper is not connected; a tray menu's event is dropped");
                    }
                }
                Intent::MenuModel { owner, model } => self.panel_menu_model(owner, model.clone()),
                Intent::CloseMenu { owner } => self.panel_close_menu(owner),
                // The mixer's (CMP.10, `super::mixer`).
                Intent::SetControl { key, value } => self.panel_ui_set_control(*key, Some(*value)),
                Intent::ReleaseControl(key) => self.panel_ui_set_control(*key, None),
                Intent::Dropdown { owner, widget, model } => self.panel_open_dropdown(owner, *widget, model.clone()),
                Intent::CopyText(text) => {
                    self.panel_copy_text(text);
                }
                Intent::WebSearch(query) => {
                    self.panel_web_search(query);
                }
                // The power grid's (CMP.11, `super::power_grid`).
                Intent::Lock { then } => self.panel_lock_then(*then),
            }
            #[cfg(test)]
            self.panel.ui.applied.push(intent);
        }
    }

    /// The `panel-toggle` action (A5): `popup` on `output`'s panel, opened above its button or
    /// closed when it is the one open there. The arm in `src/ipc/actions.rs` answers from what
    /// this found; the lock and the panel being off are its checks.
    pub(crate) fn panel_toggle_action(&mut self, popup: PanelPopupName, output: &str) -> PanelToggle {
        let id = match popup {
            PanelPopupName::Launcher => PopupId::Launcher,
            PanelPopupName::Calendar => PopupId::Calendar,
            PanelPopupName::Notifications => PopupId::Notifications,
            PanelPopupName::Mixer => PopupId::Mixer,
            PanelPopupName::ControlCentre => PopupId::ControlCentre,
            // The Network and Bluetooth popups (05 §2.8): their buttons open them above the bar,
            // this opens them the same way, whether or not the button shows.
            PanelPopupName::Network => PopupId::Network,
            PanelPopupName::Bluetooth => PopupId::Bluetooth,
            // The wallpaper picker is a popup over the whole output (CMP.13).
            PanelPopupName::Wallpaper => PopupId::WallpaperPicker,
            // The power grid is a popup over the whole output (CMP.11), as the picker is.
            PanelPopupName::Power => PopupId::PowerGrid,
            // The clipboard manager opens at the pointer (CMP.12, 03 §6.10.2; the popup places
            // itself).
            PanelPopupName::Clipboard => PopupId::Clipboard,
        };
        // The host's own tests fill the surfaces with a stand-in: no component answers.
        if self.panel.stand_in.is_some() {
            return PanelToggle::NotYet;
        }
        if self.panel.ui.bar_of(output).is_none() {
            return PanelToggle::NoBar;
        }
        if self.panel_toggle_popup(&id, output, None) {
            PanelToggle::Toggled
        } else {
            PanelToggle::NotYet
        }
    }

    /// Opens popup `id` above `origin` on `output`, or closes it if it is the open one there.
    /// False when no component has that popup (it is closed only).
    pub(crate) fn panel_toggle_popup(
        &mut self,
        id: &PopupId,
        output: &str,
        origin: Option<(ShellId, WidgetId)>,
    ) -> bool {
        let same = self
            .panel
            .ui
            .popup
            .as_ref()
            .is_some_and(|open| open.popup.id() == *id && open.output == output);
        if self.panel.ui.popup.is_some() {
            self.panel_close_popup();
        }
        if same {
            return true;
        }
        // Where the pointer is on `output`, for the popups that open at it (CMP.12).
        let pointer = {
            let origin = self
                .space
                .outputs()
                .find(|candidate| candidate.name() == output)
                .and_then(|output| self.space.output_geometry(output))
                .map_or(Point::default(), |geometry| geometry.loc);
            self.pointer.current_location().to_i32_round() - origin
        };
        let ui = &mut self.panel.ui;
        ui.world.pointer = pointer;
        let bar = ui.bar_of(output);
        let (world, components) = (&ui.world, &mut ui.components);
        let cx = world.cx(output, None);
        let found = components
            .iter_mut()
            .enumerate()
            .find_map(|(owner, component)| component.popup(id, &cx).map(|popup| (owner, popup)));
        let Some((owner, popup)) = found else {
            debug!(?id, "the panel has no such popup yet");
            return false;
        };
        // The weather card's backgrounds are pictures Skarn has itself (CMP.11).
        if *id == PopupId::ControlCentre {
            crate::panel::control_centre::weather::register(self.decorations.images_mut());
        }
        // Beside its button, away from the output's edge the bar is along (above a bar along
        // the bottom); from a key (no button), beside the component's button on that output's
        // bar, else beside the bar's middle.
        let button = origin
            .filter(|(surface, _)| Some(*surface) == bar)
            .or_else(|| Some((bar?, components[owner].button_of(id)?)));
        let host = &mut self.panel.host;
        let anchor = button
            .and_then(|(surface, widget)| host.widget_rect(surface, widget))
            .or_else(|| bar.and_then(|bar| host.rect(bar)));
        // The launcher is resized from its top and right edges: it keeps its left edge on its
        // button's (its top edge, beside a bar along the left or the right), so the corner at
        // its button holds still while it grows.
        let align = match id {
            PopupId::Launcher => CrossAlign::Start,
            _ => CrossAlign::Centre,
        };
        let edge = Edge::away_from(self.panel.theme.bar_edge);
        let place = match anchor {
            Some(anchor) => Place::Anchored {
                anchor,
                edge,
                gap: 5,
                align,
            },
            None => Place::Centred,
        };
        let mut spec = SurfaceSpec {
            keyboard: popup.keyboard(),
            shadow: Some(ShadowStyle::POPUP),
            // It comes in from its button's side.
            animation: Some(Transition {
                slide: edge.slide_in(Transition::POPUP_SLIDE),
                ..Transition::POPUP
            }),
            kind: id.kind(),
            corner_radii: ShadowStyle::POPUP.radii,
            ..SurfaceSpec::new(Band::Popup, output, place)
        };
        // CMP.13: a popup that places itself (the wallpaper picker) fades in where it says,
        // without the shadow and the slide of a popup above its button.
        if let Some(place) = popup.place() {
            spec.place = place;
            spec.shadow = None;
            // It covers the output: no card to round.
            spec.corner_radii = [0.0; 4];
            spec.animation = Some(Transition {
                slide: (0, 0),
                ..Transition::POPUP
            });
        }
        let now: Duration = self.clock.now().into();
        let surface = host.open(spec, now);
        let ui = &mut self.panel.ui;
        ui.surfaces.insert(surface, UiSurface::Popup);
        let keyboard = popup.keyboard();
        ui.popup = Some(OpenPopup {
            id: surface,
            output: output.to_owned(),
            button,
            popup,
        });
        if let Some(bar) = bar {
            ui.bump(&mut self.panel.host, bar);
        }
        // A popup that wants a field focused as it opens (a prompt's password card) gets it.
        ui.bump(&mut self.panel.host, surface);
        // CMP.13: what it wants done as it opens.
        let intents = match ui.popup.as_mut() {
            Some(open) => {
                let cx = ui.world.cx(output, None);
                open.popup.opened(&cx)
            }
            None => Vec::new(),
        };
        self.panel_apply_intents(intents, None);
        if keyboard == KeyboardMode::OnOpen {
            self.panel_focus_first_field(surface);
        }
        true
    }

    /// Closes the open popup (its owner hears it).
    fn panel_close_popup(&mut self) {
        let Some(id) = self.panel.ui.popup.as_ref().map(|open| open.id) else {
            return;
        };
        self.panel.host.close(id);
        self.panel_popup_gone();
        self.panel.ui.forget(id);
    }

    /// The open popup closed: its owner hears it, and its button is no longer open.
    fn panel_popup_gone(&mut self) {
        let Some(mut open) = self.panel.ui.popup.take() else {
            return;
        };
        let ui = &mut self.panel.ui;
        let cx = ui.world.cx(&open.output, None);
        let intents = open.popup.closed(&cx);
        if let Some((bar, _)) = open.button {
            ui.bump(&mut self.panel.host, bar);
        }
        self.panel_apply_intents(intents, None);
    }

    /// Opens `model` as `owner`'s menu on `output` above `anchor`.
    fn panel_open_menu(
        &mut self,
        owner: &PopupId,
        model: crate::ui::kit::widgets::menu::MenuModel,
        output: &str,
        anchor: crate::ui::kit::Rect,
        origin: Option<(ShellId, WidgetId)>,
    ) {
        let ui = &self.panel.ui;
        let component = origin.and_then(|(_, widget)| ui.owner_of(widget)).or_else(|| {
            ui.components
                .iter()
                .position(|component| component.button_of(owner).is_some())
        });
        let Some(component) = component else {
            debug!(?owner, "a menu without a component to answer it is not opened");
            return;
        };
        // No anchor given: beside the bar widget it came from. A bar widget's menu opens away
        // from the output's edge the bar is along; one of a card in a popup (a given anchor)
        // above it, with room, as before.
        let from_bar = origin.is_some_and(|(surface, _)| self.panel.host.bar_surface(surface));
        let anchor = match origin {
            Some((surface, widget)) if anchor.is_empty() => {
                self.panel.host.widget_rect(surface, widget).unwrap_or(anchor)
            }
            _ => anchor,
        };
        let edge = if from_bar {
            Edge::away_from(self.panel.theme.bar_edge)
        } else {
            Edge::Above
        };
        let place = Place::Anchored {
            anchor,
            edge,
            gap: 5,
            align: CrossAlign::Centre,
        };
        self.panel_open_menu_at(component, owner, model, output, place);
    }

    /// Opens `model` as the menu of component `component` (owner `owner`) on `output` at `place`.
    pub(super) fn panel_open_menu_at(
        &mut self,
        component: usize,
        owner: &PopupId,
        model: crate::ui::kit::widgets::menu::MenuModel,
        output: &str,
        place: Place,
    ) {
        let now: Duration = self.clock.now().into();
        let parent = self.panel.ui.popup.as_ref().map(|open| open.id);
        // A menu beside its anchor comes in from the anchor's side, as a popup does.
        let slide = match &place {
            Place::Anchored { edge, .. } => Some(edge.slide_in(Transition::POPUP_SLIDE)),
            _ => None,
        };
        let stack = MenuStack::open(&mut self.panel.host, model, place, output, parent, now);
        let ui = &mut self.panel.ui;
        let kind = owner.menu_kind();
        for level in stack.levels() {
            ui.surfaces.insert(level, UiSurface::Menu);
            // Its submenus take the kind of this level as they open.
            self.panel.host.update(level, |spec| {
                spec.kind = kind;
                if let (Some(slide), Some(animation)) = (slide, spec.animation.as_mut()) {
                    animation.slide = slide;
                }
            });
        }
        ui.menus.push(OpenMenu {
            owner: component,
            popup: owner.clone(),
            output: output.to_owned(),
            stack,
        });
    }

    /// Replaces the model of `owner`'s open menu (a D-Bus menu's answer or change): the levels
    /// that closed with it are forgotten.
    fn panel_menu_model(&mut self, owner: &PopupId, model: crate::ui::kit::widgets::menu::MenuModel) {
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        let Some(menu) = ui.menus.iter_mut().find(|menu| menu.popup == *owner) else {
            return;
        };
        let before: Vec<ShellId> = menu.stack.levels().collect();
        menu.stack.replace_model(&mut panel.host, model);
        let after: Vec<ShellId> = menu.stack.levels().collect();
        for level in before.into_iter().filter(|level| !after.contains(level)) {
            ui.forget(level);
        }
    }

    /// Closes `owner`'s open menu, without telling its owner.
    fn panel_close_menu(&mut self, owner: &PopupId) {
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        let Some(index) = ui.menus.iter().position(|menu| menu.popup == *owner) else {
            return;
        };
        let mut menu = ui.menus.remove(index);
        let levels: Vec<ShellId> = menu.stack.levels().collect();
        menu.stack.close(&mut panel.host);
        for level in levels {
            ui.forget(level);
        }
    }

    // ---- popups with fields and their own menus (CMP.7) ----------------------------------

    /// A popup that takes the keyboard as it opens starts with the focus on its first text
    /// field (the launcher's search), so typing, the arrows and Enter reach it from the first
    /// key. It is laid out for that at once.
    fn panel_focus_first_field(&mut self, id: ShellId) {
        self.panel_ensure_layouts();
        let host = &mut self.panel.host;
        let Some(field) = host
            .frame(id)
            .and_then(|frame| frame.stops.iter().find(|stop| stop.text).map(|stop| stop.id))
        else {
            return;
        };
        if let Some(state) = host.state_mut(id) {
            state.focused = Some(field);
        }
    }

    /// Whether surface `id`'s focused widget is a text field.
    fn panel_text_focused(&self, id: ShellId) -> bool {
        let host = &self.panel.host;
        let focused = host.state(id).and_then(|state| state.focused);
        match (focused, host.frame(id)) {
            (Some(focused), Some(frame)) => frame.stop_of(focused).is_some_and(|stop| stop.text),
            _ => false,
        }
    }

    /// The menus popup `id` opens as its own (owner: the popup's id) are anchored in its card's
    /// coordinates, which only the host knows: moved onto the output here. Other menus (a task
    /// menu from the overflow) already name an output-local anchor.
    fn panel_popup_menus(&self, id: ShellId, mut intents: Vec<Intent>) -> Vec<Intent> {
        let own = self
            .panel
            .ui
            .popup
            .as_ref()
            .filter(|open| open.id == id)
            .map(|open| open.popup.id());
        let at = self.panel.host.rect(id).map(|card| card.loc);
        if let (Some(own), Some(at)) = (own, at) {
            for intent in &mut intents {
                if let Intent::Menu { owner, anchor, .. } = intent {
                    if *owner == own {
                        anchor.loc += at;
                    }
                }
            }
        }
        intents
    }

    /// The body of `on_panel_config_changed` for the components: the config they read, and the
    /// bar laid out again.
    pub(crate) fn panel_ui_config_changed(&mut self, diff: &PanelConfigDiff) {
        // The idle timers (CMP.14).
        self.panel_idle_config_changed(diff);
        // The polkit dialog goes with the panel (CMP.15).
        if diff.enabled == Some(false) {
            self.panel_polkit_off();
        }
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        ui.world.config = panel.config.clone();
        match diff.enabled {
            Some(false) => {
                // The host closed everything; what the panel knew of it goes too.
                ui.reset();
                return;
            }
            Some(true) => ui.desk_dirty = true,
            None => {}
        }
        if !panel.enabled {
            return;
        }
        for component in &mut ui.components {
            component.config_changed(&ui.world);
        }
        ui.bump_all(&mut panel.host);
    }

    /// What the UI took from the core since the test last looked, then what the core still
    /// holds: the tests' `panel_take_changes`, now that [`Skarn::panel_ui_refresh`] takes the
    /// changes and events itself (L32).
    #[cfg(test)]
    pub(crate) fn panel_take_heard(&mut self) -> (skarn_panel_proto::common::DomainSet, Vec<PanelEvent>) {
        let (changed, events) = self.panel_take_changes();
        let (heard, mut all) = std::mem::take(&mut self.panel.ui.heard);
        all.extend(events);
        (heard | changed, all)
    }

    /// The body of `on_panel_service_changed` for the components: what they show for a service
    /// another program holds ("Handled by another program", 03 C26).
    pub(crate) fn panel_ui_service_changed(&mut self, service: Service, state: &ServiceState) {
        if let ServiceState::Taken { owner, owner_pid } = state {
            info!(
                ?service,
                owner = owner.as_deref().unwrap_or("unknown"),
                pid = owner_pid.unwrap_or(0),
                "handled by another program"
            );
        }
        let world = &mut self.panel.ui.world;
        if world.services.get(&service) == Some(state) {
            return;
        }
        world.services.insert(service, state.clone());
        let panel = &mut self.panel;
        panel.ui.bump_all(&mut panel.host);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use skarn_ipc::action::{Action, OutputRef, PanelPopupName, WorkspaceRef};

    use super::*;
    use crate::{
        input::seat_tests::Watchdog,
        panel::{
            fixtures,
            host::Band,
            testkit::{PanelHarness, OUT},
        },
        ui::kit::{time::Resolution, TOOLTIP_DELAY},
    };

    fn keys(h: &mut PanelHarness) -> Vec<String> {
        h.anchors().into_iter().map(|(_, anchor)| anchor.key).collect()
    }

    #[test]
    fn every_bar_item_has_an_anchor_and_the_launcher_is_clicked_through_it() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the bar's anchors");
        let keys = keys(&mut h);
        assert!(keys.iter().any(|key| key == "launcher"), "{keys:?}");
        assert!(keys.iter().any(|key| key.starts_with("pill:")), "{keys:?}");
        assert!(keys.iter().any(|key| key == "clock"), "{keys:?}");
        // In the bar's order: the launcher first, the clock last.
        assert_eq!(keys.first().map(String::as_str), Some("launcher"));
        assert_eq!(keys.last().map(String::as_str), Some("clock"));
        let (output, launcher) = h.anchor("launcher");
        assert_eq!(output, OUT);
        // The whole height of the 46 px floating bar, 8 px above the bottom of the 720 px output,
        // its card 8 px in from the side and the launcher 4 from the card's edge.
        assert_eq!(
            (
                launcher.rect.loc.x,
                launcher.rect.loc.y,
                launcher.rect.size.w,
                launcher.rect.size.h
            ),
            (8 + 4, 720 - 8 - 46, 46, 46)
        );

        // The click reaches the launcher's button, which asks for its popup on this output.
        h.click("launcher");
        assert_eq!(
            h.state.panel.ui.applied,
            [Intent::TogglePopup {
                id: PopupId::Launcher,
                output: OUT.into()
            }]
        );
        // The launcher opens above it (CMP.7), which shows it open and not left pressed.
        assert!(h.state.panel.host.is_open(Band::Popup, None));
        let (_, launcher) = h.anchor("launcher");
        assert!(!launcher.state.pressed && launcher.state.open);
    }

    #[test]
    fn the_clock_shows_the_wall_clock_and_its_tooltip_the_seconds() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the clock");
        h.set_wall_clock(fixtures::UNIX_MS, 0);
        assert_eq!(h.anchor("clock").1.label.as_deref(), Some("14:05"));
        assert_eq!(h.state.panel.clock.resolution(), Resolution::Minute);

        // After 500 ms of rest on it, its tooltip shows the seconds, and the clock ticks them.
        h.hover("clock", TOOLTIP_DELAY);
        let (_, tooltip) = h.anchor("tooltip");
        assert_eq!(tooltip.label.as_deref(), Some("14:05:10"));
        let clock = h.anchor("clock").1.rect;
        assert!(
            tooltip.rect.loc.y + tooltip.rect.size.h <= clock.loc.y - 5,
            "5 px above the bar"
        );
        assert_eq!(h.state.panel.clock.resolution(), Resolution::Second);
        h.advance(Duration::from_secs(1));
        assert_eq!(h.anchor("tooltip").1.label.as_deref(), Some("14:05:11"));

        // Leaving closes it; the clock goes back to minutes.
        let launcher = h.anchor_point("launcher");
        h.move_to(launcher);
        assert!(!keys(&mut h).iter().any(|key| key == "tooltip"));
        assert_eq!(h.state.panel.clock.resolution(), Resolution::Minute);

        // A minute later the bar shows it.
        h.set_wall_clock(fixtures::UNIX_MS + 60_000, 0);
        assert_eq!(h.anchor("clock").1.label.as_deref(), Some("14:06"));
    }

    #[test]
    fn a_pill_shows_its_workspace_and_a_click_focuses_it() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the pills");
        let pills: Vec<(String, bool)> = h
            .anchors()
            .into_iter()
            .filter(|(_, anchor)| anchor.key.starts_with("pill:"))
            .map(|(_, anchor)| (anchor.key, anchor.state.selected))
            .collect();
        assert_eq!(pills, [("pill:1".to_owned(), true)]);

        // Workspace 2 shown by an action: the desk changes, and its pill is the selected one.
        let action = Action::FocusWorkspace {
            workspace: WorkspaceRef::Number(2),
            output: None,
        };
        h.state.run_action(&action, &ActionContext::bind());
        h.turn();
        let selected: Vec<String> = h
            .anchors()
            .into_iter()
            .filter(|(_, anchor)| anchor.state.selected)
            .map(|(_, anchor)| anchor.key)
            .collect();
        assert_eq!(selected, ["pill:2"]);

        // A click on pill 1 asks for workspace 1 on this output.
        h.state.panel.ui.applied.clear();
        h.click("pill:1");
        assert_eq!(
            h.state.panel.ui.applied,
            [Intent::Action(Action::FocusWorkspace {
                workspace: WorkspaceRef::Number(1),
                output: Some(OutputRef::Name(OUT.into())),
            })]
        );
        h.turn();
        let (_, pill) = h.anchor("pill:1");
        assert!(pill.state.selected);
    }

    fn toggle(popup: PanelPopupName, output: OutputRef) -> Action {
        Action::PanelToggle { popup, output }
    }

    /// `action` as a binding runs it: its error, if it failed.
    fn run(h: &mut PanelHarness, action: &Action) -> Result<skarn_ipc::ActionReply, skarn_ipc::ErrorBody> {
        match h.state.run_action(action, &ActionContext::bind()) {
            ActionStart::Done(result) => result,
            ActionStart::Pending(_) => panic!("{action} answers at once"),
        }
    }

    #[test]
    fn panel_toggle_opens_and_closes_a_popup_on_the_focused_output() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("panel-toggle");
        let launcher = toggle(PanelPopupName::Launcher, OutputRef::Focused);
        // The power grid is the control centre's (CMP.11): it opens, and closes again.
        let power = toggle(PanelPopupName::Power, OutputRef::Focused);
        assert_eq!(run(&mut h, &power).unwrap().output.as_deref(), Some(OUT));
        h.turn();
        assert!(keys(&mut h).iter().any(|key| key == "power-grid"));
        run(&mut h, &power).unwrap();
        h.turn();
        assert!(h.state.panel.ui.popup.is_none());

        let reply = run(&mut h, &launcher).unwrap();
        assert_eq!(reply.output.as_deref(), Some(OUT));
        h.turn();
        assert!(h.state.panel.host.is_open(Band::Popup, None));
        assert_eq!(
            h.state.panel.ui.popup.as_ref().map(|open| open.output.as_str()),
            Some(OUT)
        );
        assert!(keys(&mut h).iter().any(|key| key == "launcher:search"));
        // Again: the open one closes.
        run(&mut h, &launcher).unwrap();
        h.turn();
        assert!(h.state.panel.ui.popup.is_none());
        assert!(!h.state.panel.host.is_open(Band::Popup, None));

        // An output by name; one that does not exist, or every output, is refused.
        run(&mut h, &toggle(PanelPopupName::Launcher, OutputRef::Name(OUT.into()))).unwrap();
        h.turn();
        assert!(h.state.panel.ui.popup.is_some());
        let err = run(
            &mut h,
            &toggle(PanelPopupName::Launcher, OutputRef::Name("DP-9".into())),
        )
        .unwrap_err();
        assert_eq!(err.code, skarn_ipc::ErrorCode::NoSuchOutput);
        let err = run(&mut h, &toggle(PanelPopupName::Launcher, OutputRef::All)).unwrap_err();
        assert_eq!(err.code, skarn_ipc::ErrorCode::InvalidParams);
        assert!(
            h.state.panel.ui.popup.is_some(),
            "a refused toggle leaves the open popup"
        );
    }

    #[test]
    fn a_tap_of_super_opens_the_launcher() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("Super_L");
        h.key("Super_L");
        assert!(h.state.panel.ui.popup.is_some(), "the panel's default layer bound it");
        assert!(keys(&mut h).iter().any(|key| key == "launcher:search"));
    }

    #[test]
    fn panel_toggle_is_input_blocked_while_locked() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("panel-toggle while locked");
        h.state.lock_abandoned_for_test();
        let err = run(&mut h, &toggle(PanelPopupName::Launcher, OutputRef::Focused)).unwrap_err();
        assert_eq!(err.code, skarn_ipc::ErrorCode::InputBlocked);
        assert_eq!(err.data, Some(serde_json::json!({ "reason": "locked" })));
        h.turn();
        assert!(h.state.panel.ui.popup.is_none());
        h.state.unlock_for_test();
        run(&mut h, &toggle(PanelPopupName::Launcher, OutputRef::Focused)).unwrap();
    }

    #[test]
    fn the_other_panel_actions_wait_for_their_packages() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the panel's actions");
        for (action, feature) in [(r#"{"volume":"+5"}"#, "audio"), (r#"{"toggle-mute":"input"}"#, "audio")] {
            let action: Action = action.parse().unwrap();
            let err = run(&mut h, &action).unwrap_err();
            assert_eq!(err.code, skarn_ipc::ErrorCode::Unsupported, "{action}");
            assert_eq!(err.data, Some(serde_json::json!({ "feature": feature })), "{action}");
        }
    }

    #[test]
    fn a_service_another_program_holds_is_handled_elsewhere() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("a taken service");
        assert_eq!(h.state.panel.ui.handled_elsewhere(Service::Notifications), None);
        h.helper.status(
            Service::Notifications,
            ServiceState::Taken {
                owner_pid: Some(77),
                owner: Some("dunst".into()),
            },
        );
        h.helper.done();
        h.turn_until("the taken status", |state| {
            state.panel.ui.handled_elsewhere(Service::Notifications).is_some()
        });
        assert_eq!(
            h.state.panel.ui.handled_elsewhere(Service::Notifications),
            Some(crate::panel::strings::HANDLED_ELSEWHERE)
        );
    }
}
