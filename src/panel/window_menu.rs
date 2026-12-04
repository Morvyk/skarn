//! The window menu: what a right click on a titlebar offers, at the pointer. Skarn opens it for
//! its own titlebars, and for a client's that asks with `xdg_toplevel.show_window_menu` (the
//! header bars of GTK and libadwaita applications). In order:
//!
//! * **Minimize**, **Maximize** (or **Restore** while maximized), **Fullscreen** (or **Leave
//!   fullscreen**), the ticks **Always on top** and **On all workspaces**
//!   (`set-window-always-on-top`, `set-window-pinned`: [`crate::placement`]), a separator;
//! * **Move to workspace**, a submenu of workspaces 1 to 9 with the window's own marked, and
//!   **Move to monitor**, a submenu of the outputs with the window's marked, when there is more
//!   than one; **No screen cast**, ticked while screen captures show the window black
//!   (`set-window-no-screencast`: this window and its dialogs; the panel's menu of an opened app
//!   has the same tick for the whole application); a separator;
//! * **Close**, and **Force kill** in the danger colour, disabled when the window has no pid.
//!
//! A row shows the chord bound to its action, when one is ([`Shortcuts`]). Every row is an IPC
//! action on the window's id, so the menu acts on the window it was opened for whatever has the
//! focus by then. [`model`] and [`intents`] are pure; [`WindowMenu`] is the component that
//! answers the menu (it has no item on the bar), and `Skarn::panel_window_menu` opens it.

use skarn_ipc::{
    action::{Action, OutputRef, Signal, Toggle, WorkspaceRef},
    model::Window,
};
use smithay::utils::{Logical, Point};

use super::{
    bar::{BarItem, Slot, SlotPlace},
    component::{BarPaint, Component, Cx, Intent, PopupId},
    desk::DeskView,
    host::{AnchorSpec, Place},
    strings,
};
use crate::state::Skarn;
use crate::ui::kit::{
    measure::TextMeasure,
    widget_id,
    widgets::menu::{MenuItem, MenuKind, MenuModel, MenuOutcome},
    WidgetId,
};

/// The menu's width.
pub const MENU_WIDTH: i32 = 220;

/// The items' ids: the rows of the first level, then the submenus' rows from [`WORKSPACES`] and
/// [`OUTPUTS`] on.
pub const MINIMIZE: u32 = 1;
pub const MAXIMIZE: u32 = 2;
pub const FULLSCREEN: u32 = 3;
pub const WORKSPACE: u32 = 4;
pub const OUTPUT: u32 = 5;
pub const CLOSE: u32 = 6;
pub const FORCE_KILL: u32 = 7;
const SEPARATOR_STATE: u32 = 8;
const SEPARATOR_CLOSE: u32 = 9;
pub const NO_SCREENCAST: u32 = 10;
pub const ALWAYS_ON_TOP: u32 = 11;
pub const PINNED: u32 = 12;
/// Workspace `n` is `WORKSPACES + n`.
pub const WORKSPACES: u32 = 100;
/// The `n`th output of the desk's list is `OUTPUTS + n`.
pub const OUTPUTS: u32 = 200;

/// How many numbered workspaces the submenu offers, as `Super+1` … `Super+9` reach.
pub const WORKSPACE_COUNT: u32 = 9;

/// The widget the menu is answered for: the component owns no surface of its own.
const WIDGET: WidgetId = widget_id("window-menu");

/// The chords bound to the menu's actions, shown at the right of their rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shortcuts {
    pub minimize: Option<String>,
    pub maximize: Option<String>,
    pub fullscreen: Option<String>,
    pub close: Option<String>,
}

/// The number of the workspace `window` is on, if it is a numbered one.
fn workspace_number(window: &Window, desk: &DeskView) -> Option<u32> {
    let id = window.workspace.as_ref()?;
    desk.workspaces.iter().find(|workspace| workspace.id == *id)?.number
}

