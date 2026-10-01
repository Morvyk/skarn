//! The tray's tests: its pure rules, then the whole compositor with a fake helper (TEST.4's
//! `PanelHarness`): clicks, menus as the helper answers them, tooltips, a helper that went away.

use std::time::Duration;

use skarn_panel_proto::panel::{
    ActivateKind, Answer, Domain, Event, Failure, MenuEventKind, Object, Req, Service, ServiceState, ToHelper, WatchSet,
};

use super::*;
use crate::{
    input::seat_tests::Watchdog,
    panel::{
        fixtures::{self, TRAY_CHAT, TRAY_NETWORK, TRAY_UPDATES},
        host::Anchor,
        testkit::{FakeHelper, PanelHarness},
    },
    ui::kit::{widgets::menu::PENDING_LABEL, TOOLTIP_DELAY},
};

fn cells() -> Vec<Cell> {
    fixtures::tray_items().iter().map(Cell::from).collect()
}

#[test]
fn left_click_on_menu_only_item_opens_menu() {
    let [network, updates, chat] = <[Cell; 3]>::try_from(cells()).unwrap();
    assert_eq!(click(&network, MouseButton::Left), Click::Menu);
    assert_eq!(click(&chat, MouseButton::Left), Click::Activate(ActivateKind::Primary));
    assert_eq!(click(&chat, MouseButton::Right), Click::Menu);
    assert_eq!(
        click(&chat, MouseButton::Middle),
        Click::Activate(ActivateKind::Secondary)
    );
    // No menu: a right click asks the program for its own.
    assert_eq!(
        click(&updates, MouseButton::Right),
        Click::Activate(ActivateKind::ContextMenu)
    );
    // `ItemIsMenu` without a menu to show is activated.
    let bare = Cell {
        has_menu: false,
        ..network
    };
    assert_eq!(click(&bare, MouseButton::Left), Click::Activate(ActivateKind::Primary));
}

#[test]
fn the_wheel_scrolls_by_notches_up_and_left_positive() {
    assert_eq!(scroll(0.0, 15.0, Some(120)), Some((-120, false)));
    assert_eq!(scroll(0.0, -30.0, Some(-240)), Some((240, false)));
    assert_eq!(scroll(15.0, 0.0, None), Some((-120, true)));
    assert_eq!(scroll(0.0, 0.0, None), None);
}

#[test]
fn a_tooltip_reads_the_items_tooltip_else_its_title() {
    let [network, updates, _] = <[Cell; 3]>::try_from(cells()).unwrap();
    assert_eq!(network.tooltip_text(), "Wi-Fi\nConnected to Home\n72 %");
    assert_eq!(updates.tooltip_text(), "Updates");
}

#[test]
fn only_the_trays_events_are_taken() {
    assert!(takes(&PanelEvent::MenuGone { item: TRAY_NETWORK }));
    assert!(takes(&PanelEvent::Reply {
        target: ReplyTarget::Menu {
            item: TRAY_NETWORK,
            popup: 1
        },
        result: Err(Failure::Timeout),
    }));
    assert!(!takes(&PanelEvent::LockRequested));
    assert!(!takes(&PanelEvent::Reply {
        target: ReplyTarget::None,
        result: Ok(Answer::Ok),
    }));
}

#[test]
fn stale_items_inert() {
    let mut tray = Tray::default();
    let world = World::new(Default::default(), Default::default());
    let mut model = fixtures::model();
    assert!(tray.model_changed(&model, &world));
    assert!(!tray.model_changed(&model, &world), "nothing new");
    model.mark_stale();
    assert!(tray.model_changed(&model, &world), "dimmed");
    let cx = world.cx("OUT", None);
    let click = PanelActivation::Click {
        button: MouseButton::Left,
        double: false,
    };
    assert!(tray.activate(&cx, widget(TRAY_CHAT), click).is_empty());
    assert!(tray.activate(&cx, widget(TRAY_NETWORK), click).is_empty());
    let anchors = tray.bar_anchors(&cx);
    assert!(anchors.iter().all(|anchor| anchor.state.stale && anchor.state.disabled));
}

/*
 * The whole compositor
 */

/// The fixture's tray, published and applied; the anchors laid out.
fn with_tray(h: &mut PanelHarness) {
    h.helper
        .snapshot(Domain::Tray, fixtures::tray_items().into_iter().map(Object::TrayItem));
    h.helper.done();
    h.turn_until("the tray", |state| state.panel.core.model.tray_items().count() == 3);
    h.turn();
}

