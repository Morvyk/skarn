//! The opened apps' tests (03 §6.4's units for CMP.5): grouping and order, clicks, the menu's
//! entries, the indicator and the overflow, from the fixture's desk; then the whole compositor
//! with windows of a real client, clicked through their anchors.

use std::time::Duration;

use skarn_ipc::{
    action::{Action, Signal, Toggle},
    model::{Window, WindowIcon, Workspace},
};
use skarn_panel_proto::panel::{AppId, IconRef};

use super::{menu::*, *};
use crate::{
    input::seat_tests::Watchdog,
    panel::{
        bar,
        component::{PanelUi, UiSurface},
        config::PanelConfig,
        fixtures,
        host::Band,
        testkit::PanelHarness,
        theme::PanelTheme,
    },
    ui::kit::{
        measure::MeasureCache,
        widgets::menu::{row_id, MenuIcon, MenuKind, MenuModel},
        Prim, WidgetState,
    },
};

fn world() -> World {
    let mut world = World::new(PanelTheme::default(), PanelConfig::default());
    world.desk = fixtures::desk();
    world.wall = fixtures::wall(Duration::ZERO);
    world
}

fn window(id: &str, app_id: &str, pid: Option<u32>, workspace: &str, x: i32) -> Window {
    Window {
        id: id.into(),
        created_seq: id.trim_start_matches('w').parse().unwrap_or(0),
        app_id: app_id.into(),
        pid,
        workspace: Some(workspace.into()),
        geometry: skarn_ipc::model::Rect {
            x,
            y: 10,
            width: 300,
            height: 200,
        },
        ..Window::default()
    }
}

fn keys(groups: &[TaskGroup]) -> Vec<&str> {
    groups.iter().map(|group| group.key.as_str()).collect()
}

fn ids(group: &TaskGroup) -> Vec<&str> {
    group.windows.iter().map(|window| window.id.as_str()).collect()
}

fn click(button: MouseButton) -> PanelActivation {
    PanelActivation::Click { button, double: false }
}

fn focus(id: &str) -> Intent {
    Intent::Action(Action::FocusWindow {
        id: Some(id.into()),
        app_id: None,
        title: None,
        raise: true,
        warp_pointer: false,
    })
}

fn close(id: &str) -> Intent {
    Intent::Action(Action::CloseWindow { id: Some(id.into()) })
}

#[test]
fn grouping_keys_and_stable_order() {
    let mut desk = fixtures::desk();
    // The fixture: six windows of four apps, grouped by app id in listing order.
    let order = next_order(&[], &desk);
    assert_eq!(order, ["firefox", "org.kde.konsole", "org.kde.dolphin", "code"]);
    let found = groups(&desk, &order);
    assert_eq!(ids(&found[0]), ["w1", "w2"]);
    // Konsole's windows by workspace number: w3 on 2 before w6 on 3.
    assert_eq!(ids(&found[1]), ["w3", "w6"]);

    // The keys: the app id in lower case, else the pid, else the window.
    let mut shouting = window("w7", "Firefox", Some(7), "1", 0);
    assert_eq!(app_key(&shouting), "firefox");
    shouting.app_id = "  ".into();
    assert_eq!(app_key(&shouting), "pid-7");
    shouting.pid = None;
    assert_eq!(app_key(&shouting), "id-w7");

    // Special workspaces and 1 × 1 windows are no tasks.
    desk.workspaces.push(Workspace {
        id: "special:scratch".into(),
        special: true,
        ..Workspace::default()
    });
    desk.windows.push(window("w8", "scratchy", None, "special:scratch", 0));
    let mut tiny = window("w9", "tiny", None, "1", 0);
    tiny.geometry.width = 1;
    tiny.geometry.height = 1;
    desk.windows.push(tiny);
    assert_eq!(next_order(&order, &desk), order);

    // Windows within a group: by workspace number, then x, then y.
    desk.windows.push(window("w10", "FIREFOX", Some(10), "1", -500));
    let found = groups(&desk, &order);
    assert_eq!(ids(&found[0]), ["w10", "w1", "w2"], "same workspace: left to right");

    // A new app comes last; a group gone leaves the rest in their places.
    desk.windows.insert(0, window("w0", "org.gnome.Maps", Some(3), "1", 0));
    let order = next_order(&order, &desk);
    assert_eq!(order.last().map(String::as_str), Some("org.gnome.maps"));
    desk.windows.retain(|window| window.app_id != "org.kde.konsole");
    let order = next_order(&order, &desk);
    assert_eq!(order, ["firefox", "org.kde.dolphin", "code", "org.gnome.maps"]);
    // Konsole again: last, not its old place.
    desk.windows.push(window("w11", "org.kde.konsole", Some(11), "1", 0));
    let order = next_order(&order, &desk);
    assert_eq!(keys(&groups(&desk, &order)).last(), Some(&"org.kde.konsole"));
}