/// The menu of `window` on `desk`.
pub fn model(window: &Window, desk: &DeskView, shortcuts: &Shortcuts) -> MenuModel {
    let with_shortcut = |item: MenuItem, chord: &Option<String>| MenuItem {
        shortcut: chord.clone(),
        ..item
    };
    let mut items = vec![
        with_shortcut(MenuItem::new(MINIMIZE, strings::WINDOW_MINIMIZE), &shortcuts.minimize),
        with_shortcut(
            MenuItem::new(
                MAXIMIZE,
                if window.maximized {
                    strings::WINDOW_RESTORE
                } else {
                    strings::WINDOW_MAXIMIZE
                },
            ),
            &shortcuts.maximize,
        ),
        with_shortcut(
            MenuItem::new(
                FULLSCREEN,
                if window.fullscreen {
                    strings::WINDOW_LEAVE_FULLSCREEN
                } else {
                    strings::WINDOW_FULLSCREEN
                },
            ),
            &shortcuts.fullscreen,
        ),
        MenuItem {
            kind: MenuKind::Check(window.always_on_top),
            ..MenuItem::new(ALWAYS_ON_TOP, strings::WINDOW_ALWAYS_ON_TOP)
        },
        MenuItem {
            kind: MenuKind::Check(window.pinned),
            ..MenuItem::new(PINNED, strings::WINDOW_PINNED)
        },
        MenuItem::separator(SEPARATOR_STATE),
    ];
    let current = workspace_number(window, desk);
    let workspaces = (1..=WORKSPACE_COUNT)
        .map(|n| MenuItem {
            kind: MenuKind::Radio(current == Some(n)),
            ..MenuItem::new(WORKSPACES + n, strings::window_workspace(n))
        })
        .collect();
    items.push(MenuItem::submenu(
        WORKSPACE,
        strings::WINDOW_MOVE_TO_WORKSPACE,
        Some(MenuModel::new(workspaces, 0)),
    ));
    if desk.outputs.len() > 1 {
        let outputs = desk
            .outputs
            .iter()
            .enumerate()
            .map(|(n, output)| MenuItem {
                kind: MenuKind::Radio(window.output.as_deref() == Some(output.name.as_str())),
                ..MenuItem::new(OUTPUTS + n as u32, output.name.clone())
            })
            .collect();
        items.push(MenuItem::submenu(
            OUTPUT,
            strings::WINDOW_MOVE_TO_OUTPUT,
            Some(MenuModel::new(outputs, 0)),
        ));
    }
    items.push(MenuItem {
        kind: MenuKind::Check(window.no_screencast),
        ..MenuItem::new(NO_SCREENCAST, strings::WINDOW_NO_SCREENCAST)
    });
    items.push(MenuItem::separator(SEPARATOR_CLOSE));
    items.push(with_shortcut(MenuItem::new(CLOSE, strings::WINDOW_CLOSE), &shortcuts.close));
    items.push(MenuItem {
        danger: true,
        enabled: window.pid.is_some(),
        ..MenuItem::new(FORCE_KILL, strings::TASK_FORCE_KILL)
    });
    MenuModel::new(items, MENU_WIDTH)
}

