//! The launcher's tests (03 §6.2): its rules on the shared state and the popup, from the
//! fixture's catalogue, then the whole compositor with a fake helper (the seat harness).

use skarn_panel_proto::panel::{
    Answer, App, AppAction, AppId, CalcEngine, CalcKind, CalcResult, Domain, Failure, Favourites, IconRef, Launch,
    Object, Req, Service, ServiceState,
};
use smithay::input::keyboard::{Keycode, Keysym, ModifiersState};

use super::*;
use crate::{
    input::seat_tests::Watchdog,
    panel::{
        config::PanelConfig,
        fixtures,
        host::Band,
        host::ShellId,
        testkit::{PanelHarness, OUT},
    },
    state::KeyboardFocusTarget,
    ui::key_text,
};

/// The fixture's catalogue, the card just opened.
fn loaded() -> State {
    let mut state = State::default();
    state.catalogue(&fixtures::model());
    state.reset();
    state
}

/// `text` typed into the query at once (a paste), the calculator there to ask when `calc`.
fn typed(state: &mut State, text: &str, calc: bool) -> Vec<Intent> {
    state.query.insert_str(text);
    state.edited(calc)
}

/// The id of the app the grid shows at `index`.
fn shown(state: &State, index: usize) -> &str {
    &state.apps[state.results[index]].id.0
}

/// The calculator's answer `copy`, shown as `= copy`.
fn answer(copy: &str) -> CalcResult {
    CalcResult {
        display: format!("= {copy}"),
        copy: copy.into(),
        kind: CalcKind::Math,
        engine: CalcEngine::Qalc,
    }
}

/// The question asked for `generation`.
fn question(generation: u64, query: &str) -> Intent {
    Intent::Helper {
        body: Req::Calc {
            generation,
            query: query.into(),
        },
        target: ReplyTarget::Calc { generation },
    }
}

fn launch(app: &str) -> [Intent; 2] {
    [
        Intent::Launch {
            app: AppId(app.into()),
            action: None,
        },
        Intent::ClosePopup,
    ]
}

/// A world with the fixture's desk and the helper's calculator ready.
fn world() -> World {
    let mut world = World::new(PanelTheme::default(), PanelConfig::default());
    world.desk = fixtures::desk();
    world.services.insert(Service::Calc, ServiceState::Ready);
    world
}

/// The key `keysym` with Ctrl and Shift as given.
fn key(keysym: Keysym, ctrl: bool, shift: bool) -> UiKey {
    UiKey {
        keycode: Keycode::new(38),
        modified: keysym,
        raw_latin: Some(keysym),
        mods: ModifiersState {
            ctrl,
            shift,
            ..ModifiersState::default()
        },
        text: if ctrl { None } else { key_text(keysym) },
    }
}

/// The launcher's component with the fixture's model, and its card opened.
fn opened(world: &World) -> (Launcher, Box<dyn PanelPopup>) {
    let mut launcher = Launcher::default();
    launcher.model_changed(&fixtures::model(), world);
    let cx = world.cx(fixtures::OUTPUT, None);
    let popup = launcher.popup(&PopupId::Launcher, &cx).expect("the launcher's card");
    (launcher, popup)
}

#[test]
fn the_card_opens_on_the_favourites_with_nothing_selected() {
    let state = loaded();
    assert_eq!(state.pane, Pane::Favourites);
    // In the order they were added; the one not installed is kept but not shown.
    let favourites: Vec<&str> = (0..state.results.len()).map(|n| shown(&state, n)).collect();
    assert_eq!(favourites, ["org.kde.dolphin", "firefox"]);
    assert_eq!(state.favourites.len(), 3);
    assert_eq!((state.sel, state.strip()), (None, Vec::new()));
    assert_eq!(state.empty_text(), None);
    // Every category of the fixture has a row: Favourites, All Apps and the twelve.
    let panes = state.panes();
    assert_eq!(panes.len(), 14);
    assert_eq!(
        &panes[..3],
        [Pane::Favourites, Pane::All, Pane::Category(Category::AudioVideo)]
    );
    assert_eq!(panes.last(), Some(&Pane::Category(Category::Other)));
    // Forty apps, by name.
    assert_eq!(state.apps.len(), 40);
    assert!(state
        .apps
        .windows(2)
        .all(|pair| search::fold(&pair[0].name) <= search::fold(&pair[1].name)));
}