#[test]
fn click_cycles_focused_group() {
    let mut desk = fixtures::desk();
    let order = next_order(&[], &desk);
    let konsole = groups(&desk, &order).remove(1);
    // Konsole has the active window (w3): a click goes to the next one, then around.
    assert_eq!(desk.active_window.as_deref(), Some("w3"));
    assert_eq!(konsole.click(&desk, MouseButton::Left), [focus("w6")]);
    desk.active_window = Some("w6".into());
    assert_eq!(konsole.click(&desk, MouseButton::Left), [focus("w3")]);

    // An app that is not focused: its window focused last, whatever the order.
    let mut firefox = groups(&desk, &order).remove(0);
    firefox.windows[0].focus_seq = 40;
    firefox.windows[1].focus_seq = 30;
    assert_eq!(firefox.click(&desk, MouseButton::Left), [focus("w1")]);
    // The minimised Dolphin is focused (and so restored) by `focus-window`.
    let dolphin = groups(&desk, &order).remove(2);
    assert!(dolphin.minimised());
    assert_eq!(dolphin.click(&desk, MouseButton::Left), [focus("w4")]);
    // The right button is the menu's.
    assert!(firefox.click(&desk, MouseButton::Right).is_empty());
}

#[test]
fn middle_click_targets_active_or_latest() {
    let desk = fixtures::desk();
    let order = next_order(&[], &desk);
    let all = groups(&desk, &order);
    // Focused Konsole: its active window, not the one focused last among the others.
    assert_eq!(all[1].click(&desk, MouseButton::Middle), [close("w3")]);
    // Firefox: the one focused last (w2's stamp is the higher).
    assert_eq!(all[0].click(&desk, MouseButton::Middle), [close("w2")]);
}

/// The catalogue of the fixture, as the component copies it.
fn apps() -> Vec<TaskApp> {
    fixtures::model().apps().map(TaskApp::of).collect()
}

fn labels(model: &MenuModel) -> Vec<&str> {
    model
        .items
        .iter()
        .map(|item| match item.kind {
            MenuKind::Separator => "--",
            _ => item.label.as_str(),
        })
        .collect()
}

#[test]
fn pinned_apps_come_first_and_start_when_not_running() {
    let desk = fixtures::desk();
    let running = groups(&desk, &next_order(&[], &desk));
    let apps = apps();
    let firefox = entry(&running[0], &apps).expect("Firefox's entry").clone();
    let absent = TaskApp {
        id: AppId("org.example.absent".into()),
        startup_wm_class: None,
        icon: skarn_panel_proto::panel::IconRef::Name("absent-icon".into()),
        actions: Vec::new(),
    };
    // Nothing pinned: the bar as before.
    assert_eq!(with_pinned(running.clone(), &[]), running);
    // An app that is not running, then Firefox (running): both first, in the pinned order.
    let all = with_pinned(running.clone(), &[absent.clone(), firefox.clone()]);
    assert_eq!(all.len(), running.len() + 1);
    assert_eq!(all[0].key, "pin:org.example.absent");
    assert!(all[0].windows.is_empty());
    assert_eq!(all[1].key, running[0].key, "the running group takes its pinned place");
    assert_eq!(all[1].pinned.as_ref().map(|app| app.id.clone()), Some(firefox.id.clone()));
    assert_eq!(all[1].windows, running[0].windows);
    // The one not running shows its entry's icon and starts on a click.
    let icon = all[0].icon(&desk);
    assert_eq!((icon.name.as_deref(), icon.app_id.as_str()), (Some("absent-icon"), "org.example.absent"));
    assert_eq!(
        all[0].click(&desk, MouseButton::Left),
        [Intent::Launch {
            app: AppId("org.example.absent".into()),
            action: None,
        }]
    );
    assert!(all[0].click(&desk, MouseButton::Right).is_empty());
    // Its menu: unpin, and nothing to close.
    let model = menu::model(&all[0], all[0].pinned.as_ref());
    assert_eq!(labels(&model), ["New window", "Unpin from panel"]);
    assert_eq!(labels(&menu::model(&all[1], all[1].pinned.as_ref()))[3], "Unpin from panel");
}