/// What choosing the item at `path` of the menu of window `id` asks for; `desk` names the
/// outputs of the monitor submenu.
pub fn intents(id: &str, path: &[u32], desk: &DeskView) -> Vec<Intent> {
    let id = Some(id.to_owned());
    let action = match path {
        [MINIMIZE] => Action::MinimizeWindow { state: Toggle::On, id },
        [MAXIMIZE] => Action::MaximizeWindow {
            state: Toggle::Toggle,
            id,
        },
        [FULLSCREEN] => Action::FullscreenWindow {
            state: Toggle::Toggle,
            id,
            output: None,
        },
        [WORKSPACE, n] if (WORKSPACES + 1..=WORKSPACES + WORKSPACE_COUNT).contains(n) => {
            Action::MoveWindowToWorkspace {
                workspace: WorkspaceRef::Number(n - WORKSPACES),
                id,
                follow: true,
            }
        }
        [OUTPUT, n] if *n >= OUTPUTS => {
            let Some(output) = desk.outputs.get((n - OUTPUTS) as usize) else {
                return Vec::new();
            };
            Action::MoveWindowToOutput {
                output: OutputRef::Name(output.name.clone()),
                id,
                follow: true,
            }
        }
        [ALWAYS_ON_TOP] => Action::SetWindowAlwaysOnTop {
            state: Toggle::Toggle,
            id,
        },
        [PINNED] => Action::SetWindowPinned {
            state: Toggle::Toggle,
            id,
        },
        [NO_SCREENCAST] => Action::SetWindowNoScreencast {
            state: Toggle::Toggle,
            id,
            app: false,
        },
        [CLOSE] => Action::CloseWindow { id },
        [FORCE_KILL] => Action::KillWindow {
            id,
            signal: Signal::Kill,
        },
        _ => return Vec::new(),
    };
    vec![Intent::Action(action)]
}

/// The window menu's component: no item on the bar; it answers the menu `Skarn` opens.
#[derive(Debug, Default)]
pub struct WindowMenu;

impl Component for WindowMenu {
    fn slot(&self) -> Slot {
        // It has no item, so no place on the bar; a slot it must name all the same.
        Slot::ControlCentre
    }

    fn bar_item(&self, _cx: &Cx<'_>, _measure: &mut TextMeasure<'_>) -> Option<BarItem> {
        None
    }

    fn draw_bar(&self, _cx: &Cx<'_>, _place: &SlotPlace, _paint: &mut BarPaint<'_>) {}

    fn bar_anchors(&self, _cx: &Cx<'_>) -> Vec<AnchorSpec> {
        Vec::new()
    }

    fn owns(&self, _widget: WidgetId) -> bool {
        false
    }

    fn button_of(&self, id: &PopupId) -> Option<WidgetId> {
        matches!(id, PopupId::WindowMenu(_)).then_some(WIDGET)
    }

    fn menu_outcome(&mut self, owner: &PopupId, outcome: MenuOutcome, cx: &Cx<'_>) -> Vec<Intent> {
        let (PopupId::WindowMenu(id), MenuOutcome::Activated(path)) = (owner, outcome) else {
            return Vec::new();
        };
        intents(id, &path, cx.desk)
    }
}

impl Skarn {
    /// Opens the window menu of `window` at `point` (global, logical), as a right click on its
    /// titlebar or the client's `show_window_menu` asks; `false` when it cannot be shown (the
    /// panel is off, the session locked, the window not listed).
    pub(crate) fn panel_window_menu(&mut self, window: &smithay::desktop::Window, point: Point<f64, Logical>) -> bool {
        if !self.panel.enabled || self.is_locked() {
            return false;
        }
        let Some(id) = self.ipc_window_id(window) else {
            return false;
        };
        let Some(output) = self.space.output_under(point).next().cloned() else {
            return false;
        };
        let Some(area) = self.space.output_geometry(&output) else {
            return false;
        };
        let desk = self.panel_desk_view();
        let Some(listed) = desk.windows.iter().find(|listed| listed.id == id) else {
            return false;
        };
        let model = model(listed, &desk, &self.window_menu_shortcuts());
        let owner = PopupId::WindowMenu(id);
        let Some(component) = self
            .panel
            .ui
            .components
            .iter()
            .position(|component| component.button_of(&owner).is_some())
        else {
            return false;
        };
        let local = (point - area.loc.to_f64()).to_i32_round();
        self.panel_apply_intents(vec![Intent::ClosePopup], None);
        self.panel_open_menu_at(
            component,
            &owner,
            model,
            &output.name(),
            Place::AtPoint {
                point: local,
                offset: (0, 0),
            },
        );
        true
    }