/// The anchors whose keys start with `prefix`.
fn anchors(h: &mut PanelHarness, prefix: &str) -> Vec<Anchor> {
    h.anchors()
        .into_iter()
        .map(|(_, anchor)| anchor)
        .filter(|anchor| anchor.key.starts_with(prefix))
        .collect()
}

/// The next request, skipping `Watch`es and the like.
fn request(h: &mut PanelHarness) -> (skarn_panel_proto::panel::ReqId, Req) {
    h.helper_request()
}

fn click_with(h: &mut PanelHarness, key: &str, button: MouseButton) {
    let point = h.anchor_point(key);
    h.click_at(point, button);
}

/// Opens the network applet's menu with a click and answers it with the fixture's tree.
fn open_network_menu(h: &mut PanelHarness) {
    h.click("tray:1");
    let (req, body) = request(h);
    assert!(matches!(body, Req::MenuOpen { item: TRAY_NETWORK, .. }), "{body:?}");
    h.helper.reply(req, Ok(Answer::Menu(fixtures::tray_menu())));
    h.turn_until("the menu's tree", |state| {
        state
            .panel
            .ui
            .menus
            .first()
            .is_some_and(|menu| menu.stack.model().items.len() == 6)
    });
}

#[test]
fn cascading_side_flip() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("a tray submenu at the output's edge");
    with_tray(&mut h);
    open_network_menu(&mut h);
    // The tray is at the bar's right end: Wi-Fi cascades to the left of the menu, overlapping it,
    // its first row level with the row it opens from.
    let wifi = h.anchor("menu:item:2").1.rect;
    h.click("menu:item:2");
    let _ = request(&mut h);
    let levels: Vec<Anchor> = anchors(&mut h, "menu")
        .into_iter()
        .filter(|anchor| anchor.key == "menu")
        .collect();
    let [root, sub] = [levels[0].rect, levels[1].rect];
    assert!(
        sub.loc.x < root.loc.x && sub.loc.x + sub.size.w > root.loc.x,
        "{root:?} {sub:?}"
    );
    assert_eq!(h.anchor("menu:item:21").1.rect.loc.y, wifi.loc.y);
    // → from the keyboard opens More Networks the same way; ← closes it again.
    h.key("Down");
    h.key("Down");
    h.key("Down");
    h.key("Right");
    let (_, body) = request(&mut h);
    assert!(
        matches!(
            body,
            Req::MenuEvent {
                node: 24,
                event: MenuEventKind::Opened,
                ..
            }
        ),
        "{body:?}"
    );
    assert!(h.anchor("menu:item:241").1.label.as_deref() == Some("Guest"));
    h.key("Left");
    assert!(anchors(&mut h, "menu:item:241").is_empty());
}

#[test]
fn cells_follow_registration_order_and_clicks_activate_with_a_token() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the tray's clicks");
    with_tray(&mut h);
    let keys: Vec<String> = h.anchors().into_iter().map(|(_, anchor)| anchor.key).collect();
    let at = |key: &str| keys.iter().position(|candidate| candidate == key).unwrap();
    assert!(at("tray:1") < at("tray:2") && at("tray:2") < at("tray:3") && at("tray:3") < at("clock"));
    let (_, updates) = h.anchor("tray:2");
    assert_eq!((updates.rect.size.w, updates.rect.size.h), (TRAY_WIDTH, 46));
    assert_eq!(updates.label.as_deref(), Some("Updates"));

    // A left click on an item without a menu: `Activate` where the pointer is, with a token.
    h.click("tray:2");
    let (_, body) = request(&mut h);
    let Req::TrayActivate {
        item,
        generation,
        kind,
        x,
        y,
        token,
    } = body
    else {
        panic!("{body:?}");
    };
    assert_eq!((item, generation, kind), (TRAY_UPDATES, 1, ActivateKind::Primary));
    assert!(updates.rect.contains((x, y)), "({x}, {y}) in {:?}", updates.rect);
    assert!(!token.is_empty());

    // Middle: the secondary activation; right, without a menu: the program's own menu.
    click_with(&mut h, "tray:3", MouseButton::Middle);
    let (_, body) = request(&mut h);
    assert!(
        matches!(
            body,
            Req::TrayActivate {
                item: TRAY_CHAT,
                kind: ActivateKind::Secondary,
                ..
            }
        ),
        "{body:?}"
    );
    click_with(&mut h, "tray:2", MouseButton::Right);
    let (_, body) = request(&mut h);
    assert!(
        matches!(
            body,
            Req::TrayActivate {
                item: TRAY_UPDATES,
                kind: ActivateKind::ContextMenu,
                ..
            }
        ),
        "{body:?}"
    );
}