/// A capture shows black where the preview shows a window marked "no screen cast": that
/// window's block, or the whole card once every window of the app is marked.
#[test]
fn the_preview_veils_the_blocks_of_marked_windows() {
    use crate::panel::{
        host::Veil,
        tasks::preview::{veil_of, window_widget},
    };

    let desk = fixtures::desk();
    let all = groups(&desk, &next_order(&[], &desk));
    let firefox = &all[0];
    assert_eq!(firefox.windows.len(), 2);
    assert_eq!(veil_of(firefox), Veil::None);
    let mut one = firefox.clone();
    one.windows[1].no_screencast = true;
    assert_eq!(veil_of(&one), Veil::Widgets(vec![window_widget(&one.windows[1].id)]));
    let mut both = one.clone();
    both.windows[0].no_screencast = true;
    assert_eq!(veil_of(&both), Veil::All);
    // An app with one window: marked, the whole card.
    let mut single = all[3].clone();
    assert_eq!(single.windows.len(), 1);
    single.windows[0].no_screencast = true;
    assert_eq!(veil_of(&single), Veil::All);
}

#[test]
fn menu_entries_with_and_without_actions() {
    let desk = fixtures::desk();
    let all = groups(&desk, &next_order(&[], &desk));
    let apps = apps();

    // Firefox: its two desktop actions, New window, Pin, a separator, the close entry, Force kill.
    let firefox = entry(&all[0], &apps).expect("Firefox's entry");
    let model = menu::model(&all[0], Some(firefox));
    assert_eq!(model.min_width, MENU_WIDTH);
    assert_eq!(
        labels(&model),
        [
            "New Window",
            "New Private Window",
            "New window",
            "Pin to panel",
            "--",
            "Fullscreen",
            "No screen cast",
            "Close all windows",
            "Force kill"
        ]
    );
    // An action without an icon shows the app's.
    assert_eq!(model.items[0].icon, Some(MenuIcon::Theme("firefox".into())));
    assert_eq!(
        intents(&all[0], Some(firefox), ACTIONS + 1),
        [Intent::Launch {
            app: AppId("firefox".into()),
            action: Some("new-private-window".into()),
        }]
    );
    assert_eq!(
        intents(&all[0], Some(firefox), NEW_WINDOW),
        [Intent::Launch {
            app: AppId("firefox".into()),
            action: None,
        }]
    );

    // An app with no entry: no actions, no New window, no separator.
    let mut stranger = all[3].clone();
    for window in &mut stranger.windows {
        window.app_id = "net.example.Unlisted".into();
    }
    assert!(entry(&stranger, &apps).is_none());
    let model = menu::model(&stranger, None);
    assert_eq!(labels(&model), ["Fullscreen", "No screen cast", "Close window", "Force kill"]);

    // The tick: off until every window of the app is marked, and it asks for the application
    // (`app`), once for each application id the group's windows have.
    let tick = |group: &TaskGroup| menu::model(group, None).item(NO_SCREENCAST).cloned().expect("the tick");
    assert_eq!(tick(&all[0]).kind, MenuKind::Check(false));
    let on = intents(&all[0], Some(firefox), NO_SCREENCAST);
    assert_eq!(
        on,
        [Intent::Action(Action::SetWindowNoScreencast {
            state: Toggle::On,
            id: Some(all[0].windows[0].id.clone()),
            app: true,
        })]
    );
    let mut some = all[0].clone();
    some.windows[0].no_screencast = true;
    assert_eq!(tick(&some).kind, MenuKind::Check(false), "one of two is not the app");
    assert!(matches!(
        intents(&some, Some(firefox), NO_SCREENCAST)[..],
        [Intent::Action(Action::SetWindowNoScreencast { state: Toggle::On, .. })]
    ));
    let mut every = some.clone();
    for window in &mut every.windows {
        window.no_screencast = true;
    }
    assert_eq!(tick(&every).kind, MenuKind::Check(true));
    assert!(matches!(
        intents(&every, Some(firefox), NO_SCREENCAST)[..],
        [Intent::Action(Action::SetWindowNoScreencast {
            state: Toggle::Off,
            app: true,
            ..
        })]
    ));
    assert!(intents(&stranger, None, NEW_WINDOW).is_empty());

    // The entry Skarn matched for the icon wins; else the StartupWMClass, ignoring case.
    let mut matched = stranger.clone();
    matched.windows[0].icon = WindowIcon {
        desktop_id: Some("org.kde.dolphin.desktop".into()),
        ..WindowIcon::default()
    };
    assert_eq!(
        entry(&matched, &apps).map(|app| app.id.0.as_str()),
        Some("org.kde.dolphin")
    );
    let mut classed = apps.clone();
    classed[0].startup_wm_class = Some("NET.EXAMPLE.UNLISTED".into());
    let expected = classed[0].id.clone();
    assert_eq!(entry(&stranger, &classed).map(|app| &app.id), Some(&expected));
    assert_eq!(
        IconRef::Name("code".into()),
        apps.iter().find(|app| app.id.0 == "code").unwrap().icon
    );
}

