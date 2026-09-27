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

use skarn_panel_proto::panel::{Service, ServiceState};
use smithay::input::keyboard::Keysym;
use tracing::{debug, info, warn};

use super::{
    component::{Intent, OpenMenu, OpenPopup, PanelActivation, PopupId, UiSurface},
    config::PanelConfigDiff,
    host::{Band, CrossAlign, Edge, Place, ShadowStyle, ShellId, SurfaceSpec},
};
use crate::{
    ipc::actions::{ActionContext, ActionStart},
    state::Skarn,
    ui::{
        kit::{
            time::Transition,
            widgets::menu::{MenuInput, MenuStack},
            WidgetId,
        },
        UiKey,
    },
};

impl Skarn {
    /// The UI's turn: called by [`Skarn::panel_refresh`] at most once per main-loop turn, when
    /// the helper's replicas changed or a transient event arrived. The components copy what they
    /// draw from the replicas ([`Component::model_changed`](super::component::Component)), then
    /// hear the transient events they take ([`Component::helper_events`](super::component::Component),
    /// the tray's menus so far); the other events stay in the core for
    /// [`Skarn::panel_take_changes`].
    pub fn panel_ui_refresh(&mut self) {
        if self.panel.stand_in.is_some() {
            return;
        }
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        let model = &panel.core.model;
        let mut bars = false;
        for component in &mut ui.components {
            bars |= component.model_changed(model, &ui.world);
        }
        let popup = ui
            .popup
            .as_mut()
            .is_some_and(|open| open.popup.model_changed(model, &ui.world));
        if bars {
            ui.bump_bars(&mut panel.host);
        }
        if let Some(id) = ui.popup.as_ref().map(|open| open.id).filter(|_| popup) {
            ui.bump(&mut panel.host, id);
        }
        // The events the components take (the tray's menus); the rest stay in the core.
        let events = self.panel_take_events(super::tray::takes);
        let mut intents = Vec::new();
        let ui = &mut self.panel.ui;
        for component in &mut ui.components {
            intents.extend(component.helper_events(&events, &ui.world));
        }
        self.panel_apply_intents(intents, None);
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
        self.panel_tooltip_refresh();
        let ui = &self.panel.ui;
        let watch = ui
            .components
            .iter()
            .fold(ui.watch, |watch, component| watch | component.watch());
        self.panel_set_watch(watch);
        self.panel.ui.applying = false;
    }