    /// The chords bound to the menu's actions on the focused window, the first of each.
    fn window_menu_shortcuts(&self) -> Shortcuts {
        let chord = |wanted: &[&str]| {
            self.binds
                .iter()
                .find(|bind| {
                    wanted.contains(&bind.action.name())
                        && bind.action.to_value().as_object().is_some_and(|table| {
                            // An action on a window of its own is not the focused window's.
                            table.values().all(|args| args.get("id").is_none())
                        })
                })
                .map(|bind| bind.chord().describe())
        };
        Shortcuts {
            minimize: chord(&["minimize-window"]),
            maximize: chord(&["toggle-maximize"]),
            fullscreen: chord(&["toggle-fullscreen"]),
            close: chord(&["close-window"]),
        }
    }
}

#[cfg(test)]
mod tests {
    use skarn_ipc::model::Workspace;

    use super::*;
    use crate::panel::desk::OutputFacts;

    fn window(maximized: bool, fullscreen: bool, pid: Option<u32>) -> Window {
        Window {
            id: "7".into(),
            maximized,
            fullscreen,
            pid,
            workspace: Some("ws-3".into()),
            output: Some("DP-2".into()),
            ..Window::default()
        }
    }

    fn desk(outputs: &[&str]) -> DeskView {
        DeskView {
            workspaces: vec![Workspace {
                id: "ws-3".into(),
                number: Some(3),
                ..Workspace::default()
            }],
            outputs: outputs
                .iter()
                .map(|name| OutputFacts {
                    name: (*name).into(),
                    logical: Default::default(),
                    scale: 1.0,
                    lit: true,
                    fullscreen_shown: false,
                    bar_flat: false,
                })
                .collect(),
            ..DeskView::default()
        }
    }

    fn labels(model: &MenuModel) -> Vec<&str> {
        model.items.iter().map(|item| item.label.as_str()).collect()
    }

    fn submenu(model: &MenuModel, id: u32) -> &MenuModel {
        let item = model.items.iter().find(|item| item.id == id).expect("the row is there");
        let MenuKind::Submenu(Some(sub)) = &item.kind else {
            panic!("{id} opens no submenu");
        };
        sub
    }

    #[test]
    fn the_no_screencast_row_is_a_tick_that_toggles_this_window() {
        let shortcuts = Shortcuts::default();
        let mut marked = window(false, false, Some(42));
        let plain = model(&marked, &desk(&["DP-1"]), &shortcuts);
        let row = |model: &MenuModel| model.items.iter().find(|item| item.id == NO_SCREENCAST).cloned().unwrap();
        assert_eq!(row(&plain).kind, MenuKind::Check(false));
        assert_eq!(row(&plain).label, "No screen cast");
        marked.no_screencast = true;
        assert_eq!(row(&model(&marked, &desk(&["DP-1"]), &shortcuts)).kind, MenuKind::Check(true));
        // This window, not its application: the panel's menu of an opened app does that.
        assert_eq!(
            intents("w1", &[NO_SCREENCAST], &desk(&["DP-1"])),
            [Intent::Action(Action::SetWindowNoScreencast {
                state: Toggle::Toggle,
                id: Some("w1".into()),
                app: false,
            })]
        );
    }

    #[test]
    fn the_on_top_and_all_workspaces_rows_are_ticks_that_toggle_this_window() {
        let shortcuts = Shortcuts::default();
        let mut marked = window(false, false, Some(42));
        let kind = |window: &Window, id: u32| {
            let model = model(window, &desk(&["DP-1"]), &shortcuts);
            model.items.iter().find(|item| item.id == id).map(|item| item.kind.clone())
        };
        assert_eq!(kind(&marked, ALWAYS_ON_TOP), Some(MenuKind::Check(false)));
        assert_eq!(kind(&marked, PINNED), Some(MenuKind::Check(false)));
        marked.always_on_top = true;
        assert_eq!(kind(&marked, ALWAYS_ON_TOP), Some(MenuKind::Check(true)));
        assert_eq!(kind(&marked, PINNED), Some(MenuKind::Check(false)));
        marked.pinned = true;
        assert_eq!(kind(&marked, PINNED), Some(MenuKind::Check(true)));
        assert_eq!(
            intents("w1", &[ALWAYS_ON_TOP], &desk(&["DP-1"])),
            [Intent::Action(Action::SetWindowAlwaysOnTop {
                state: Toggle::Toggle,
                id: Some("w1".into()),
            })]
        );
        assert_eq!(
            intents("w1", &[PINNED], &desk(&["DP-1"])),
            [Intent::Action(Action::SetWindowPinned {
                state: Toggle::Toggle,
                id: Some("w1".into()),
            })]
        );
    }