/// A window nothing gives an icon is shown by the mark of the protocol it speaks, so that its
/// cell is not empty; a pinned app that is not running is no window, and has its entry's icon
/// or none.
#[test]
fn a_window_without_an_icon_is_shown_by_its_protocol() {
    use crate::decor::icons::ProtocolIcon;

    let mut desk = fixtures::desk();
    let all = groups(&desk, &next_order(&[], &desk));
    // What the titlebar draws, and the mark behind it.
    let first = &all[0].windows[0];
    let titlebar = desk.icons[&first.id].clone();
    assert_eq!(titlebar.fallback, None, "a titlebar without an icon has none");
    let shown = all[0].icon(&desk);
    assert_eq!(shown.fallback, Some(ProtocolIcon::Wayland));
    assert_eq!(IconSource { fallback: None, ..shown.clone() }, titlebar);
    assert_eq!(window_icon(first, &desk), shown, "the preview shows the same");
    // An X11 window, and one the desk has no icon facts of.
    let mut x11 = window("w9", "", Some(9), "2", 10);
    x11.xwayland = true;
    assert_eq!(window_icon(&x11, &desk).fallback, Some(ProtocolIcon::X11));
    desk.icons.clear();
    assert_eq!(window_icon(first, &desk).fallback, Some(ProtocolIcon::Wayland));
    assert_eq!(window_icon(first, &desk).app_id, first.app_id);
    // Not a window.
    let pinned = with_pinned(Vec::new(), &apps()[..1]);
    assert!(pinned[0].windows.is_empty());
    assert_eq!(pinned[0].icon(&desk).fallback, None);
}

/// **Fullscreen** is about one window of the app: the active one, else the one focused last. It
/// is focused first (a fullscreen window without the focus stays behind the bar), and the row
/// says and does the opposite once that window is fullscreen.
#[test]
fn menu_fullscreen_takes_the_apps_current_window() {
    let desk = fixtures::desk();
    let all = groups(&desk, &next_order(&[], &desk));
    let label = |group: &TaskGroup| {
        menu::model(group, None)
            .item(FULLSCREEN)
            .map(|item| item.label.clone())
            .expect("the fullscreen entry")
    };
    let focus = |id: &str| {
        Intent::Action(Action::FocusWindow {
            id: Some(id.into()),
            app_id: None,
            title: None,
            raise: true,
            warp_pointer: false,
        })
    };
    let fullscreen = |id: &str, state: Toggle| {
        Intent::Action(Action::FullscreenWindow {
            state,
            id: Some(id.into()),
            output: None,
        })
    };
    // The focused app: its active window, not the first of its cell.
    let active = all.iter().find(|group| group.active(&desk).is_some()).expect("a focused app");
    let current = active.current().expect("its window").id.clone();
    assert_eq!(Some(&current), desk.active_window.as_ref());
    assert_eq!(label(active), "Fullscreen");
    assert_eq!(
        intents(active, None, FULLSCREEN),
        [focus(&current), fullscreen(&current, Toggle::On)]
    );
    // An app without the focus: the window of it that had the focus last.
    let mut other = all
        .iter()
        .find(|group| group.active(&desk).is_none() && group.windows.len() > 1)
        .expect("an app with two windows and no focus")
        .clone();
    let (first, second) = (other.windows[0].id.clone(), other.windows[1].id.clone());
    other.windows[0].focus_seq = 3;
    other.windows[1].focus_seq = 7;
    assert_eq!(intents(&other, None, FULLSCREEN), [focus(&second), fullscreen(&second, Toggle::On)]);
    other.windows[0].focus_seq = 9;
    assert_eq!(intents(&other, None, FULLSCREEN), [focus(&first), fullscreen(&first, Toggle::On)]);
    // Fullscreen already: the row leaves it, and takes no focus for that. The app's other
    // window being fullscreen changes nothing.
    other.windows[1].fullscreen = true;
    assert_eq!(label(&other), "Fullscreen");
    other.windows[0].fullscreen = true;
    assert_eq!(label(&other), "Leave fullscreen");
    assert_eq!(intents(&other, None, FULLSCREEN), [fullscreen(&first, Toggle::Off)]);
    // A pinned app that is not running has no such row.
    let absent = TaskGroup {
        key: "pin:absent".into(),
        windows: Vec::new(),
        pinned: None,
    };
    assert!(menu::model(&absent, None).item(FULLSCREEN).is_none());
    assert!(intents(&absent, None, FULLSCREEN).is_empty());
}

