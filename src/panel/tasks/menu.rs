//! The task menu (03 §6.4.4): what a right click on an opened app offers, 240 px wide, above
//! its cell. In order: the desktop entry's own actions (`[Desktop Action …]`, each with its icon
//! or the app's), **New window** (the entry launched again) and **Pin to panel** (or **Unpin from
//! panel**) while the app has an entry, a separator after them, **Fullscreen** (or **Leave
//! fullscreen**: one window, the app's active one, else the one focused last,
//! [`TaskGroup::current`]; going fullscreen focuses it first, since a fullscreen window covers
//! the bar only while it has the focus), **No screen cast** (ticked while
//! screen captures show every window of the app black: `set-window-no-screencast` with `app`,
//! which also covers the windows the app opens later), **Close window** or **Close all
//! windows**, and **Force kill** in the danger colour, disabled when no window has a pid; a
//! pinned app that is not running has none of the last four. The kit's menu does the keys
//! (↑/↓, Enter, Esc). Pinning is the component's to do ([`super::Tasks`]).
//!
//! The app's desktop entry is the one Skarn matched for its titlebar icon (`icon.desktop_id`),
//! else the catalogue's entry whose id or `StartupWMClass` is the app id, ignoring case
//! (03 §6.4.1). [`model`] and [`intents`] are pure, so the entries are tested without a menu.

use skarn_ipc::action::{Action, Signal, Toggle};
use skarn_panel_proto::panel::{App, AppId, IconRef};

use super::TaskGroup;
use crate::{
    panel::{component::Intent, core::images, strings},
    ui::kit::widgets::menu::{MenuIcon, MenuItem, MenuKind, MenuModel},
};

/// The menu's width (UX §3.2).
pub const MENU_WIDTH: i32 = 240;

/// The items' ids: the fixed rows, then the desktop actions from [`ACTIONS`] on.
pub const NEW_WINDOW: u32 = 1;
pub const CLOSE: u32 = 2;
pub const FORCE_KILL: u32 = 3;
const SEPARATOR: u32 = 4;
/// **Pin to panel** / **Unpin from panel**.
pub const PIN: u32 = 5;
/// **No screen cast**, a tick.
pub const NO_SCREENCAST: u32 = 6;
/// **Fullscreen** / **Leave fullscreen**.
pub const FULLSCREEN: u32 = 7;
pub const ACTIONS: u32 = 100;

/// A desktop action of an app, as the menu shows and launches it.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskAction {
    pub id: String,
    pub name: String,
    pub icon: IconRef,
}

/// What the menu needs of an app of the helper's catalogue.
#[derive(Clone, Debug, PartialEq)]
pub struct TaskApp {
    pub id: AppId,
    pub startup_wm_class: Option<String>,
    pub icon: IconRef,
    pub actions: Vec<TaskAction>,
}

impl TaskApp {
    /// The menu's copy of `app`.
    pub fn of(app: &App) -> TaskApp {
        TaskApp {
            id: app.id.clone(),
            startup_wm_class: app.startup_wm_class.clone(),
            icon: app.icon.clone(),
            actions: app
                .actions
                .iter()
                .map(|action| TaskAction {
                    id: action.id.clone(),
                    name: action.name.clone(),
                    icon: action.icon.clone(),
                })
                .collect(),
        }
    }
}

/// The desktop entry of `group` among `apps` (see the module documentation).
pub fn entry<'a>(group: &TaskGroup, apps: &'a [TaskApp]) -> Option<&'a TaskApp> {
    let first = group.windows.first()?;
    let matched = first
        .icon
        .desktop_id
        .as_deref()
        .map(|id| id.strip_suffix(".desktop").unwrap_or(id));
    if let Some(found) = matched.and_then(|id| apps.iter().find(|app| app.id.0 == id)) {
        return Some(found);
    }
    let app_id = first.app_id.trim();
    if app_id.is_empty() {
        return None;
    }
    apps.iter().find(|app| {
        app.id.0.eq_ignore_ascii_case(app_id)
            || app
                .startup_wm_class
                .as_deref()
                .is_some_and(|class| class.eq_ignore_ascii_case(app_id))
    })
}

/// A menu row's icon for `icon`.
fn menu_icon(icon: &IconRef) -> Option<MenuIcon> {
    match icon {
        IconRef::None => None,
        IconRef::Name(name) => Some(MenuIcon::Theme(name.clone())),
        IconRef::Image(image) => Some(MenuIcon::Image(images::key(*image))),
    }
}