#[test]
fn initial_selection_rules() {
    let mut state = loaded();
    // An app matches: the first app while the answer is not in; the question goes out.
    assert_eq!(typed(&mut state, "fire", true), [question(1, "fire")]);
    assert_eq!(state.sel, Some(Sel::Cell(0)));
    assert_eq!(shown(&state, 0), "firefox");
    assert_eq!(state.strip(), [Sel::Web]);
    // Not a calculation: the first app stays.
    assert!(state.answered(1, None));
    assert_eq!((state.sel, &state.calc), (Some(Sel::Cell(0)), &Calc::Nothing));

    // Nothing matches: the web row.
    state.query.clear();
    assert_eq!(typed(&mut state, "zzqx", true), [question(2, "zzqx")]);
    assert_eq!(state.sel, Some(Sel::Web));
    assert_eq!(state.empty_text(), Some(strings::LAUNCHER_NO_MATCH));

    // An answer: it is the selection once it comes, above the web row.
    state.query.clear();
    state.answered(2, None);
    typed(&mut state, "1 + 5", true);
    assert_eq!(state.sel, Some(Sel::Web));
    state.answered(3, Some(answer("6")));
    assert_eq!(state.strip(), [Sel::Calc, Sel::Web]);
    assert_eq!(state.sel, Some(Sel::Calc));
    assert_eq!(state.answer(), Some(("= 6", "6")));

    // A selection the user moved stays when the answer comes.
    state.query.clear();
    typed(&mut state, "k", true);
    let area = area(state.results.len(), rect(0, 0, 640, 500), 0);
    assert!(state.walk(NavKey::Arrow(Direction::Right), &area));
    assert_eq!(state.sel, Some(Sel::Cell(1)));
    state.answered(4, Some(answer("k")));
    assert_eq!(state.sel, Some(Sel::Cell(1)));

    // Without a calculator nothing is asked and the first app is picked at once.
    state.query.clear();
    assert!(typed(&mut state, "dol", false).is_empty());
    assert_eq!(state.calc, Calc::Idle);
    assert_eq!(state.pick(), launch("org.kde.dolphin"));
    // No query: nothing selected, the pane shows.
    state.query.clear();
    state.edited(true);
    assert_eq!((state.sel, state.searching()), (None, false));
}

#[test]
fn enter_before_answer_takes_answer() {
    let mut state = loaded();
    typed(&mut state, "1 + 5", true);
    // Enter waits for the answer, then copies it and closes.
    assert!(state.pick().is_empty());
    assert!(state.accept);
    assert!(state.answered(1, Some(answer("6"))));
    assert_eq!(
        std::mem::take(&mut state.outbox),
        [Intent::CopyText("6".into()), Intent::ClosePopup]
    );

    // No answer (not a calculation, or the deadline): the first app.
    state.query.clear();
    typed(&mut state, "dol", true);
    assert!(state.pick().is_empty());
    state.answered(2, None);
    assert_eq!(std::mem::take(&mut state.outbox), launch("org.kde.dolphin"));

    // Nothing matches and no answer: the web row.
    state.query.clear();
    typed(&mut state, "wayland protocols", true);
    assert!(state.pick().is_empty());
    state.answered(3, None);
    assert_eq!(
        std::mem::take(&mut state.outbox),
        [Intent::WebSearch("wayland protocols".into()), Intent::ClosePopup]
    );

    // A selection the user chose is taken at once, answer or not.
    state.query.clear();
    typed(&mut state, "fire", true);
    let area = area(state.results.len(), rect(0, 0, 640, 500), 0);
    state.walk(NavKey::Arrow(Direction::Up), &area);
    assert_eq!(state.sel, Some(Sel::Web));
    assert_eq!(state.pick(), [Intent::WebSearch("fire".into()), Intent::ClosePopup]);
}