#[test]
fn menu_close_label_plural() {
    let desk = fixtures::desk();
    let all = groups(&desk, &next_order(&[], &desk));
    let close_label = |group: &TaskGroup| {
        menu::model(group, None)
            .item(CLOSE)
            .map(|item| item.label.clone())
            .expect("a close entry")
    };
    assert_eq!(close_label(&all[0]), "Close all windows");
    assert_eq!(close_label(&all[3]), "Close window");
    // Close all windows closes every window of the app.
    assert_eq!(intents(&all[0], None, CLOSE), [close("w1"), close("w2")]);
}

#[test]
fn force_kill_disabled_without_pid() {
    let desk = fixtures::desk();
    let mut code = groups(&desk, &next_order(&[], &desk)).remove(3);
    let kill = menu::model(&code, None).item(FORCE_KILL).cloned().expect("Force kill");
    assert!(kill.enabled && kill.danger);
    assert_eq!(
        intents(&code, None, FORCE_KILL),
        [Intent::Action(Action::KillWindow {
            id: Some("w5".into()),
            signal: Signal::Kill,
        })]
    );
    code.windows[0].pid = None;
    let kill = menu::model(&code, None).item(FORCE_KILL).cloned().expect("Force kill");
    assert!(!kill.enabled && kill.danger);
    assert!(intents(&code, None, FORCE_KILL).is_empty());
}

/// The fixture's bar laid out at `width` × 46 with `desk`: the frame, and the component as the
/// bar left it.
fn draw_bar(world: &World, width: i32) -> (Frame, PanelUi) {
    let mut ui = PanelUi::default();
    for component in &mut ui.components {
        component.config_changed(world);
    }
    let theme = world.theme.kit();
    let state = WidgetState::default();
    let mut anim = AnimState::default();
    let mut cache = MeasureCache::new();
    let mut measure = TextMeasure::estimating(&mut cache);
    let mut frame = Frame::new((width, 46).into());
    let cx = world.cx(fixtures::OUTPUT, None);
    let mut paint = BarPaint {
        frame: &mut frame,
        kit: &theme,
        state: &state,
        anim: &mut anim,
        now: Duration::ZERO,
        vertical: false,
    };
    bar::draw(&ui.components, &cx, (width, 46).into(), &mut measure, &mut paint);
    (frame, ui)
}

/// The fills of `widget`'s part `part`.
fn fills(frame: &Frame, widget: WidgetId, part: u8) -> Vec<(Rect, Rgba)> {
    frame
        .prims
        .iter()
        .filter_map(|prim| match prim {
            Prim::Fill { key, rect, color, .. } if *key == (widget, part) => Some((*rect, *color)),
            _ => None,
        })
        .collect()
}

#[test]
fn the_indicator_shows_focus_windows_and_urgency() {
    let world = world();
    let theme = &world.theme;
    let (frame, _) = draw_bar(&world, 1280);
    let cell = |key: &str| {
        frame
            .hits
            .iter()
            .find(|hit| hit.id == task_widget(key))
            .expect("a cell")
            .rect
    };

    // Konsole is focused: a 14 × 2 accent bar and one dot for its second window, 2 px above the
    // screen's edge, centred in the 40 × 46 cell.
    let konsole = cell("org.kde.konsole");
    assert_eq!((konsole.size.w, konsole.size.h), (TASK_WIDTH, 46));
    let [(bar, colour)] = fills(&frame, task_widget("org.kde.konsole"), PART_INDICATOR)[..] else {
        panic!("one indicator");
    };
    assert_eq!((bar.size.w, bar.size.h, bar.loc.y), (14, 2, 46 - 2 - 2));
    assert_eq!(colour, theme.accent);
    let [(dot, _)] = fills(&frame, task_widget("org.kde.konsole"), PART_EXTRA)[..] else {
        panic!("one further window");
    };
    assert_eq!((dot.size.w, dot.loc.x), (2, bar.loc.x + 14 + 2));
    let middle = konsole.loc.x + konsole.size.w / 2;
    assert!(((bar.loc.x + dot.loc.x + 2) / 2 - middle).abs() <= 1, "centred");

    // Firefox: a 4 × 2 dot in the secondary colour. Code wants attention: the danger colour.
    let [(dot, colour)] = fills(&frame, task_widget("firefox"), PART_INDICATOR)[..] else {
        panic!("one indicator");
    };
    assert_eq!((dot.size.w, colour), (4, theme.subtext));
    let [(_, colour)] = fills(&frame, task_widget("code"), PART_INDICATOR)[..] else {
        panic!("one indicator");
    };
    assert_eq!(colour, theme.negative);

    // Only Dolphin, all minimised, has its icon veiled; every task shows its icon.
    assert!(!fills(&frame, task_widget("org.kde.dolphin"), PART_VEIL).is_empty());
    assert!(fills(&frame, task_widget("firefox"), PART_VEIL).is_empty());
    let icons = frame
        .prims
        .iter()
        .filter(|prim| matches!(prim, Prim::Icon { rect, .. } if rect.size.w == TASK_ICON))
        .count();
    assert_eq!(icons, 4);
}

