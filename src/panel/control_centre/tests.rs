//! The control centre and the power grid in the whole compositor (03 §6.8): the panel harness
//! with its fake helper, real pointer input and the fake clock.

use std::time::Duration;

use skarn_ipc::action::{MediaCommand, PanelPopupName};
use skarn_panel_proto::panel::{
    Can, Domain, LoopStatus, MprisCmd, Object, PowerAction, PowerCaps, Req, Service, ServiceState, ToHelper, WatchSet,
};

use crate::{
    input::seat_tests::Watchdog,
    ipc::actions::{ActionContext, ActionStart},
    panel::{
        apply::PanelToggle,
        fixtures,
        host::MouseButton,
        testkit::{Options, PanelHarness, TestOutput, OUT},
    },
    ui::kit::time::Resolution,
};

/// A harness whose output is tall enough for the whole popup.
fn harness() -> Option<PanelHarness> {
    PanelHarness::with(Options {
        outputs: vec![TestOutput::new(OUT, (1280, 900), 1.0)],
        ..Options::default()
    })
}

/// The helper's fixture data, as it sends it.
fn feed(h: &mut PanelHarness, caps: Option<PowerCaps>) {
    let mono: Duration = h.state.clock.now().into();
    h.helper
        .snapshot(Domain::Weather, [Object::Weather(fixtures::weather())]);
    h.helper.snapshot(Domain::Stats, [Object::Stats(fixtures::stats())]);
    h.helper
        .snapshot(Domain::Players, fixtures::players(mono).into_iter().map(Object::Player));
    h.helper.snapshot(
        Domain::Power,
        [Object::PowerCaps(caps.unwrap_or_else(fixtures::power_caps))],
    );
    h.helper.done();
    h.turn_until("the fixture data", |state| {
        state.panel.core.model.players().count() == 2 && state.panel.core.model.power_caps().is_some()
    });
}

/// The next `Watch` the helper is sent.
fn next_watch(h: &mut PanelHarness) -> WatchSet {
    loop {
        if let ToHelper::Watch(watch) = h.helper_next() {
            return watch;
        }
    }
}

fn label(h: &mut PanelHarness, key: &str) -> Option<String> {
    h.anchor(key).1.label
}

/// Lets the compositor turn for a moment and fails when it asked logind for anything meanwhile
/// (a watch or another message is not that).
fn no_power_request(h: &mut PanelHarness) {
    for _ in 0..5 {
        h.turn();
        std::thread::sleep(Duration::from_millis(10));
        while let Some((message, _)) = h.helper.try_next() {
            assert!(
                !matches!(
                    message,
                    ToHelper::Request {
                        body: Req::Power { .. },
                        ..
                    }
                ),
                "logind was asked: {message:?}"
            );
        }
    }
}

/// The next `Mpris` request the helper is sent.
fn next_mpris(h: &mut PanelHarness) -> Req {
    loop {
        if let (_, body @ Req::Mpris { .. }) = h.helper_request() {
            return body;
        }
    }
}