#[test]
fn stale_calc_seq_dropped() {
    let mut state = loaded();
    assert_eq!(typed(&mut state, "1", true), [question(1, "1")]);
    // Edits while the first question is out wait for it: one question at a time.
    assert!(typed(&mut state, "+", true).is_empty());
    assert!(typed(&mut state, "2", true).is_empty());
    assert_eq!(state.calc, Calc::Waiting { generation: 3 });
    // The first answer is an older query's: dropped, and the newest query is asked.
    assert!(!state.answered(1, Some(answer("1"))));
    assert_eq!(state.answer(), None);
    assert_eq!(std::mem::take(&mut state.outbox), [question(3, "1+2")]);
    // An answer to a question never current changes nothing.
    assert!(!state.answered(2, Some(answer("oops"))));
    assert_eq!(state.calc, Calc::Waiting { generation: 3 });
    assert!(state.answered(3, Some(answer("3"))));
    assert_eq!(state.answer(), Some(("= 3", "3")));
    assert!(state.outbox.is_empty());
    // A failure (the deadline, the helper gone) is no answer.
    typed(&mut state, "*", true);
    assert!(state.answered(4, None));
    assert_eq!(state.calc, Calc::Nothing);
}

#[test]
fn ctrl_tab_cycles_panes() {
    let world = world();
    let cx = world.cx(fixtures::OUTPUT, None);
    let (launcher, mut popup) = opened(&world);
    let pane = || launcher.state().pane;
    assert_eq!(pane(), Pane::Favourites);
    assert_eq!(popup.key(&cx, &key(Keysym::Tab, true, false)), (true, Vec::new()));
    assert_eq!(pane(), Pane::All);
    popup.key(&cx, &key(Keysym::Tab, true, false));
    assert_eq!(pane(), Pane::Category(Category::AudioVideo));
    let audio: Vec<String> = (0..launcher.state().results.len())
        .map(|n| shown(&launcher.state(), n).to_owned())
        .collect();
    assert_eq!(audio, ["org.kde.elisa", "org.kde.kdenlive", "vlc", "pavucontrol"]);
    // Back twice, and once more round to the last.
    popup.key(&cx, &key(Keysym::ISO_Left_Tab, true, true));
    popup.key(&cx, &key(Keysym::ISO_Left_Tab, true, true));
    assert_eq!(pane(), Pane::Favourites);
    popup.key(&cx, &key(Keysym::ISO_Left_Tab, true, true));
    assert_eq!(pane(), Pane::Category(Category::Other));
    // A pane shown drops the query.
    popup.paste(&cx, "kate".into());
    assert!(launcher.state().searching());
    popup.key(&cx, &key(Keysym::Tab, true, false));
    assert!(!launcher.state().searching());
    assert_eq!(pane(), Pane::Favourites);
}

#[test]
fn favourites_empty_state() {
    let mut state = State::default();
    // Nothing from the helper yet, then the helper gone before it said anything.
    state.reset();
    assert_eq!(state.empty_text(), Some(strings::LAUNCHER_LOADING));
    state.stale = true;
    assert_eq!(state.empty_text(), Some(strings::LAUNCHER_UNAVAILABLE));

    // A catalogue without favourites.
    let mut model = fixtures::model();
    model
        .stage(crate::panel::core::model::Staged::Snapshot(Domain::Favourites))
        .unwrap();
    model.apply_done().unwrap();
    let mut state = State::default();
    state.catalogue(&model);
    state.reset();
    assert!(state.results.is_empty());
    assert_eq!(state.empty_text(), Some(strings::LAUNCHER_FAVOURITES_EMPTY));
    // Added from the menu: shown at once, and asked of the helper.
    let dolphin = AppId("org.kde.dolphin".into());
    assert_eq!(
        state.menu_chose(&dolphin, MENU_FAVOURITE),
        [Intent::Helper {
            body: Req::SetFavourite {
                app: dolphin.clone(),
                favourite: true
            },
            target: ReplyTarget::None,
        }]
    );
    assert_eq!(state.results.len(), 1);
    assert_eq!(state.empty_text(), None);
}

#[test]
fn the_menu_offers_the_actions_and_the_favourite() {
    let mut state = loaded();
    let firefox = state.index_of(&AppId("firefox".into())).unwrap();
    let model = state.menu_model(firefox);
    let labels: Vec<&str> = model.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "New Window",
            "New Private Window",
            "",
            strings::LAUNCHER_REMOVE_FAVOURITE
        ]
    );
    let kate = state.index_of(&AppId("org.kde.kate".into())).unwrap();
    let labels: Vec<String> = state
        .menu_model(kate)
        .items
        .into_iter()
        .map(|item| item.label)
        .collect();
    assert_eq!(labels, [strings::LAUNCHER_ADD_FAVOURITE]);
    // An action launches and closes; the favourite leaves the list at once.
    let id = AppId("firefox".into());
    assert_eq!(
        state.menu_chose(&id, MENU_ACTIONS + 1),
        [
            Intent::Launch {
                app: id.clone(),
                action: Some("new-private-window".into())
            },
            Intent::ClosePopup
        ]
    );
    state.menu_chose(&id, MENU_FAVOURITE);
    assert_eq!(state.results.len(), 1);
    assert_eq!(shown(&state, 0), "org.kde.dolphin");
}