    /// A tick of the wall clock (and every apply): the time the components show moves on, and
    /// what shows something else is laid out again, the tooltip's text with it.
    pub fn panel_ui_tick(&mut self) {
        if self.panel.stand_in.is_some() || self.panel.ui.surfaces.is_empty() {
            return;
        }
        let mono: Duration = self.clock.now().into();
        let wall = self.panel.clock.now(mono);
        let panel = &mut self.panel;
        let ui = &mut panel.ui;
        if ui.world.wall == wall {
            return;
        }
        ui.world.wall = wall;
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
        self.panel_ui_tick();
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
                self.panel_apply_intents(intents, Some((id, widget)));
            }
            Some(UiSurface::Popup) => {
                let Some(open) = ui.popup.as_mut().filter(|open| open.id == id) else {
                    return;
                };
                let cx = ui.world.cx(&open.output, None);
                let intents = open.popup.activate(&cx, widget, how);
                ui.bump(&mut self.panel.host, id);
                self.panel_apply_intents(intents, None);
            }
            Some(UiSurface::Menu) => self.panel_menu_input(MenuInput::Activation(id, widget, how)),
            _ => {}
        }
    }

    /// A key the kit's navigation left for surface `id`.
    fn panel_ui_key(&mut self, id: ShellId, key: UiKey) {
        let ui = &mut self.panel.ui;
        match ui.surfaces.get(&id) {
            Some(UiSurface::Popup) => {
                let Some(open) = ui.popup.as_mut().filter(|open| open.id == id) else {
                    return;
                };
                let cx = ui.world.cx(&open.output, None);
                let (used, intents) = open.popup.key(&cx, &key);
                ui.bump(&mut self.panel.host, id);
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
            ui.bump(&mut self.panel.host, id);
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
        self.panel_apply_intents(intents, None);
    }

    /// Applies `intents` in order; `origin` is the bar widget they came from (a popup opens above
    /// it).
    fn panel_apply_intents(&mut self, intents: Vec<Intent>, origin: Option<(ShellId, WidgetId)>) {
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
                Intent::TogglePopup { id, output } => self.panel_toggle_popup(id, output, origin),
                Intent::ClosePopup => self.panel_close_popup(),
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
            }
            #[cfg(test)]
            self.panel.ui.applied.push(intent);
        }
    }

    /// Opens popup `id` above `origin` on `output`, or closes it if it is the open one there.
    fn panel_toggle_popup(&mut self, id: &PopupId, output: &str, origin: Option<(ShellId, WidgetId)>) {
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
            return;
        }
        let ui = &mut self.panel.ui;
        let bar = ui.bar_of(output);
        let (world, components) = (&ui.world, &mut ui.components);
        let cx = world.cx(output, None);
        let found = components
            .iter_mut()
            .enumerate()
            .find_map(|(owner, component)| component.popup(id, &cx).map(|popup| (owner, popup)));
        let Some((owner, popup)) = found else {
            debug!(?id, "the panel has no such popup yet");
            return;
        };
        // Above its button; from a key (no button), above the component's button on that
        // output's bar, else above the bar's middle.
        let button = origin
            .filter(|(surface, _)| Some(*surface) == bar)
            .or_else(|| Some((bar?, components[owner].button_of(id)?)));
        let host = &mut self.panel.host;
        let anchor = button
            .and_then(|(surface, widget)| host.widget_rect(surface, widget))
            .or_else(|| bar.and_then(|bar| host.rect(bar)));
        let place = match anchor {
            Some(anchor) => Place::Anchored {
                anchor,
                edge: Edge::Above,
                gap: 5,
                align: CrossAlign::Centre,
            },
            None => Place::Centred,
        };
        let spec = SurfaceSpec {
            keyboard: popup.keyboard(),
            shadow: Some(ShadowStyle::POPUP),
            animation: Some(Transition::POPUP),
            ..SurfaceSpec::new(Band::Popup, output, place)
        };
        let now: Duration = self.clock.now().into();
        let surface = host.open(spec, now);
        let ui = &mut self.panel.ui;
        ui.surfaces.insert(surface, UiSurface::Popup);
        ui.popup = Some(OpenPopup {
            id: surface,
            output: output.to_owned(),
            button,
            popup,
        });
        if let Some(bar) = bar {
            ui.bump(&mut self.panel.host, bar);
        }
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
        // No anchor given: above the bar widget it came from.
        let anchor = match origin {
            Some((surface, widget)) if anchor.is_empty() => {
                self.panel.host.widget_rect(surface, widget).unwrap_or(anchor)
            }
            _ => anchor,
        };
        let place = Place::Anchored {
            anchor,
            edge: Edge::Above,
            gap: 5,
            align: CrossAlign::Centre,
        };
        let now: Duration = self.clock.now().into();
        let parent = self.panel.ui.popup.as_ref().map(|open| open.id);
        let stack = MenuStack::open(&mut self.panel.host, model, place, output, parent, now);
        let ui = &mut self.panel.ui;
        for level in stack.levels() {
            ui.surfaces.insert(level, UiSurface::Menu);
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

    /// The body of `on_panel_config_changed` for the components: the config they read, and the
    /// bar laid out again.
    pub(crate) fn panel_ui_config_changed(&mut self, diff: &PanelConfigDiff) {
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

    use skarn_ipc::action::{Action, OutputRef, WorkspaceRef};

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
        // The whole height of the 46 px bar at the bottom of the 720 px output, 4 from its edge.
        assert_eq!(
            (
                launcher.rect.loc.x,
                launcher.rect.loc.y,
                launcher.rect.size.w,
                launcher.rect.size.h
            ),
            (4, 720 - 46, 46, 46)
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
        // The launcher is CMP.7's: nothing opens yet, and nothing is left pressed.
        assert!(!h.state.panel.host.is_open(Band::Popup, None));
        let (_, launcher) = h.anchor("launcher");
        assert!(!launcher.state.pressed && !launcher.state.open);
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