#[test]
fn the_overflow_holds_the_rest_and_menus_open_above_their_cells() {
    // Sixty apps on a 1280 px bar: the cells that fit, then the `…` cell.
    let mut world = world();
    world.desk.windows = (0..60)
        .map(|n| {
            window(
                &format!("w{}", n + 1),
                &format!("app.n{n}"),
                Some(100 + n),
                "1",
                n as i32,
            )
        })
        .collect();
    world.desk.active_window = None;
    let (frame, mut ui) = draw_bar(&world, 1280);
    let index = ui
        .components
        .iter()
        .position(|component| component.slot() == Slot::Tasks)
        .unwrap();
    let cx = world.cx(fixtures::OUTPUT, None);
    let shown = frame
        .hits
        .iter()
        .filter(|hit| (0..60).any(|n| hit.id == task_widget(&format!("app.n{n}"))))
        .count();
    assert!(shown > 0 && shown < 60, "{shown} shown");
    let overflow = frame
        .hits
        .iter()
        .find(|hit| hit.id == OVERFLOW)
        .expect("the … cell")
        .rect;

    // A click on it asks for its popup, which holds the rest in the bar's order.
    let tasks = &mut ui.components[index];
    assert_eq!(
        tasks.activate(&cx, OVERFLOW, click(MouseButton::Left)),
        [Intent::TogglePopup {
            id: PopupId::TaskOverflow,
            output: fixtures::OUTPUT.into()
        }]
    );
    assert_eq!(tasks.button_of(&PopupId::TaskOverflow), Some(OVERFLOW));
    let mut popup = tasks.popup(&PopupId::TaskOverflow, &cx).expect("the overflow popup");
    let anchors = popup.anchors(&cx);
    assert_eq!(anchors[0].key, "task-overflow-popup");
    assert_eq!(anchors.len() - 1, 60 - shown);
    assert_eq!(anchors[1].key, format!("task:app.n{shown}"));
    // Three to a row.
    assert_eq!(
        overflow_size(7, 46),
        Size::from((4 + 3 * 40 + 2 * 2 + 4, 4 + 3 * 46 + 2 * 2 + 4))
    );
    assert_eq!(overflow_size(2, 46).w, 4 + 2 * 40 + 2 + 4);

    // In it, a left click focuses and closes it; a right click replaces it with the menu,
    // above the `…` cell on the output (the bar is the bottom 46 px of 720).
    let hidden = format!("app.n{shown}");
    let id = format!("w{}", shown + 1);
    assert_eq!(
        popup.activate(&cx, task_widget(&hidden), click(MouseButton::Left)),
        [focus(&id), Intent::ClosePopup]
    );
    let intents = popup.activate(&cx, task_widget(&hidden), click(MouseButton::Right));
    let [Intent::ClosePopup, Intent::Menu {
        owner, anchor, output, ..
    }] = &intents[..]
    else {
        panic!("{intents:?}");
    };
    assert_eq!(*owner, PopupId::TaskMenu(hidden.clone()));
    assert_eq!(output, fixtures::OUTPUT);
    assert_eq!(*anchor, rect(overflow.loc.x + 8, 720 - 8 - 46, 40, 46));

    // A right click on a cell of the bar: its menu above that cell.
    let first = task_widget("app.n0");
    let intents = ui.components[index].activate(&cx, first, click(MouseButton::Right));
    let [Intent::ClosePopup, Intent::Menu { anchor, model, .. }] = &intents[..] else {
        panic!("{intents:?}");
    };
    let cell = frame.hits.iter().find(|hit| hit.id == first).unwrap().rect;
    assert_eq!(*anchor, rect(cell.loc.x + 8, 720 - 8 - 46, 40, 46));
    assert_eq!(model.item(CLOSE).map(|item| item.label.as_str()), Some("Close window"));
    // Its outcome: the item chosen, for the group it was opened for.
    let chosen = ui.components[index].menu_outcome(
        &PopupId::TaskMenu("app.n0".into()),
        MenuOutcome::Activated(vec![CLOSE]),
        &cx,
    );
    assert_eq!(chosen, [close("w1")]);
    assert!(ui.components[index]
        .menu_outcome(&PopupId::TaskMenu("app.n0".into()), MenuOutcome::Closed, &cx)
        .is_empty());
}