#[test]
fn the_keys_walk_the_strip_and_the_grid() {
    let mut state = loaded();
    state.show(Pane::All);
    // Five to a row of 640, four rows in 500.
    let area = |state: &State| area(state.results.len(), rect(0, 0, 640, 500), state.scroll);
    let walk = |state: &mut State, key| {
        let area = area(state);
        state.walk(key, &area)
    };
    // Nothing selected: Down selects the first cell; the rows go by five.
    assert!(walk(&mut state, NavKey::Arrow(Direction::Down)));
    assert_eq!(state.sel, Some(Sel::Cell(0)));
    walk(&mut state, NavKey::Arrow(Direction::Down));
    assert_eq!(state.sel, Some(Sel::Cell(5)));
    // End: the last of forty, scrolled into view (eight rows of 120, 500 shown).
    walk(&mut state, NavKey::Last);
    assert_eq!((state.sel, state.scroll), (Some(Sel::Cell(39)), 8 * 120 - 500));
    walk(&mut state, NavKey::First);
    assert_eq!((state.sel, state.scroll), (Some(Sel::Cell(0)), 0));
    // Up from the top row goes nowhere without a strip.
    assert!(!walk(&mut state, NavKey::Arrow(Direction::Up)));

    // While searching, Up from the top row reaches the strip, and Down comes back.
    typed(&mut state, "k", true);
    state.answered(1, Some(answer("k")));
    assert_eq!(state.sel, Some(Sel::Calc));
    walk(&mut state, NavKey::Arrow(Direction::Down));
    assert_eq!(state.sel, Some(Sel::Web));
    walk(&mut state, NavKey::Arrow(Direction::Down));
    assert_eq!(state.sel, Some(Sel::Cell(0)));
    walk(&mut state, NavKey::Arrow(Direction::Up));
    assert_eq!(state.sel, Some(Sel::Web));
    walk(&mut state, NavKey::Arrow(Direction::Up));
    assert_eq!(state.sel, Some(Sel::Calc));
    assert!(!walk(&mut state, NavKey::Arrow(Direction::Up)));
}

#[test]
fn a_click_picks_a_row_or_an_app_and_a_pane_shows() {
    let world = world();
    let cx = world.cx(fixtures::OUTPUT, None);
    let (launcher, mut popup) = opened(&world);
    let left = PanelActivation::Click {
        button: MouseButton::Left,
        double: false,
    };
    // A pane's row shows it.
    popup.activate(&cx, Pane::All.widget(), left);
    assert_eq!(launcher.state().pane, Pane::All);
    // The web row searches for the query, and the card closes.
    popup.paste(&cx, "wayland".into());
    assert_eq!(
        popup.activate(&cx, WEB_ROW, left),
        [Intent::WebSearch("wayland".into()), Intent::ClosePopup]
    );
    // An app's cell launches it.
    assert_eq!(popup.key(&cx, &key(Keysym::Escape, false, false)), (true, Vec::new()));
    let kate = app_widget(&AppId("org.kde.kate".into()));
    assert_eq!(popup.activate(&cx, kate, left), launch("org.kde.kate"));
    // The wheel scrolls the grid, within its content.
    let wheel = PanelActivation::Wheel {
        dx: 0.0,
        dy: 0.0,
        v120: Some(120 * 50),
    };
    popup.activate(&cx, GRID, wheel);
    let geometry = Geometry::of(CARD.into(), 0);
    assert_eq!(launcher.state().scroll, 8 * CELL.1 - geometry.grid.size.h);
}