    #[test]
    fn the_rows_follow_the_windows_state() {
        let shortcuts = Shortcuts {
            fullscreen: Some("Super+F11".into()),
            close: Some("Alt+F4".into()),
            ..Shortcuts::default()
        };
        let model = model(&window(false, false, Some(42)), &desk(&["DP-1"]), &shortcuts);
        assert_eq!(
            labels(&model),
            [
                "Minimize",
                "Maximize",
                "Fullscreen",
                "Always on top",
                "On all workspaces",
                "",
                "Move to workspace",
                "No screen cast",
                "",
                "Close",
                "Force kill"
            ]
        );
        let row = |id| model.items.iter().find(|item| item.id == id).unwrap();
        assert_eq!(row(FULLSCREEN).shortcut.as_deref(), Some("Super+F11"));
        assert_eq!(row(CLOSE).shortcut.as_deref(), Some("Alt+F4"));
        assert_eq!(row(MINIMIZE).shortcut, None);
        assert!(row(FORCE_KILL).enabled && row(FORCE_KILL).danger);
        // The window's workspace is marked.
        let workspaces = submenu(&model, WORKSPACE);
        assert_eq!(workspaces.items.len(), 9);
        let marked: Vec<u32> = workspaces
            .items
            .iter()
            .filter(|item| item.kind == MenuKind::Radio(true))
            .map(|item| item.id)
            .collect();
        assert_eq!(marked, [WORKSPACES + 3]);

        // Maximized and fullscreen: the rows undo it; no pid: nothing to kill.
        let model = model_of(&window(true, true, None), &desk(&["DP-1", "DP-2"]));
        assert_eq!(
            labels(&model),
            [
                "Minimize",
                "Restore",
                "Leave fullscreen",
                "Always on top",
                "On all workspaces",
                "",
                "Move to workspace",
                "Move to monitor",
                "No screen cast",
                "",
                "Close",
                "Force kill"
            ]
        );
        assert!(!model.items.last().unwrap().enabled);
        let outputs = submenu(&model, OUTPUT);
        assert_eq!(
            outputs.items.iter().map(|item| (item.label.as_str(), item.kind.clone())).collect::<Vec<_>>(),
            [("DP-1", MenuKind::Radio(false)), ("DP-2", MenuKind::Radio(true))]
        );
    }

    fn model_of(window: &Window, desk: &DeskView) -> MenuModel {
        model(window, desk, &Shortcuts::default())
    }