/// The menu of `group`, whose desktop entry is `entry`.
pub fn model(group: &TaskGroup, entry: Option<&TaskApp>) -> MenuModel {
    let mut items = Vec::new();
    if let Some(entry) = entry {
        for (n, action) in entry.actions.iter().enumerate() {
            items.push(MenuItem {
                icon: menu_icon(&action.icon).or_else(|| menu_icon(&entry.icon)),
                ..MenuItem::new(ACTIONS + n as u32, action.name.clone())
            });
        }
        items.push(MenuItem::new(NEW_WINDOW, strings::TASK_NEW_WINDOW));
        let pin = if group.pinned.is_some() {
            strings::TASK_UNPIN
        } else {
            strings::TASK_PIN
        };
        items.push(MenuItem::new(PIN, pin));
        if !group.windows.is_empty() {
            items.push(MenuItem::separator(SEPARATOR));
        }
    }
    if !group.windows.is_empty() {
        let fullscreen = group.current().is_some_and(|window| window.fullscreen);
        items.push(MenuItem::new(
            FULLSCREEN,
            if fullscreen {
                strings::WINDOW_LEAVE_FULLSCREEN
            } else {
                strings::WINDOW_FULLSCREEN
            },
        ));
        items.push(MenuItem {
            kind: MenuKind::Check(no_screencast(group)),
            ..MenuItem::new(NO_SCREENCAST, strings::WINDOW_NO_SCREENCAST)
        });
        items.push(MenuItem::new(CLOSE, strings::task_close(group.windows.len())));
        items.push(MenuItem {
            danger: true,
            enabled: group.pid().is_some(),
            ..MenuItem::new(FORCE_KILL, strings::TASK_FORCE_KILL)
        });
    }
    MenuModel::new(items, MENU_WIDTH)
}

/// Whether screen captures show none of `group`'s windows: the menu's tick.
pub fn no_screencast(group: &TaskGroup) -> bool {
    !group.windows.is_empty() && group.windows.iter().all(|window| window.no_screencast)
}

/// What choosing item `item` of the menu of `group` (entry `entry`) asks for.
pub fn intents(group: &TaskGroup, entry: Option<&TaskApp>, item: u32) -> Vec<Intent> {
    match item {
        // The whole application, the windows it opens later included: on unless every window is
        // marked already. A group is one application, but its windows may carry several
        // application ids (a desktop entry's class matches more than one): one action for each.
        NO_SCREENCAST => {
            let state = if no_screencast(group) { Toggle::Off } else { Toggle::On };
            let mut apps: Vec<&str> = Vec::new();
            group
                .windows
                .iter()
                .filter(|window| {
                    let app = window.app_id.as_str();
                    let first = !apps.iter().any(|seen| seen.eq_ignore_ascii_case(app));
                    if first {
                        apps.push(app);
                    }
                    // Windows without an application id are each their own.
                    first || app.trim().is_empty()
                })
                .map(|window| {
                    Intent::Action(Action::SetWindowNoScreencast {
                        state,
                        id: Some(window.id.clone()),
                        app: true,
                    })
                })
                .collect()
        }
        // The window's state as it is now decides, not a toggle. Going fullscreen takes the focus
        // first, which also restores a minimised window and shows its workspace: without it the
        // window would be fullscreen behind the bar.
        FULLSCREEN => {
            let Some(window) = group.current() else {
                return Vec::new();
            };
            let id = Some(window.id.clone());
            let fullscreen = |state| {
                Intent::Action(Action::FullscreenWindow {
                    state,
                    id: id.clone(),
                    output: None,
                })
            };
            if window.fullscreen {
                return vec![fullscreen(Toggle::Off)];
            }
            vec![
                Intent::Action(Action::FocusWindow {
                    id: id.clone(),
                    app_id: None,
                    title: None,
                    raise: true,
                    warp_pointer: false,
                }),
                fullscreen(Toggle::On),
            ]
        }
        NEW_WINDOW => entry
            .map(|entry| Intent::Launch {
                app: entry.id.clone(),
                action: None,
            })
            .into_iter()
            .collect(),
        CLOSE => group
            .windows
            .iter()
            .map(|window| {
                Intent::Action(Action::CloseWindow {
                    id: Some(window.id.clone()),
                })
            })
            .collect(),
        // `kill-window` signals the window's process: windows without a pid are left alone.
        FORCE_KILL => group
            .windows
            .iter()
            .filter(|window| window.pid.is_some())
            .map(|window| {
                Intent::Action(Action::KillWindow {
                    id: Some(window.id.clone()),
                    signal: Signal::Kill,
                })
            })
            .collect(),
        n if n >= ACTIONS => {
            let action = entry.and_then(|entry| Some((entry, entry.actions.get((n - ACTIONS) as usize)?)));
            action
                .map(|(entry, action)| Intent::Launch {
                    app: entry.id.clone(),
                    action: Some(action.id.clone()),
                })
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}