#[test]
fn escape_clears_the_query_then_is_the_panels() {
    let world = world();
    let cx = world.cx(fixtures::OUTPUT, None);
    let (launcher, mut popup) = opened(&world);
    // Typing edits the field; the first key asks the calculator.
    let (used, intents) = popup.key(&cx, &key(Keysym::d, false, false));
    assert!(used);
    assert_eq!(intents, [question(1, "d")]);
    popup.key(&cx, &key(Keysym::o, false, false));
    assert_eq!(launcher.state().query.text(), "do");
    // Escape clears it, then leaves it to the panel, which closes the card.
    assert_eq!(popup.key(&cx, &key(Keysym::Escape, false, false)), (true, Vec::new()));
    assert!(!launcher.state().searching());
    assert!(!popup.key(&cx, &key(Keysym::Escape, false, false)).0);
    // A paste asks through `take_intents` (the first question is still out: nothing yet).
    assert!(popup.paste(&cx, "12\nsecond line".into()));
    assert_eq!(launcher.state().query.text(), "12");
    assert!(popup.take_intents().is_empty());
}

/*
 * The whole compositor
 */

/// An app of the harness's catalogue: it launches `true`, and has one action.
fn harness_app(id: &str, name: &str) -> App {
    let run = Launch::Exec {
        argv: vec!["true".into()],
        cwd: None,
        terminal: false,
    };
    App {
        launch: run.clone(),
        actions: vec![AppAction {
            id: "second".into(),
            name: "Second Window".into(),
            icon: IconRef::None,
            launch: run,
        }],
        ..crate::panel::core::model::tests_support::app(id, name)
    }
}

/// The helper sends a small catalogue with Kate a favourite, and the launcher has it.
fn catalogue(h: &mut PanelHarness) {
    let apps = [
        ("org.example.dolphin", "Dolphin"),
        ("org.example.files", "Files"),
        ("org.example.kate", "Kate"),
    ];
    h.helper
        .snapshot(Domain::Apps, apps.map(|(id, name)| Object::App(harness_app(id, name))));
    h.helper.snapshot(
        Domain::Favourites,
        [Object::Favourites(Favourites {
            ids: vec![AppId("org.example.kate".into())],
        })],
    );
    h.helper.done();
    h.turn_until("the launcher's catalogue", |state| {
        state.panel.core.model.apps().count() == 3
    });
}

/// The open popup's surface.
fn card(h: &PanelHarness) -> ShellId {
    h.state
        .panel
        .ui
        .popup
        .as_ref()
        .map(|open| open.id)
        .expect("the launcher is open")
}

#[test]
fn the_launcher_opens_above_its_button_and_launches_what_is_typed() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the launcher");
    catalogue(&mut h);
    h.click("launcher");
    h.turn();
    let id = card(&h);
    // Kickoff: its left edge on its button's (so it keeps its corner as it is resized), 5 px
    // above the floating bar and its 8 px gap (U4, PN-9).
    let rect = h.state.panel.host.rect(id).unwrap();
    let button = h.anchor("launcher").1.rect;
    assert_eq!((rect.loc.x, rect.loc.y + rect.size.h), (button.loc.x, 720 - 8 - 46 - 5));
    assert_eq!((rect.size.w, rect.size.h), CARD);
    assert!(h.anchor("launcher").1.state.open, "its button shows it open");
    // The field has the keyboard; the favourite shows.
    assert!(h.anchor("launcher:search").1.state.focused);
    assert!(matches!(h.state.keyboard_focus(), Some(KeyboardFocusTarget::Shell(focus)) if focus.id == id));
    assert!(h.anchor("launcher:pane:favourites").1.state.selected);
    h.anchor("launcher:app:org.example.kate.desktop");

    // Typing reaches the field and asks the calculator once.
    h.key("d");
    let (first, body) = h.helper_request();
    assert_eq!(
        body,
        Req::Calc {
            generation: 1,
            query: "d".into()
        }
    );
    h.key("o");
    h.key("l");
    assert_eq!(h.anchor("launcher:search").1.label.as_deref(), Some("dol"));
    let (_, dolphin) = h.anchor("launcher:app:org.example.dolphin.desktop");
    assert!(dolphin.state.selected);
    h.anchor("launcher:web");
    // Enter before the answer waits for it.
    h.state.panel.ui.applied.clear();
    h.key("Return");
    assert!(h.state.panel.ui.applied.is_empty());
    // The answer to "d" is dropped; "dol" is asked, and its no-answer launches Dolphin.
    h.helper.reply(first, Ok(Answer::Calc(Some(answer("13")))));
    h.helper.done();
    let (second, body) = h.helper_request();
    assert_eq!(
        body,
        Req::Calc {
            generation: 3,
            query: "dol".into()
        }
    );
    h.helper.reply(second, Err(Failure::Timeout));
    h.helper.done();
    h.turn_until("the launch", |state| state.panel.ui.popup.is_none());
    let [ask, launched @ ..] = &h.state.panel.ui.applied[..] else {
        panic!("{:?}", h.state.panel.ui.applied);
    };
    assert_eq!(*ask, question(3, "dol"));
    assert_eq!(launched, launch("org.example.dolphin"));
    assert!(!h.state.panel.host.is_open(Band::Popup, None));
}