// ---- the whole compositor -----------------------------------------------------------------

/// The tasks' anchors on the bar.
fn task_anchors(h: &mut PanelHarness) -> Vec<(String, bool)> {
    h.anchors()
        .into_iter()
        .filter(|(_, anchor)| anchor.key.starts_with("task:"))
        .map(|(_, anchor)| (anchor.key, anchor.state.selected))
        .collect()
}

#[test]
fn a_task_click_focuses_and_cycles_its_windows() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the opened apps");
    assert!(task_anchors(&mut h).is_empty(), "no window, no task");

    // Two windows of one client without an app id: one task, by the client's pid.
    let mut app = h.connect();
    let _a = app.window(&mut h, 300, 200);
    let _b = app.window(&mut h, 300, 200);
    // The toplevel list is synced by the capture pass (the backend's turn runs it).
    h.state.capture_refresh();
    h.turn();
    let key = format!("task:pid-{}", std::process::id());
    assert_eq!(task_anchors(&mut h), [(key.clone(), true)]);
    let group = {
        let ui = &h.state.panel.ui;
        groups(&ui.world.desk, &[]).remove(0)
    };
    assert_eq!(group.windows.len(), 2);
    let active = h
        .state
        .panel
        .ui
        .world
        .desk
        .active_window
        .clone()
        .expect("an active window");
    let other = group
        .windows
        .iter()
        .find(|window| window.id != active)
        .map(|window| window.id.clone())
        .unwrap();

    // The app is focused: a click goes to its other window, and the next one back.
    h.state.panel.ui.applied.clear();
    h.click(&key);
    assert_eq!(h.state.panel.ui.applied, [focus(&other)]);
    h.turn();
    assert_eq!(
        h.state.panel.ui.world.desk.active_window.as_deref(),
        Some(other.as_str())
    );
    h.state.panel.ui.applied.clear();
    h.click(&key);
    assert_eq!(h.state.panel.ui.applied, [focus(&active)]);

    // A middle click closes the active window.
    h.turn();
    h.state.panel.ui.applied.clear();
    let point = h.anchor_point(&key);
    h.click_at(point, MouseButton::Middle);
    assert_eq!(h.state.panel.ui.applied, [close(&active)]);
}

#[test]
fn the_task_menu_opens_above_its_cell_and_closes_all_windows() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the task menu");
    let mut app = h.connect();
    let _a = app.window(&mut h, 300, 200);
    let _b = app.window(&mut h, 300, 200);
    // The toplevel list is synced by the capture pass (the backend's turn runs it).
    h.state.capture_refresh();
    h.turn();
    let key = format!("task:pid-{}", std::process::id());
    let (_, cell) = h.anchor(&key);

    // A right click: the menu, above the cell, 5 px over the bar.
    h.state.panel.ui.applied.clear();
    let point = h.anchor_point(&key);
    h.click_at(point, MouseButton::Right);
    assert!(h.state.panel.host.is_open(Band::Popup, None));
    let root = {
        let menus = &h.state.panel.ui.menus;
        assert_eq!(menus.len(), 1);
        let model = menus[0].stack.model();
        assert_eq!(
            model.item(CLOSE).map(|item| item.label.as_str()),
            Some("Close all windows")
        );
        // No app id, no entry: no New window.
        assert!(model.item(NEW_WINDOW).is_none());
        menus[0].stack.root().expect("the menu's root")
    };
    assert_eq!(
        h.state.panel.ui.surfaces.get(&root),
        Some(&UiSurface::Menu),
        "the panel fills it"
    );
    h.anchors();
    let menu = h.state.panel.host.rect(root).expect("the menu is placed");
    assert_eq!(menu.loc.y + menu.size.h, cell.rect.loc.y - 5);
    assert!(menu.size.w >= MENU_WIDTH);

    // Close all windows: both windows are asked to close, and the menu is gone.
    let row = h
        .state
        .panel
        .host
        .widget_rect(root, row_id(CLOSE))
        .expect("the close row is drawn");
    let at = (
        f64::from(row.loc.x + row.size.w / 2),
        f64::from(row.loc.y + row.size.h / 2),
    );
    h.state.panel.ui.applied.clear();
    h.click_at(at, MouseButton::Left);
    let closed: Vec<&Intent> = h
        .state
        .panel
        .ui
        .applied
        .iter()
        .filter(|intent| matches!(intent, Intent::Action(Action::CloseWindow { .. })))
        .collect();
    assert_eq!(closed.len(), 2, "{:?}", h.state.panel.ui.applied);
    assert!(h.state.panel.ui.menus.is_empty());
}