    #[test]
    fn every_row_is_an_action_on_the_window() {
        let desk = desk(&["DP-1", "DP-2"]);
        let action = |path: &[u32]| match intents("7", path, &desk).as_slice() {
            [Intent::Action(action)] => action.clone(),
            other => panic!("{path:?}: {other:?}"),
        };
        let id = Some("7".to_owned());
        assert_eq!(action(&[MINIMIZE]), Action::MinimizeWindow { state: Toggle::On, id: id.clone() });
        assert_eq!(
            action(&[MAXIMIZE]),
            Action::MaximizeWindow {
                state: Toggle::Toggle,
                id: id.clone()
            }
        );
        assert_eq!(
            action(&[FULLSCREEN]),
            Action::FullscreenWindow {
                state: Toggle::Toggle,
                id: id.clone(),
                output: None
            }
        );
        assert_eq!(
            action(&[WORKSPACE, WORKSPACES + 5]),
            Action::MoveWindowToWorkspace {
                workspace: WorkspaceRef::Number(5),
                id: id.clone(),
                follow: true
            }
        );
        assert_eq!(
            action(&[OUTPUT, OUTPUTS + 1]),
            Action::MoveWindowToOutput {
                output: OutputRef::Name("DP-2".into()),
                id: id.clone(),
                follow: true
            }
        );
        assert_eq!(action(&[CLOSE]), Action::CloseWindow { id: id.clone() });
        assert_eq!(
            action(&[FORCE_KILL]),
            Action::KillWindow {
                id,
                signal: Signal::Kill
            }
        );
        // A row that is not there, or an output gone since: nothing.
        assert!(intents("7", &[OUTPUT, OUTPUTS + 5], &desk).is_empty());
        assert!(intents("7", &[WORKSPACE, WORKSPACES + 10], &desk).is_empty());
        assert!(intents("7", &[SEPARATOR_CLOSE], &desk).is_empty());
    }

    #[test]
    fn a_right_click_on_a_titlebar_opens_the_menu_at_the_pointer() {
        use crate::{
            decor::DecorationHit,
            panel::{host::MouseButton, testkit::PanelHarness},
            ui::kit::widgets::menu::row_id,
        };
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let mut app = h.connect();
        let toplevel = app.window(&mut h, 300, 200);
        // Decorated by Skarn, as `zxdg_toplevel_decoration_v1` asks; the next commit frames it.
        let window = h.state.space.elements().last().cloned().expect("the window is mapped");
        crate::window::set_decorations(window.toplevel().expect("a toplevel"), crate::window::Decorations::Server);
        toplevel.surface.commit();
        app.sync(&mut h);
        h.state.capture_refresh();
        h.turn();
        let geometry = h.state.space.element_geometry(&window).expect("in the space");
        let x = f64::from(geometry.loc.x + 40);
        let at: smithay::utils::Point<f64, smithay::utils::Logical> = (geometry.loc.y - 60..=geometry.loc.y + 60)
            .map(|y| (x, f64::from(y)).into())
            .find(|point| matches!(h.state.decoration_under(*point), Some((_, DecorationHit::Titlebar))))
            .expect("the window has a titlebar");

        h.click_at(at, MouseButton::Right);
        let root = {
            let menus = &h.state.panel.ui.menus;
            assert_eq!(menus.len(), 1, "the right click opened one menu");
            assert!(matches!(menus[0].popup, PopupId::WindowMenu(_)), "{:?}", menus[0].popup);
            let model = menus[0].stack.model();
            assert_eq!(model.item(MAXIMIZE).map(|item| item.label.as_str()), Some("Maximize"));
            assert_eq!(model.item(CLOSE).and_then(|item| item.shortcut.as_deref()), Some("Alt+F4"));
            assert_eq!(model.item(FULLSCREEN).and_then(|item| item.shortcut.as_deref()), Some("Super+F11"));
            menus[0].stack.root().expect("the menu's root")
        };
        h.anchors();
        let menu = h.state.panel.host.rect(root).expect("the menu is placed");
        assert_eq!(menu.loc, at.to_i32_round(), "at the pointer, on an output at the origin");

        // Maximize: the window is asked to, and the menu is gone.
        let row = h.state.panel.host.widget_rect(root, row_id(MAXIMIZE)).expect("the row is drawn");
        let on = (
            f64::from(row.loc.x + row.size.w / 2),
            f64::from(row.loc.y + row.size.h / 2),
        );
        h.state.panel.ui.applied.clear();
        h.click_at(on, MouseButton::Left);
        assert!(
            h.state
                .panel
                .ui
                .applied
                .iter()
                .any(|intent| matches!(intent, Intent::Action(Action::MaximizeWindow { id: Some(_), .. }))),
            "{:?}",
            h.state.panel.ui.applied
        );
        assert!(h.state.panel.ui.menus.is_empty());
    }
}