#[test]
fn a_calculation_is_copied_and_the_web_row_searches() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the launcher's strip");
    catalogue(&mut h);
    h.key("Super_L");
    assert!(h.state.panel.ui.popup.is_some());
    h.key("6");
    let (req, _) = h.helper_request();
    h.helper.reply(req, Ok(Answer::Calc(Some(answer("6")))));
    h.helper.done();
    h.turn_until("the answer", |state| {
        state.panel.ui.popup.as_ref().is_some_and(|open| {
            open.popup
                .anchors(&state.panel.ui.world.cx(OUT, None))
                .iter()
                .any(|anchor| anchor.key == "launcher:result")
        })
    });
    let (_, result) = h.anchor("launcher:result");
    assert_eq!((result.label.as_deref(), result.state.selected), (Some("6"), true));
    h.state.panel.ui.applied.clear();
    h.key("Return");
    assert_eq!(
        h.state.panel.ui.applied,
        [Intent::CopyText("6".into()), Intent::ClosePopup]
    );
    assert!(h.state.panel.ui.popup.is_none());

    // Again: the web row offers the query (a click on it is the unit test's: it would start
    // the opener).
    h.key("Super_L");
    h.key("q");
    let (_, web) = h.anchor("launcher:web");
    assert_eq!(web.label.as_deref(), Some("Search the web for “q”"));
    assert!(web.state.selected, "nothing matches: the web row is the selection");
}

#[test]
fn launcher_takes_and_returns_focus() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the launcher's focus");
    catalogue(&mut h);
    let mut app = h.connect();
    let _toplevel = app.window(&mut h, 300, 200);
    let window = h.state.space.elements().last().cloned().expect("the window is mapped");
    assert!(h.state.keyboard_focus().is_some_and(|focus| focus.same_window(&window)));

    h.key("Super_L");
    let id = card(&h);
    assert!(matches!(h.state.keyboard_focus(), Some(KeyboardFocusTarget::Shell(focus)) if focus.id == id));
    // Escape with a query clears it; again, it closes, and the window has the keyboard back.
    h.key("k");
    h.key("Escape");
    assert!(h.state.panel.ui.popup.is_some());
    assert_eq!(h.anchor("launcher:search").1.label.as_deref(), Some(""));
    h.key("Escape");
    assert!(h.state.panel.ui.popup.is_none());
    assert!(h.state.keyboard_focus().is_some_and(|focus| focus.same_window(&window)));
}

#[test]
fn outside_click_closes_and_is_consumed() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("a click outside the launcher");
    catalogue(&mut h);
    let mut app = h.connect();
    let _toplevel = app.window(&mut h, 300, 200);
    app.sync(&mut h);
    app.events();
    h.click("launcher");
    assert!(h.state.panel.ui.popup.is_some());
    // Somewhere the card does not cover: right of it, above the bar.
    let point = (1200.0, 300.0);
    assert!(!h.state.panel.host.rect(card(&h)).unwrap().to_f64().contains(point));
    h.click_at(point, MouseButton::Left);
    assert!(h.state.panel.ui.popup.is_none());
    app.sync(&mut h);
    let buttons: Vec<String> = app
        .events()
        .into_iter()
        .filter(|event| event.starts_with("pointer.button"))
        .collect();
    assert!(buttons.is_empty(), "the client saw {buttons:?}");
}