#[test]
fn a_menu_opens_pending_cascades_and_a_chosen_row_is_clicked() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("a tray menu");
    with_tray(&mut h);

    // The network applet is only a menu: a left click opens it at once, waiting for its tree.
    h.click("tray:1");
    let (req, body) = request(&mut h);
    assert_eq!(
        body,
        Req::MenuOpen {
            item: TRAY_NETWORK,
            generation: 1
        }
    );
    let rows = anchors(&mut h, "menu:item:");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label.as_deref(), Some(PENDING_LABEL));
    assert!(rows[0].state.disabled);
    let (_, cell) = h.anchor("tray:1");
    assert!(cell.state.open);

    // The answer: the rows, above the cell.
    h.helper.reply(req, Ok(Answer::Menu(fixtures::tray_menu())));
    h.turn_until("the menu's tree", |state| {
        state
            .panel
            .ui
            .menus
            .first()
            .is_some_and(|menu| menu.stack.model().items.len() == 6)
    });
    let labels: Vec<String> = anchors(&mut h, "menu:item:")
        .into_iter()
        .filter_map(|anchor| anchor.label)
        .collect();
    assert_eq!(
        labels,
        ["Enable Networking", "Wi-Fi", "Connection Information", "VPN", "Quit"]
    );
    let (_, menu) = h.anchor("menu");
    let (_, cell) = h.anchor("tray:1");
    assert!(menu.rect.loc.y + menu.rect.size.h <= cell.rect.loc.y, "above the bar");
    assert!(h.anchor("menu:item:1").1.state.selected, "the check mark");

    // Wi-Fi opens beside it: the program hears of it. The tray is at the bar's right end, so
    // the submenu cascades to the left.
    h.click("menu:item:2");
    let (_, body) = request(&mut h);
    assert!(
        matches!(
            body,
            Req::MenuEvent {
                item: TRAY_NETWORK,
                node: 2,
                event: MenuEventKind::Opened,
                token: None,
                ..
            }
        ),
        "{body:?}"
    );
    let levels: Vec<Anchor> = anchors(&mut h, "menu")
        .into_iter()
        .filter(|a| a.key == "menu")
        .collect();
    assert_eq!(levels.len(), 2);
    let (root, sub) = (levels[0].rect, levels[1].rect);
    assert!(sub.loc.x < root.loc.x, "flipped left: {root:?} {sub:?}");

    // The helper sends the whole tree again: the submenu stays open.
    h.helper.event(Event::MenuChanged {
        item: TRAY_NETWORK,
        generation: 1,
        tree: fixtures::tray_menu(),
    });
    h.helper.done();
    h.turn();
    h.turn();
    assert_eq!(h.anchor("menu:item:21").1.label.as_deref(), Some("Home"));
    assert!(h.anchor("menu:item:2").1.state.open);

    // A row chosen: clicked with a token, then the menu closes and the helper hears it.
    h.click("menu:item:22");
    let (_, body) = request(&mut h);
    let Req::MenuEvent { node, event, token, .. } = body else {
        panic!("{body:?}");
    };
    assert_eq!((node, event), (22, MenuEventKind::Clicked));
    assert!(token.is_some_and(|token| !token.is_empty()));
    let (_, body) = request(&mut h);
    assert_eq!(body, Req::MenuClosed { item: TRAY_NETWORK });
    assert!(anchors(&mut h, "menu").is_empty());
    assert!(!h.anchor("tray:1").1.state.open);
}