#[test]
fn the_button_opens_the_popup_watched_and_the_cards_show_the_helpers_data() {
    let Some(mut h) = harness() else {
        return;
    };
    let _watchdog = Watchdog::new("the control centre");
    feed(&mut h, None);
    h.set_wall_clock(fixtures::UNIX_MS, 0);
    // Closed: nothing is watched, the clock is at the minute.
    assert_eq!(h.state.panel.clock.resolution(), Resolution::Minute);

    h.click("control-centre");
    let watched = next_watch(&mut h);
    assert!(watched.contains(WatchSet::STATS | WatchSet::WEATHER | WatchSet::PLAYER_POSITIONS));
    // The ring and the captions want the seconds while it is open.
    assert_eq!(h.state.panel.clock.resolution(), Resolution::Second);

    // The clock card.
    assert_eq!(label(&mut h, "control-centre:clock").as_deref(), Some("14:05"));
    assert_eq!(
        label(&mut h, "control-centre:date").as_deref(),
        Some("27th September 2026")
    );
    // The weather card.
    assert_eq!(
        label(&mut h, "control-centre:weather:temperature").as_deref(),
        Some("14°")
    );
    assert_eq!(
        label(&mut h, "control-centre:weather:place").as_deref(),
        Some("Stockholm")
    );
    assert_eq!(
        label(&mut h, "control-centre:weather").as_deref(),
        Some("14° Partly cloudy")
    );
    assert_eq!(
        label(&mut h, "control-centre:weather:hour:0").as_deref(),
        Some("15:00 14°")
    );
    // The media card: Spotify plays, so its tab is first and chosen.
    assert_eq!(label(&mut h, "control-centre:tab:0").as_deref(), Some("Spotify"));
    assert!(h.anchor("control-centre:tab:0").1.state.selected);
    assert_eq!(label(&mut h, "control-centre:tab:1").as_deref(), Some("Firefox"));
    assert_eq!(label(&mut h, "control-centre:title").as_deref(), Some("Aurora"));
    assert_eq!(
        label(&mut h, "control-centre:artist").as_deref(),
        Some("The Fixtures, Guest")
    );
    assert_eq!(label(&mut h, "control-centre:play-pause").as_deref(), Some("Pause"));
    assert!(h.anchor("control-centre:shuffle").1.state.selected);
    assert_eq!(label(&mut h, "control-centre:loop").as_deref(), Some("Loop playlist"));
    // The monitor.
    assert_eq!(label(&mut h, "control-centre:dial:cpu").as_deref(), Some("37%"));
    assert_eq!(label(&mut h, "control-centre:dial:ram").as_deref(), Some("39%"));
    assert_eq!(label(&mut h, "control-centre:dial:gpu").as_deref(), Some("72%"));
    assert_eq!(label(&mut h, "control-centre:dial:vram").as_deref(), Some("94%"));

    // Closed again by the button: the helper rests, and so does the clock.
    h.click("control-centre");
    let unwatched = next_watch(&mut h);
    assert!(!unwatched.intersects(WatchSet::STATS | WatchSet::WEATHER | WatchSet::PLAYER_POSITIONS));
    assert_eq!(h.state.panel.clock.resolution(), Resolution::Minute);
    assert!(h.state.panel.ui.popup.is_none());
}