#[test]
fn the_menu_toggles_a_favourite_and_a_click_in_the_card_closes_it() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the launcher's menu");
    catalogue(&mut h);
    h.click("launcher");
    // All Apps, then a right click on Files: its menu opens above its cell.
    h.click("launcher:pane:all");
    let files = h.anchor("launcher:app:org.example.files.desktop").1.rect;
    let point = h.anchor_point("launcher:app:org.example.files.desktop");
    h.click_at(point, MouseButton::Right);
    assert_eq!(h.state.panel.ui.menus.len(), 1);
    let (_, menu) = h.anchor("menu");
    assert!(!menu.rect.overlaps(files), "{menu:?} beside {files:?}");
    // A click in the card closes the menu and does nothing else.
    h.state.panel.ui.applied.clear();
    h.click("launcher:pane:favourites");
    assert!(h.state.panel.ui.menus.is_empty());
    assert!(h.state.panel.ui.popup.is_some());
    assert!(
        h.anchor("launcher:pane:all").1.state.selected,
        "the pane did not change"
    );
    assert_eq!(
        h.state.panel.ui.applied,
        [Intent::CloseMenu {
            owner: PopupId::Launcher
        }]
    );

    // Again, and "Add to Favourites": asked of the helper, and shown at once.
    h.click_at(point, MouseButton::Right);
    h.state.panel.ui.applied.clear();
    h.click(&format!("menu:item:{MENU_FAVOURITE}"));
    let (_, body) = h.helper_request();
    assert_eq!(
        body,
        Req::SetFavourite {
            app: AppId("org.example.files".into()),
            favourite: true
        }
    );
    h.click("launcher:pane:favourites");
    h.anchor("launcher:app:org.example.files.desktop");
}

#[test]
fn the_card_is_resized_from_its_corner_within_its_bounds_and_kept() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the launcher's resize");
    catalogue(&mut h);
    h.click("launcher");
    h.turn();
    let id = card(&h);
    let before = h.state.panel.host.rect(id).unwrap();
    assert_eq!((before.size.w, before.size.h), CARD);
    let corner = |rect: crate::ui::kit::Rect| (rect.loc.x, rect.loc.y + rect.size.h);

    // The top-right corner, 100 px right and 10 px up: the card grows, its bottom-left corner
    // stays where it was.
    let grab = (f64::from(before.loc.x + before.size.w - 8), f64::from(before.loc.y + 8));
    h.move_to(grab);
    h.button(MouseButton::Left, true);
    h.move_to((grab.0 + 100.0, grab.1 - 10.0));
    // The move is heard this turn; the anchors lay the card out again.
    h.turn();
    h.anchors();
    let grown = h.state.panel.host.rect(id).unwrap();
    assert_eq!((grown.size.w, grown.size.h), (CARD.0 + 100, CARD.1 + 10));
    assert_eq!(corner(grown), corner(before));
    // On release the size is kept, by the helper.
    h.state.panel.ui.applied.clear();
    h.button(MouseButton::Left, false);
    assert!(
        h.state.panel.ui.applied.iter().any(|intent| matches!(
            intent,
            Intent::Helper {
                body: Req::SetLauncherSize { width, height },
                ..
            } if (*width, *height) == ((CARD.0 + 100) as u32, (CARD.1 + 10) as u32)
        )),
        "{:?}",
        h.state.panel.ui.applied
    );

    // Dragged far down and left, it stops at the size everything fits in.
    let grab = (f64::from(grown.loc.x + grown.size.w - 8), f64::from(grown.loc.y + 8));
    h.move_to(grab);
    h.button(MouseButton::Left, true);
    h.move_to((grab.0 - 2000.0, grab.1 + 2000.0));
    h.turn();
    h.button(MouseButton::Left, false);
    h.anchors();
    let small = h.state.panel.host.rect(id).unwrap();
    assert_eq!((small.size.w, small.size.h), MIN_CARD);
    assert_eq!(corner(small), corner(before));
    // Every row of the pane still shows whole at that size (an anchor is cut to its card).
    let panes: Vec<_> = h
        .anchors()
        .into_iter()
        .map(|(_, anchor)| anchor)
        .filter(|anchor| anchor.key.starts_with("launcher:pane:"))
        .collect();
    assert!(panes.len() > 2, "{panes:?}");
    for anchor in &panes {
        assert_eq!(anchor.rect.size.h, PANE_ROW, "{} shows {:?} of {small:?}", anchor.key, anchor.rect);
    }
}