#[test]
fn a_silent_program_says_no_response_and_a_new_registration_closes_the_menu() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("a tray menu without an answer");
    with_tray(&mut h);
    click_with(&mut h, "tray:3", MouseButton::Right);
    let (_, body) = request(&mut h);
    assert!(matches!(body, Req::MenuOpen { item: TRAY_CHAT, .. }), "{body:?}");
    h.advance(Duration::from_secs(2));
    h.turn();
    let rows = anchors(&mut h, "menu:item:");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label.as_deref(), Some(crate::panel::strings::TRAY_NO_RESPONSE));
    // Escape closes it; the helper hears it.
    h.key("Escape");
    let (_, body) = request(&mut h);
    assert_eq!(body, Req::MenuClosed { item: TRAY_CHAT });
    assert!(anchors(&mut h, "menu").is_empty());

    // Open again, answered; then the program registers again: its menu goes.
    click_with(&mut h, "tray:3", MouseButton::Right);
    let (req, _) = request(&mut h);
    h.helper.reply(req, Ok(Answer::Menu(fixtures::tray_menu())));
    h.turn_until("the menu's tree", |state| {
        state
            .panel
            .ui
            .menus
            .first()
            .is_some_and(|menu| menu.stack.model().items.len() == 6)
    });
    let mut chat = fixtures::tray_items().remove(2);
    chat.generation = 2;
    h.helper.upsert(Object::TrayItem(chat));
    h.helper.done();
    let (_, body) = request(&mut h);
    assert_eq!(body, Req::MenuClosed { item: TRAY_CHAT });
    assert!(anchors(&mut h, "menu").is_empty());
    assert!(h.state.panel.ui.menus.is_empty());
}

#[test]
fn tooltips_are_watched_while_hovered_and_a_crash_dims_the_tray() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the tray's tooltips and a crash");
    with_tray(&mut h);
    let point = h.anchor_point("tray:1");
    h.move_to(point);
    let watch = loop {
        if let ToHelper::Watch(watch) = h.helper_next() {
            break watch;
        }
    };
    assert_eq!(watch, WatchSet::TRAY_TOOLTIPS);
    // The helper sends the tooltips while watched.
    h.helper
        .snapshot(Domain::Tray, fixtures::tray_items().into_iter().map(Object::TrayItem));
    h.helper.done();
    h.turn();
    h.advance(TOOLTIP_DELAY);
    assert_eq!(
        h.anchor("tooltip").1.label.as_deref(),
        Some("Wi-Fi\nConnected to Home\n72 %")
    );
    // Off the tray: no longer watched.
    let launcher = h.anchor_point("launcher");
    h.move_to(launcher);
    let watch = loop {
        if let ToHelper::Watch(watch) = h.helper_next() {
            break watch;
        }
    };
    assert_eq!(watch, WatchSet::empty());

    // An open menu, then the helper crashes: the menu closes, the cells stay dimmed and inert.
    h.click("tray:1");
    let _ = request(&mut h);
    assert!(!anchors(&mut h, "menu").is_empty());
    let helper = std::mem::replace(&mut h.helper, FakeHelper::pair().0);
    helper.close();
    h.turn_until("the link's end", |state| !state.panel.core.connected());
    h.turn();
    assert!(anchors(&mut h, "menu").is_empty());
    let cells = anchors(&mut h, "tray:");
    assert_eq!(cells.len(), 3);
    assert!(cells.iter().all(|cell| cell.state.stale));
    let bar = h.state.panel.host.bar(crate::panel::testkit::OUT).unwrap();
    let frame = h.state.panel.host.frame(bar).unwrap();
    assert!(
        !frame.hits.iter().any(|hit| hit.id == widget(TRAY_NETWORK)),
        "no input reaches a stale cell"
    );
    h.click("tray:1");
    assert!(anchors(&mut h, "menu").is_empty());
}

#[test]
fn another_watcher_leaves_no_cell_of_its_own() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("another tray watcher");
    assert!(anchors(&mut h, "tray:").is_empty(), "no items, no tray");
    h.helper.status(
        Service::TrayWatcher,
        ServiceState::Taken {
            owner_pid: Some(99),
            owner: Some("plasmashell".into()),
        },
    );
    h.helper.done();
    h.turn_until("the taken watcher", |state| {
        state.panel.ui.handled_elsewhere(Service::TrayWatcher).is_some()
    });
    // The helper hosts the other watcher: with nothing registered there is nothing to draw, and
    // no alert cell either.
    assert!(anchors(&mut h, "tray:").is_empty(), "an empty tray takes no room");
    let bar = h.state.panel.host.bar(crate::panel::testkit::OUT).unwrap();
    let frame = h.state.panel.host.frame(bar).unwrap();
    assert!(
        !frame.hits.iter().any(|hit| hit.id == widget_id("bar/tray/elsewhere")),
        "no inert cell"
    );
}