/// The batteries' card is there while the helper lists a device and gone when it lists none,
/// the popup is taller by it, and a row says the device's name and percentage. All of it live,
/// with the popup open.
#[test]
fn the_batteries_are_listed_while_there_are_any_and_the_popup_grows_with_them() {
    use skarn_panel_proto::panel::{Batteries, Battery, BatteryKind};

    use crate::panel::control_centre;

    let Some(mut h) = PanelHarness::with(Options {
        outputs: vec![TestOutput::new(OUT, (1280, 1100), 1.0)],
        ..Options::default()
    }) else {
        return;
    };
    let _watchdog = Watchdog::new("the batteries");
    feed(&mut h, None);
    h.click("control-centre");
    // The popup's own anchor (the button on the bar has the same key and is far shorter).
    let popup = |h: &mut PanelHarness| {
        let anchors = h.anchors().into_iter().filter(|(_, anchor)| anchor.key == "control-centre");
        anchors.map(|(_, anchor)| anchor.rect).max_by_key(|rect| rect.size.h).expect("the popup is open")
    };
    let height = |h: &mut PanelHarness| popup(h).size.h;
    let rows = |h: &mut PanelHarness| -> Vec<String> {
        let mut rows: Vec<(String, String)> = h
            .anchors()
            .into_iter()
            .filter(|(_, anchor)| anchor.key.starts_with("control-centre:battery:"))
            .map(|(_, anchor)| (anchor.key, anchor.label.unwrap_or_default()))
            .collect();
        rows.sort();
        rows.into_iter().map(|(_, label)| label).collect()
    };
    let list = |h: &mut PanelHarness, batteries: Option<Batteries>| {
        let count = batteries.as_ref().map(|batteries| batteries.devices.len());
        h.helper.snapshot(Domain::Batteries, batteries.map(Object::Batteries));
        h.helper.done();
        h.turn_until("the batteries", |state| {
            state.panel.core.model.domain(Domain::Batteries).synced
                && state.panel.core.model.batteries().map(|batteries| batteries.devices.len()) == count
        });
        h.turn();
    };

    // Nothing listed yet (and then an empty list): the popup as it always was.
    assert_eq!(height(&mut h), control_centre::HEIGHT);
    assert_eq!(rows(&mut h), Vec::<String>::new());
    list(&mut h, Some(Batteries::default()));
    assert_eq!(height(&mut h), control_centre::HEIGHT);

    // The fixture's five devices: a row each, and the popup taller by their card.
    list(&mut h, Some(fixtures::batteries()));
    assert_eq!(
        rows(&mut h),
        [
            "Battery 87% charging",
            "Keychron K2 90%",
            "Logitech G309 18%",
            "WH-1000XM5 8%",
            "Controller 64%",
        ]
    );
    assert_eq!(height(&mut h), control_centre::height(5));
    assert_eq!(control_centre::height(5), control_centre::HEIGHT + 10 + control_centre::batteries::height(5));
    // The rows are inside the popup, one under the other, as wide as its cards.
    let card = popup(&mut h);
    let row = |h: &mut PanelHarness, n: usize| h.anchor(&format!("control-centre:battery:{n}")).1.rect;
    let (first, last) = (row(&mut h, 0), row(&mut h, 4));
    assert!(first.loc.y > card.loc.y + control_centre::HEIGHT - 12, "{first:?} is under the monitor's card");
    assert_eq!(last.loc.y - first.loc.y, 4 * control_centre::batteries::ROW);
    assert!(last.loc.y + last.size.h <= card.loc.y + card.size.h, "{last:?} in {card:?}");
    assert!(first.loc.x >= card.loc.x && first.loc.x + first.size.w <= card.loc.x + card.size.w);

    // The mouse charges up and the others go: one row, a shorter popup.
    list(
        &mut h,
        Some(Batteries {
            devices: vec![Battery {
                name: "Logitech G309".into(),
                kind: BatteryKind::Mouse,
                percent: 19,
                charging: true,
            }],
        }),
    );
    assert_eq!(rows(&mut h), ["Logitech G309 19% charging"]);
    assert_eq!(height(&mut h), control_centre::height(1));

    // UPower goes (the domain is emptied): no card.
    list(&mut h, None);
    assert_eq!(rows(&mut h), Vec::<String>::new());
    assert_eq!(height(&mut h), control_centre::HEIGHT);
}

#[test]
fn the_transport_reaches_the_player_and_a_tab_picks_another() {
    let Some(mut h) = harness() else {
        return;
    };
    let _watchdog = Watchdog::new("the media card");
    feed(&mut h, None);
    h.click("control-centre");
    let mpris = |cmd| Req::Mpris {
        player: fixtures::SPOTIFY,
        generation: 1,
        cmd,
    };
    h.click("control-centre:play-pause");
    assert_eq!(next_mpris(&mut h), mpris(MprisCmd::PlayPause));
    h.click("control-centre:previous");
    assert_eq!(next_mpris(&mut h), mpris(MprisCmd::Previous));
    h.click("control-centre:next");
    assert_eq!(next_mpris(&mut h), mpris(MprisCmd::Next));
    // Shuffle is on, so the click turns it off; the loop goes from the playlist to the track.
    h.click("control-centre:shuffle");
    assert_eq!(next_mpris(&mut h), mpris(MprisCmd::SetShuffle(false)));
    h.click("control-centre:loop");
    assert_eq!(next_mpris(&mut h), mpris(MprisCmd::SetLoop(LoopStatus::Track)));

    // The Firefox tab: another title, another set of buttons; no shuffle or loop to press.
    h.click("control-centre:tab:1");
    assert_eq!(
        label(&mut h, "control-centre:title").as_deref(),
        Some("A video that is paused")
    );
    assert_eq!(label(&mut h, "control-centre:play-pause").as_deref(), Some("Play"));
    assert!(h.anchor("control-centre:tab:1").1.state.selected);
    let anchors = h.anchors();
    assert!(!anchors.iter().any(|(_, anchor)| anchor.key == "control-centre:shuffle"));
    assert!(
        h.anchor("control-centre:seek").1.state.disabled,
        "no length, no seeking"
    );
    h.click("control-centre:play-pause");
    assert_eq!(
        next_mpris(&mut h),
        Req::Mpris {
            player: fixtures::FIREFOX_PLAYER,
            generation: 1,
            cmd: MprisCmd::PlayPause,
        }
    );
}