/// On every edge the card is resized by the two handles away from its button, step by step,
/// and the corner at its button stays where it was: its bottom-left above a bar along the
/// bottom, its top-left under one along the top or beside one along the left, its top-right
/// beside one along the right.
#[test]
fn the_card_is_resized_away_from_its_button_on_every_edge() {
    use crate::panel::{
        config::PanelPosition,
        testkit::{Options, TestOutput, OUT},
    };

    for position in PanelPosition::ALL {
        let config = crate::config::parse(&format!("[panel]\nposition = \"{}\"\n", position.as_str())).unwrap();
        let Some(mut h) = PanelHarness::with(Options {
            outputs: vec![TestOutput::new(OUT, (1920, 1080), 1.0)],
            config,
            ..Options::default()
        }) else {
            return;
        };
        let _watchdog = Watchdog::new("the launcher's resize on every edge");
        catalogue(&mut h);
        h.click("launcher");
        h.turn();
        let id = card(&h);
        let before = h.state.panel.host.rect(id).unwrap();
        // Which way it grows: to the right unless the bar is along the right, down unless it is
        // along the bottom.
        let (right, down) = (position != PanelPosition::Right, position != PanelPosition::Bottom);
        let (sx, sy) = (if right { 1 } else { -1 }, if down { 1 } else { -1 });
        // The corner at the button, which must not move, and the opposite one, which is dragged.
        let fixed = |r: crate::ui::kit::Rect| {
            (
                if right { r.loc.x } else { r.loc.x + r.size.w },
                if down { r.loc.y } else { r.loc.y + r.size.h },
            )
        };
        let grab = (
            f64::from(if right { before.loc.x + before.size.w - 8 } else { before.loc.x + 8 }),
            f64::from(if down { before.loc.y + before.size.h - 8 } else { before.loc.y + 8 }),
        );
        h.move_to(grab);
        h.button(MouseButton::Left, true);
        for step in 1..=10 {
            h.move_to((grab.0 + f64::from(sx * step * 10), grab.1 + f64::from(sy * step)));
            h.anchors();
            let now = h.state.panel.host.rect(id).unwrap();
            assert_eq!(
                (now.size.w, now.size.h),
                (before.size.w + step * 10, before.size.h + step),
                "{position:?}: after step {step}"
            );
            assert_eq!(fixed(now), fixed(before), "{position:?}: the corner at the button stays");
        }
        // And back to where it started.
        h.move_to(grab);
        h.anchors();
        assert_eq!(h.state.panel.host.rect(id).unwrap(), before, "{position:?}");
        h.button(MouseButton::Left, false);
        // Shrunk as far as it goes, it still keeps that corner.
        h.move_to(grab);
        h.button(MouseButton::Left, true);
        h.move_to((grab.0 - f64::from(sx * 3000), grab.1 - f64::from(sy * 3000)));
        h.turn();
        h.button(MouseButton::Left, false);
        h.anchors();
        let small = h.state.panel.host.rect(id).unwrap();
        assert_eq!((small.size.w, small.size.h), MIN_CARD, "{position:?}");
        assert_eq!(fixed(small), fixed(before), "{position:?}");
    }
}

#[test]
fn the_card_follows_the_pointer_step_by_step() {
    let Some(mut h) = PanelHarness::new() else {
        return;
    };
    let _watchdog = Watchdog::new("the launcher's resize, step by step");
    catalogue(&mut h);
    h.click("launcher");
    h.turn();
    let id = card(&h);
    let before = h.state.panel.host.rect(id).unwrap();
    let grab = (f64::from(before.loc.x + before.size.w - 8), f64::from(before.loc.y + 8));
    h.move_to(grab);
    h.button(MouseButton::Left, true);
    // Ten steps of 10 px right and 1 px up, laid out after each, as frames come.
    for step in 1..=10 {
        h.move_to((grab.0 + f64::from(step * 10), grab.1 - f64::from(step)));
        h.anchors();
        let now = h.state.panel.host.rect(id).unwrap();
        assert_eq!(
            (now.size.w, now.size.h),
            (before.size.w + step * 10, before.size.h + step),
            "after step {step}"
        );
        assert_eq!(now.loc.x, before.loc.x, "the left edge stays");
        assert_eq!(now.loc.y + now.size.h, before.loc.y + before.size.h, "the bottom edge stays");
    }
    // And back to where it started.
    h.move_to(grab);
    h.anchors();
    let back = h.state.panel.host.rect(id).unwrap();
    assert_eq!(back.size, before.size);
    h.button(MouseButton::Left, false);
}