#[test]
fn a_pinned_app_has_a_cell_that_starts_it_and_its_menu_unpins_it() {
    use skarn_panel_proto::panel::{Domain, Object, Prefs, Req};
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("a pinned app");
    let kate = crate::panel::core::model::tests_support::app("org.example.kate", "Kate");
    h.helper.snapshot(Domain::Apps, [Object::App(kate)]);
    h.helper.snapshot(
        Domain::Prefs,
        [Object::Prefs(Prefs {
            dnd: false,
            wallpaper: None,
            launcher_size: None,
            pinned: vec![AppId("org.example.kate".into())],
        })],
    );
    h.helper.done();
    h.turn_until("the pinned app", |state| {
        state.panel.core.model.prefs().is_some_and(|prefs| !prefs.pinned.is_empty())
    });
    h.turn();
    let key = "task:pin:org.example.kate";
    // Not running: a click starts it.
    h.state.panel.ui.applied.clear();
    h.click(key);
    assert!(
        h.state.panel.ui.applied.contains(&Intent::Launch {
            app: AppId("org.example.kate".into()),
            action: None,
        }),
        "{:?}",
        h.state.panel.ui.applied
    );
    // Its menu unpins it: the helper is told, and the cell goes at once.
    let point = h.anchor_point(key);
    h.click_at(point, MouseButton::Right);
    let root = h.state.panel.ui.menus[0].stack.root().expect("the menu's root");
    h.anchors();
    let row = h.state.panel.host.widget_rect(root, row_id(PIN)).expect("the unpin row");
    h.state.panel.ui.applied.clear();
    h.click_at(
        (f64::from(row.loc.x + row.size.w / 2), f64::from(row.loc.y + row.size.h / 2)),
        MouseButton::Left,
    );
    assert!(
        h.state.panel.ui.applied.iter().any(|intent| matches!(
            intent,
            Intent::Helper { body: Req::SetPinned { apps }, .. } if apps.is_empty()
        )),
        "{:?}",
        h.state.panel.ui.applied
    );
    h.turn();
    assert!(h.anchors().iter().all(|(_, anchor)| anchor.key != key), "the cell is gone");
}

#[test]
fn a_pinned_cell_is_dragged_to_another_place() {
    use skarn_panel_proto::panel::{Domain, Object, Prefs, Req};
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("dragging a pinned app");
    let app = |id: &str, name: &str| Object::App(crate::panel::core::model::tests_support::app(id, name));
    h.helper.snapshot(Domain::Apps, [app("org.example.kate", "Kate"), app("org.example.files", "Files")]);
    h.helper.snapshot(
        Domain::Prefs,
        [Object::Prefs(Prefs {
            pinned: vec![AppId("org.example.kate".into()), AppId("org.example.files".into())],
            ..Prefs::default()
        })],
    );
    h.helper.done();
    h.turn_until("the pinned apps", |state| {
        state.panel.core.model.prefs().is_some_and(|prefs| prefs.pinned.len() == 2)
    });
    h.turn();
    let (kate, files) = ("task:pin:org.example.kate", "task:pin:org.example.files");
    let x_of = |h: &mut PanelHarness, key: &str| h.anchor_point(key).x;
    assert!(x_of(&mut h, kate) < x_of(&mut h, files));

    // Kate's cell, dragged past Files': the bar reorders, and the order is kept on release.
    let from = h.anchor_point(kate);
    let to = h.anchor_point(files);
    h.move_to(from);
    h.button(MouseButton::Left, true);
    h.move_to((from.x + 3.0, from.y));
    h.move_to((to.x + 4.0, to.y));
    h.turn();
    assert!(x_of(&mut h, files) < x_of(&mut h, kate), "the cells swapped while dragging");
    h.state.panel.ui.applied.clear();
    h.button(MouseButton::Left, false);
    assert!(
        h.state.panel.ui.applied.iter().any(|intent| matches!(
            intent,
            Intent::Helper { body: Req::SetPinned { apps }, .. }
                if *apps == [AppId("org.example.files".into()), AppId("org.example.kate".into())]
        )),
        "{:?}",
        h.state.panel.ui.applied
    );
    assert!(
        !h.state.panel.ui.applied.iter().any(|intent| matches!(intent, Intent::Launch { .. })),
        "a drag is no click"
    );
}