#[test]
fn dragging_the_seek_slider_sets_the_position() {
    let Some(mut h) = harness() else {
        return;
    };
    let _watchdog = Watchdog::new("the seek slider");
    feed(&mut h, None);
    h.click("control-centre");
    let middle = h.anchor_point("control-centre:seek");
    h.move_to(middle);
    h.button(MouseButton::Left, true);
    h.move_to((middle.x + 40.0, middle.y));
    h.button(MouseButton::Left, false);
    // The last value lands: half the track, then 40 px further on a 225 px travel.
    let mut position = 0;
    for _ in 0..8 {
        if let (
            _,
            Req::MprisSetPosition {
                player,
                generation,
                track,
                position_us,
            },
        ) = h.helper_request()
        {
            assert_eq!(
                (player, generation, track.as_str()),
                (fixtures::SPOTIFY, 1, "/spotify/track/1")
            );
            position = position_us;
            if position > 150_000_000 {
                break;
            }
        }
    }
    assert!((150_000_000..175_000_000).contains(&position), "{position}");
}

#[test]
fn the_power_button_opens_the_grid_and_reboot_needs_two_presses_in_three_seconds() {
    let Some(mut h) = harness() else {
        return;
    };
    let _watchdog = Watchdog::new("the power grid");
    feed(&mut h, None);
    h.click("control-centre");
    h.click("control-centre:power");
    // The control centre closed, the grid is over the whole output.
    let anchors = h.anchors();
    assert!(!anchors.iter().any(|(_, anchor)| anchor.key == "control-centre:power"));
    let (_, grid) = h.anchor("power-grid");
    assert_eq!((grid.rect.size.w, grid.rect.size.h), (1280, 900));
    let tiles: Vec<String> = h
        .anchors()
        .into_iter()
        .filter(|(_, anchor)| anchor.key.starts_with("power:"))
        .map(|(_, anchor)| anchor.key)
        .collect();
    assert_eq!(
        tiles,
        [
            "power:lock",
            "power:log-out",
            "power:sleep",
            "power:hibernate",
            "power:reboot",
            "power:shut-down"
        ]
    );

    // One press arms: the tile shows it and the line under the grid says what comes next.
    h.click("power:reboot");
    assert!(h.anchor("power:reboot").1.state.open);
    assert_eq!(
        label(&mut h, "power-grid:armed").as_deref(),
        Some("Press again to reboot")
    );
    no_power_request(&mut h);
    // The second press in time asks logind, once, and closes the grid.
    h.click("power:reboot");
    let power = loop {
        if let (_, body @ Req::Power { .. }) = h.helper_request() {
            break body;
        }
    };
    assert_eq!(
        power,
        Req::Power {
            action: PowerAction::Reboot
        }
    );
    h.turn();
    assert!(h.state.panel.ui.popup.is_none());
}

#[test]
fn the_grid_follows_what_logind_allows() {
    let Some(mut h) = harness() else {
        return;
    };
    let _watchdog = Watchdog::new("the grid's capabilities");
    let caps = PowerCaps {
        suspend: Can::Yes,
        hibernate: Can::No,
        reboot: Can::Challenge,
        power_off: Can::Yes,
    };
    feed(&mut h, Some(caps));
    assert_eq!(
        h.state.panel_toggle_action(PanelPopupName::Power, OUT),
        PanelToggle::Toggled
    );
    let keys: Vec<String> = h
        .anchors()
        .into_iter()
        .filter(|(_, anchor)| anchor.key.starts_with("power:"))
        .map(|(_, anchor)| anchor.key)
        .collect();
    // No Hibernate tile; Reboot needs authentication, so it is disabled.
    assert_eq!(
        keys,
        [
            "power:lock",
            "power:log-out",
            "power:sleep",
            "power:reboot",
            "power:shut-down"
        ]
    );
    assert!(h.anchor("power:reboot").1.state.disabled);
    assert!(!h.anchor("power:shut-down").1.state.disabled);
    // Pressing the disabled tile does nothing at all.
    h.click("power:reboot");
    assert!(!h.anchor("power:reboot").1.state.open);
    no_power_request(&mut h);
    // The same action again closes it.
    assert_eq!(
        h.state.panel_toggle_action(PanelPopupName::Power, OUT),
        PanelToggle::Toggled
    );
    assert!(h.state.panel.ui.popup.is_none());
}

#[test]
fn the_media_action_asks_the_preferred_player() {
    let Some(mut h) = harness() else {
        return;
    };
    let _watchdog = Watchdog::new("the media action");
    let run = |h: &mut PanelHarness, command| {
        h.state
            .run_action(&skarn_ipc::Action::Media { command }, &ActionContext::bind())
    };
    // No player anywhere: nothing happens, and nothing is asked of the helper.
    assert!(matches!(
        run(&mut h, MediaCommand::PlayPause),
        ActionStart::Done(Ok(_))
    ));
    while let Some((message, _)) = h.helper.try_next() {
        assert!(
            !matches!(
                message,
                ToHelper::Request {
                    body: Req::Mpris { .. },
                    ..
                }
            ),
            "{message:?}"
        );
    }
    feed(&mut h, None);
    assert!(matches!(run(&mut h, MediaCommand::Next), ActionStart::Done(Ok(_))));
    assert_eq!(
        next_mpris(&mut h),
        Req::Mpris {
            player: fixtures::SPOTIFY,
            generation: 1,
            cmd: MprisCmd::Next
        },
        "the playing player, not the first listed"
    );
    // `stop` pauses (MPRIS's Stop is not offered).
    assert!(matches!(run(&mut h, MediaCommand::Stop), ActionStart::Done(Ok(_))));
    assert_eq!(
        next_mpris(&mut h),
        Req::Mpris {
            player: fixtures::SPOTIFY,
            generation: 1,
            cmd: MprisCmd::Pause
        }
    );
}

fn shows_polkit_line(h: &mut PanelHarness) -> bool {
    h.anchors().iter().any(|(_, anchor)| anchor.key == "control-centre:polkit")
}

#[test]
fn a_polkit_agent_held_elsewhere_shows_a_line_in_the_clock_card() {
    let Some(mut h) = harness() else {
        return;
    };
    let _watchdog = Watchdog::new("the polkit line");
    feed(&mut h, None);
    h.click("control-centre");
    h.turn();
    // Nobody holds it: no line (the element is there, empty).
    assert!(!shows_polkit_line(&mut h));
    h.state.panel_ui_service_changed(
        Service::Polkit,
        &ServiceState::Taken {
            owner: Some("hyprpolkitagent".into()),
            owner_pid: Some(4242),
        },
    );
    h.turn();
    assert_eq!(
        label(&mut h, "control-centre:polkit").as_deref(),
        Some("Polkit: Handled by another program")
    );
    // The agent registered after all: the line goes.
    h.state.panel_ui_service_changed(Service::Polkit, &ServiceState::Ready);
    h.turn();
    assert!(!shows_polkit_line(&mut h));
}
