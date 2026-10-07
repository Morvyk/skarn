//! The Network button and popup of NB.0 (05 §5.5): visibility by config and by what the helper
//! says, the tooltip, the middle click, the placeholder states, the watch bit and `panel-toggle`.
//! NET.2 appends the list's tests below.

use std::time::Duration;

use skarn_ipc::{
    OutputRef,
    action::{Action, PanelPopupName},
};
use skarn_panel_proto::{
    common::{DomainSet, Unavailable},
    panel::{Domain, NetRow, NetRowId, Object, Req, Service, ServiceState, ToHelper, WatchSet, WifiSecurity},
};

use super::*;
use crate::{
    config::parse,
    input::seat_tests::Watchdog,
    ipc::actions::{ActionContext, ActionStart},
    panel::{
        component::World,
        fixtures, fixtures_net,
        host::MouseButton,
        testkit::{OUT, Options, PanelHarness},
        theme::PanelTheme,
    },
};

/// The default services of the fake helper and the two new ones.
fn services() -> Vec<Service> {
    let mut services = Options::default().services;
    services.extend([Service::Network, Service::Bluetooth]);
    services
}

/// A panel with `config` (TOML) and the services of [`services`] ready (`ready`) or not.
fn harness(config: &str, ready: bool) -> Option<PanelHarness> {
    let options = Options {
        config: parse(config).unwrap(),
        services: if ready { services() } else { Options::default().services },
        ..Options::default()
    };
    PanelHarness::with(options)
}

fn world() -> World {
    let mut world = World::new(PanelTheme::default(), Default::default());
    world.desk = fixtures::desk();
    world
}

/// The helper's `Network` domain, applied.
fn send_network(h: &mut PanelHarness, objects: Vec<Object>) {
    h.helper.snapshot(Domain::Network, objects);
    h.helper.done();
    h.turn_until("the network domain", |state| {
        state.panel.core.model.domain(Domain::Network).synced
    });
    h.turn();
}

/// The helper reports `state` for the Network service.
fn report(h: &mut PanelHarness, state: ServiceState) {
    h.helper.status(Service::Network, state.clone());
    h.helper.done();
    h.turn_until("the service's state", |state_| {
        state_.panel.core.services.get(&Service::Network) == Some(&state)
    });
    h.turn();
}

fn toggle(h: &mut PanelHarness) {
    let action = Action::PanelToggle {
        popup: PanelPopupName::Network,
        output: OutputRef::Name(OUT.into()),
    };
    match h.state.run_action(&action, &ActionContext::bind()) {
        ActionStart::Done(result) => {
            result.unwrap();
        }
        ActionStart::Pending(_) => panic!("panel-toggle answers at once"),
    }
    h.turn();
}

fn has(h: &mut PanelHarness, key: &str) -> bool {
    h.anchors().iter().any(|(_, anchor)| anchor.key == key)
}

/// The watch set of the last `Watch` Skarn sent the helper, turning until one comes.
fn next_watch(h: &mut PanelHarness) -> WatchSet {
    loop {
        if let ToHelper::Watch(watch) = h.helper_next() {
            return watch;
        }
    }
}

#[test]
fn the_button_waits_for_the_helper_and_then_shows_what_it_says() {
    let Some(mut h) = harness("", false) else { return };
    let _watchdog = Watchdog::new("the network button");
    assert!(!has(&mut h, "network"), "nothing was reported of the service yet");

    report(
        &mut h,
        ServiceState::Unavailable {
            reason: Unavailable::Failed,
            detail: "the network service is not implemented yet".into(),
        },
    );
    let (_, anchor) = h.anchor("network");
    assert_eq!(anchor.label.as_deref(), Some("unavailable"));
    assert!(anchor.state.disabled);
    assert!(anchor.rect.size.w > 0 && anchor.rect.size.h > 0);

    // A switched-off service is no button.
    report(&mut h, ServiceState::Disabled);
    assert!(!has(&mut h, "network"));

    // Ready with a status: the glyph follows the link.
    report(&mut h, ServiceState::Ready);
    send_network(&mut h, vec![Object::NetStatus(fixtures_net::status())]);
    assert_eq!(h.anchor("network").1.label.as_deref(), Some("wifi"));
    send_network(&mut h, vec![Object::NetStatus(fixtures_net::status_wifi_off())]);
    assert_eq!(h.anchor("network").1.label.as_deref(), Some("wifi-off"));
}

#[test]
fn show_in_bar_and_enable_decide_the_button() {
    // Hidden whatever the helper says.
    for config in [
        "[panel.network]\nshow_in_bar = \"never\"\n",
        "[panel.network]\nenable = false\n",
    ] {
        let Some(mut h) = harness(config, true) else { return };
        let _watchdog = Watchdog::new("a hidden network button");
        assert!(!has(&mut h, "network"), "{config}");
        // The popup still opens by `panel-toggle`, with the words of its state.
        toggle(&mut h);
        assert!(has(&mut h, "network:popup"), "{config}");
    }
    // Always: there from the start, before the helper said a word.
    {
        let Some(mut h) = harness("[panel.network]\nshow_in_bar = \"always\"\n", false) else {
            return;
        };
        assert_eq!(h.anchor("network").1.label.as_deref(), Some("unavailable"));
    }
    // But never with enable off.
    let Some(mut h) = harness("[panel.network]\nenable = false\nshow_in_bar = \"always\"\n", false) else {
        return;
    };
    assert!(!has(&mut h, "network"));
}

#[test]
fn the_popup_says_why_it_cannot_help_and_offers_the_command() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("the network placeholder");
    report(&mut h, fixtures_net::not_running());
    h.click("network");
    h.turn();
    let (_, message) = h.anchor("network:message");
    assert_eq!(message.label.as_deref(), Some("NetworkManager is not running"));
    assert!(message.rect.size.h > 0);
    let (_, copy) = h.anchor("network:copy");
    assert_eq!(copy.label.as_deref(), Some("Copy command"));
    assert!(h.anchor("network").1.state.open, "the button shows its popup is open");

    h.state.panel.ui.applied.clear();
    h.click("network:copy");
    assert_eq!(
        h.state.panel.ui.applied,
        [Intent::CopyText("systemctl enable --now NetworkManager".to_owned())]
    );

    // The card follows the service while it is open.
    report(
        &mut h,
        ServiceState::Unavailable {
            reason: Unavailable::NoSystemBus,
            detail: String::new(),
        },
    );
    assert_eq!(h.anchor("network:message").1.label.as_deref(), Some("No system D-Bus"));
    assert!(!has(&mut h, "network:copy"), "no command to copy for a missing bus");
}

#[test]
fn the_popup_scans_only_while_it_is_open() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("the network watch bit");
    h.click("network");
    assert!(next_watch(&mut h).contains(WatchSet::NETWORK), "opening asks for scans");
    h.click("network");
    assert!(!next_watch(&mut h).contains(WatchSet::NETWORK), "closing stops them");
}

#[test]
fn opening_it_closes_the_other_popup() {
    let Some(mut h) = harness("[panel.bluetooth]\nshow_in_bar = \"always\"\n", true) else {
        return;
    };
    let _watchdog = Watchdog::new("one popup at a time");
    h.click("network");
    assert!(has(&mut h, "network:popup"));
    h.click("bluetooth");
    assert!(has(&mut h, "bluetooth:popup") && !has(&mut h, "network:popup"));
    h.click("network");
    assert!(has(&mut h, "network:popup") && !has(&mut h, "bluetooth:popup"));
}

#[test]
fn a_middle_click_switches_the_wifi_radio_when_it_can() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("the network middle click");
    send_network(&mut h, vec![Object::NetStatus(fixtures_net::status())]);
    let at = h.anchor_point("network");
    h.click_at(at, MouseButton::Middle);
    let (_, body) = h.helper_request();
    assert_eq!(body, Req::NetSetWifi { on: false }, "on and enabled: off");

    send_network(&mut h, vec![Object::NetStatus(fixtures_net::status_wifi_off())]);
    let at = h.anchor_point("network");
    h.click_at(at, MouseButton::Middle);
    let (_, body) = h.helper_request();
    assert_eq!(body, Req::NetSetWifi { on: true }, "off: on");

    // A hardware switch cannot be undone from here: nothing is sent.
    send_network(
        &mut h,
        vec![Object::NetStatus(fixtures_net::status_wifi_hardware_off())],
    );
    let at = h.anchor_point("network");
    h.click_at(at, MouseButton::Middle);
    h.turn();
    h.helper.nothing_for(Duration::from_millis(300));
}

#[test]
fn faces_and_tooltips_follow_the_status() {
    let mut world = world();
    world.services.insert(Service::Network, ServiceState::Ready);
    world.changed = DomainSet::NETWORK;
    let mut network = Network::default();
    let cx = |world: &World| {
        // The component reads the world it is given.
        let _ = world;
    };
    cx(&world);

    // Nothing replicated yet: unavailable, whatever the service says.
    assert_eq!(network.face(&world), Face::Unavailable);

    network.model_changed(&fixtures_net::model(), &world);
    assert_eq!(network.face(&world), Face::Wifi(4));
    let tooltip =
        |network: &Network, world: &World| network.tooltip(&world.cx(fixtures::OUTPUT, None), NETWORK).unwrap();
    assert_eq!(
        tooltip(&network, &world),
        "Network\nWi-Fi: HomeNet, 86%\nMiddle-click: turn Wi-Fi off/on"
    );

    // A hardware switch: no hint, nothing to toggle.
    let mut hardware = PanelModel::default();
    hardware
        .stage(crate::panel::core::model::Staged::Snapshot(Domain::Network))
        .unwrap();
    hardware
        .stage(crate::panel::core::model::Staged::Upsert(Object::NetStatus(
            fixtures_net::status_wifi_hardware_off(),
        )))
        .unwrap();
    hardware.apply_done().unwrap();
    network.model_changed(&hardware, &world);
    assert_eq!(network.face(&world), Face::Disconnected);
    assert_eq!(tooltip(&network, &world), "Network\nNo connection");

    // Airplane mode wins over a link.
    let airplane = skarn_panel_proto::panel::NetStatus {
        rfkill: Some(Airplane { all_soft_blocked: true }),
        ..fixtures_net::status()
    };
    let mut model = PanelModel::default();
    model
        .stage(crate::panel::core::model::Staged::Snapshot(Domain::Network))
        .unwrap();
    model
        .stage(crate::panel::core::model::Staged::Upsert(Object::NetStatus(airplane)))
        .unwrap();
    model.apply_done().unwrap();
    network.model_changed(&model, &world);
    assert_eq!(network.face(&world), Face::Airplane);
    assert_eq!(
        tooltip(&network, &world),
        "Network\nAirplane mode\nMiddle-click: turn Wi-Fi off/on"
    );

    // The service is not ready: unavailable, and its own tooltip.
    world.services.insert(Service::Network, ServiceState::Disabled);
    assert_eq!(network.face(&world), Face::Unavailable);
    assert_eq!(tooltip(&network, &world), "Network unavailable");
    assert_ne!(Face::Unavailable.glyph(), Face::Wifi(4).glyph());
}

// ---- NET.2: the list ---------------------------------------------------------------------------

/// A ready panel with the machine of [`fixtures_net::objects_with_ethernet`] replicated and the
/// popup open.
fn open_popup() -> Option<PanelHarness> {
    let mut h = harness("", true)?;
    // Five days after Cafe was last used.
    h.set_wall_clock(1_790_432_000_000, 0);
    report(&mut h, ServiceState::Ready);
    send_network(&mut h, fixtures_net::objects_with_ethernet());
    h.click("network");
    h.turn();
    Some(h)
}

/// The requests Skarn sent the helper since the last look (other messages dropped).
fn requests(h: &mut PanelHarness) -> Vec<Req> {
    h.turn();
    let mut found = Vec::new();
    while let Some((message, _)) = h.helper.try_next() {
        if let ToHelper::Request { body, .. } = message {
            found.push(body);
        }
    }
    found
}

fn row_keys(h: &mut PanelHarness) -> Vec<String> {
    h.anchors()
        .into_iter()
        .map(|(_, anchor)| anchor.key)
        .filter(|key| key.starts_with("network:row:") && key.matches(':').count() == 2)
        .collect()
}

#[test]
fn the_popup_lists_connected_rows_first_then_known_then_unknown_by_signal() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("the network list");
    // Ethernet (5) and HomeNet (1) are connected: wired first; then Cafe (known), Neighbour 41%,
    // Guest 25%; Office is out of range and is on the Saved page only.
    assert_eq!(
        row_keys(&mut h),
        [
            "network:row:5",
            "network:row:1",
            "network:row:2",
            "network:row:3",
            "network:row:4"
        ]
    );
    let (_, home) = h.anchor("network:row:1");
    assert_eq!(home.label.as_deref(), Some("HomeNet · Connected · 866 Mbit/s"));
    assert!(home.state.selected, "connected");
    assert_eq!(
        h.anchor("network:row:2").1.label.as_deref(),
        Some("Cafe · Saved · Last used 21 Sep 2026")
    );
    assert_eq!(h.anchor("network:row:3").1.label.as_deref(), Some("Neighbour · WPA2"));
    assert_eq!(h.anchor("network:row:4").1.label.as_deref(), Some("Guest · Open"));
    assert_eq!(h.anchor("network:row:1:action").1.label.as_deref(), Some("Disconnect"));
    assert_eq!(h.anchor("network:row:3:action").1.label.as_deref(), Some("Connect"));
    assert!(
        !has(&mut h, "network:row:6"),
        "a saved network out of range is not in the list"
    );
}

#[test]
fn the_buttons_send_what_the_row_says() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("the row buttons");
    requests(&mut h);
    // Known: activate. Open: activate. Connected: disconnect.
    h.click("network:row:2:action");
    assert_eq!(requests(&mut h), [Req::NetActivate { row: NetRowId(2) }]);
    h.click("network:row:4:action");
    assert_eq!(requests(&mut h), [Req::NetActivate { row: NetRowId(4) }]);
    h.click("network:row:1:action");
    assert_eq!(requests(&mut h), [Req::NetDisconnect { row: NetRowId(1) }]);
    h.click("network:row:5:action");
    assert_eq!(requests(&mut h), [Req::NetDisconnect { row: NetRowId(5) }]);
    // A secured network with no profile needs its password: no request from NET.2's button, the
    // row opens instead.
    h.click("network:row:3:action");
    assert_eq!(requests(&mut h), []);
    assert!(h.anchor("network:row:3").1.state.open);
}

#[test]
fn a_click_on_a_row_opens_its_details_and_a_second_click_closes_them() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("the row details");
    assert!(!has(&mut h, "network:row:1:detail:0"));
    h.click("network:row:1");
    let (_, ipv4) = h.anchor("network:row:1:detail:0");
    assert_eq!(ipv4.label.as_deref(), Some("IPv4: 192.168.1.23/24"));
    assert_eq!(
        h.anchor("network:row:1:detail:1").1.label.as_deref(),
        Some("Gateway: 192.168.1.1")
    );
    assert!(h.anchor("network:row:1").1.state.open);
    assert!(has(&mut h, "network:row:1:auto") && has(&mut h, "network:row:1:forget"));
    // Another row opens instead.
    h.click("network:row:2");
    assert!(!has(&mut h, "network:row:1:detail:0") && has(&mut h, "network:row:2:detail:0"));
    h.click("network:row:2");
    assert!(!has(&mut h, "network:row:2:detail:0"));
    // Right click on a value copies it.
    h.click("network:row:1");
    let at = h.anchor_point("network:row:1:detail:0");
    h.state.panel.ui.applied.clear();
    h.click_at(at, MouseButton::Right);
    assert_eq!(
        h.state.panel.ui.applied,
        [Intent::CopyText("192.168.1.23/24".to_owned())]
    );
}

#[test]
fn the_autoconnect_switch_and_forget_work_from_the_details() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("autoconnect and forget");
    h.click("network:row:2");
    assert!(
        h.anchor("network:row:2:auto").1.state.selected,
        "Cafe connects automatically"
    );
    requests(&mut h);
    h.click("network:row:2:auto");
    assert_eq!(
        requests(&mut h),
        [Req::NetSetAutoconnect {
            row: NetRowId(2),
            on: false
        }]
    );
    // Forget asks first; Keep backs out.
    h.click("network:row:2:forget");
    assert_eq!(requests(&mut h), [], "nothing is forgotten by one click");
    assert!(has(&mut h, "network:row:2:keep") && !has(&mut h, "network:row:2:auto"));
    h.click("network:row:2:keep");
    assert!(has(&mut h, "network:row:2:auto") && !has(&mut h, "network:row:2:keep"));
    h.click("network:row:2:forget");
    h.click("network:row:2:forget");
    assert_eq!(requests(&mut h), [Req::NetForget { row: NetRowId(2) }]);
}

#[test]
fn the_unknown_networks_have_no_forget() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("an unknown network");
    h.click("network:row:3");
    assert!(has(&mut h, "network:row:3:detail:0"));
    assert!(!has(&mut h, "network:row:3:forget") && !has(&mut h, "network:row:3:auto"));
}

#[test]
fn the_saved_networks_page_lists_every_profile_with_its_switch_and_forget() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("the saved networks page");
    h.click("network:saved");
    assert!(has(&mut h, "network:back") && !has(&mut h, "network:row:1"));
    // By last use: HomeNet (1790517000), Ethernet is not a Wi-Fi profile, Cafe (1790000000),
    // Office (1789000000).
    let saved: Vec<String> = h
        .anchors()
        .into_iter()
        .map(|(_, anchor)| anchor.key)
        .filter(|key| key.starts_with("network:saved:") && key.matches(':').count() == 2)
        .collect();
    assert_eq!(saved, ["network:saved:1", "network:saved:2", "network:saved:6"]);
    assert!(
        !h.anchor("network:saved:6:auto").1.state.selected,
        "Office does not connect automatically"
    );
    requests(&mut h);
    h.click("network:saved:6:auto");
    assert_eq!(
        requests(&mut h),
        [Req::NetSetAutoconnect {
            row: NetRowId(6),
            on: true
        }]
    );
    h.click("network:saved:6:forget");
    assert!(has(&mut h, "network:saved:6:keep"));
    h.click("network:saved:6:forget");
    assert_eq!(requests(&mut h), [Req::NetForget { row: NetRowId(6) }]);
    h.click("network:back");
    assert!(has(&mut h, "network:row:1") && !has(&mut h, "network:back"));
}

#[test]
fn escape_closes_the_innermost_thing_first() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("escape");
    h.click("network:row:2");
    h.click("network:row:2:forget");
    assert!(has(&mut h, "network:row:2:keep"));
    h.key("Escape");
    assert!(
        !has(&mut h, "network:row:2:keep") && has(&mut h, "network:row:2:detail:0"),
        "the confirmation first"
    );
    h.key("Escape");
    assert!(
        !has(&mut h, "network:row:2:detail:0") && has(&mut h, "network:popup"),
        "then the row"
    );
    h.click("network:saved");
    h.key("Escape");
    assert!(
        has(&mut h, "network:popup") && !has(&mut h, "network:back"),
        "then the page"
    );
    h.key("Escape");
    assert!(!has(&mut h, "network:popup"), "and then the popup");
}

#[test]
fn the_header_switches_the_radios_and_scans_and_opens_the_settings() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("the network header");
    report(&mut h, ServiceState::Ready);
    let mut objects = fixtures_net::objects_with_ethernet();
    objects[0] = Object::NetStatus(skarn_panel_proto::panel::NetStatus {
        rfkill: Some(Airplane {
            all_soft_blocked: false,
        }),
        ..fixtures_net::status()
    });
    send_network(&mut h, objects);
    h.click("network");
    h.turn();
    requests(&mut h);
    assert!(h.anchor("network:switch").1.state.selected, "Wi-Fi is on");
    h.click("network:switch");
    assert_eq!(requests(&mut h), [Req::NetSetWifi { on: false }]);
    h.click("network:airplane");
    assert_eq!(requests(&mut h), [Req::NetSetAirplane { on: true }]);
    h.click("network:rescan");
    assert_eq!(requests(&mut h), [Req::NetScan]);
    h.state.panel.ui.applied.clear();
    h.click("network:settings");
    assert_eq!(
        h.state.panel.ui.applied,
        [Intent::Action(Action::Spawn {
            command: skarn_ipc::action::Command::Argv(vec!["nm-connection-editor".to_owned()]),
            cwd: None,
            env: None,
        })]
    );
}

#[test]
fn the_settings_button_follows_the_editor_and_the_configured_command() {
    let Some(mut h) = harness("", true) else { return };
    report(&mut h, ServiceState::Ready);
    let mut objects = fixtures_net::objects_with_ethernet();
    objects[0] = Object::NetStatus(skarn_panel_proto::panel::NetStatus {
        editor_available: false,
        ..fixtures_net::status()
    });
    send_network(&mut h, objects);
    h.click("network");
    assert!(
        !has(&mut h, "network:settings"),
        "no editor installed, no command configured"
    );
    assert!(
        !has(&mut h, "network:airplane"),
        "rfkill cannot be read: no airplane toggle"
    );
    // One compositor at a time.
    drop(h);

    let Some(mut h) = harness(
        "[panel.network]\nsettings_command = \"kcmshell6 kcm_networkmanagement\"\n",
        true,
    ) else {
        return;
    };
    report(&mut h, ServiceState::Ready);
    let mut objects = fixtures_net::objects_with_ethernet();
    objects[0] = Object::NetStatus(skarn_panel_proto::panel::NetStatus {
        editor_available: false,
        ..fixtures_net::status()
    });
    send_network(&mut h, objects);
    h.click("network");
    assert!(
        has(&mut h, "network:settings"),
        "a configured command is shown without looking for the default"
    );
    h.state.panel.ui.applied.clear();
    h.click("network:settings");
    assert_eq!(
        h.state.panel.ui.applied,
        [Intent::Action(Action::Spawn {
            command: skarn_ipc::action::Command::Argv(vec!["kcmshell6".to_owned(), "kcm_networkmanagement".to_owned()]),
            cwd: None,
            env: None,
        })]
    );
}

#[test]
fn a_hardware_switch_disables_the_wifi_switch() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("the hardware switch");
    report(&mut h, ServiceState::Ready);
    send_network(
        &mut h,
        vec![
            Object::NetStatus(fixtures_net::status_wifi_hardware_off()),
            Object::NetDevice(fixtures_net::devices()[0].clone()),
        ],
    );
    h.click("network");
    h.turn();
    requests(&mut h);
    let (_, switch) = h.anchor("network:switch");
    assert!(switch.state.disabled && !switch.state.selected);
    let (_, message) = h.anchor("network:message");
    assert_eq!(message.label.as_deref(), Some("Wi-Fi is off"));
    h.click("network:switch");
    h.click("network:action");
    assert_eq!(requests(&mut h), [], "a hardware switch cannot be undone from here");
}

#[test]
fn the_empty_states_say_what_to_do() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("the empty states");
    report(&mut h, ServiceState::Ready);
    let wifi = || Object::NetDevice(fixtures_net::devices()[0].clone());
    let status = |change: &dyn Fn(&mut skarn_panel_proto::panel::NetStatus)| {
        let mut status = fixtures_net::status();
        change(&mut status);
        Object::NetStatus(status)
    };

    // Wi-Fi off, nothing else: the message and its button.
    send_network(&mut h, vec![Object::NetStatus(fixtures_net::status_wifi_off()), wifi()]);
    h.click("network");
    h.turn();
    requests(&mut h);
    assert_eq!(h.anchor("network:message").1.label.as_deref(), Some("Wi-Fi is off"));
    assert_eq!(h.anchor("network:action").1.label.as_deref(), Some("Turn on"));
    h.click("network:action");
    assert_eq!(requests(&mut h), [Req::NetSetWifi { on: true }]);

    // Airplane mode.
    send_network(
        &mut h,
        vec![
            status(&|s| s.rfkill = Some(Airplane { all_soft_blocked: true })),
            wifi(),
        ],
    );
    assert_eq!(
        h.anchor("network:message").1.label.as_deref(),
        Some("Airplane mode is on")
    );
    h.click("network:action");
    assert_eq!(requests(&mut h), [Req::NetSetAirplane { on: false }]);

    // Looking, then nothing found.
    send_network(&mut h, vec![status(&|s| s.scanning = true), wifi()]);
    assert_eq!(
        h.anchor("network:message").1.label.as_deref(),
        Some("Looking for Wi-Fi networks…")
    );
    assert!(!has(&mut h, "network:action"));
    send_network(&mut h, vec![status(&|_| {}), wifi()]);
    assert_eq!(
        h.anchor("network:message").1.label.as_deref(),
        Some("No networks found")
    );
    h.click("network:action");
    assert_eq!(requests(&mut h), [Req::NetScan]);

    // No device at all.
    send_network(
        &mut h,
        vec![Object::NetStatus(skarn_panel_proto::panel::NetStatus {
            wifi: skarn_panel_proto::panel::WifiRadio::Absent,
            ..fixtures_net::status()
        })],
    );
    assert_eq!(
        h.anchor("network:message").1.label.as_deref(),
        Some("No network devices")
    );
    assert!(!has(&mut h, "network:switch"), "no Wi-Fi device, no switch");
}

#[test]
fn wifi_off_with_a_cable_keeps_the_ethernet_row_and_says_so_below_it() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("wifi off with a cable");
    report(&mut h, ServiceState::Ready);
    send_network(
        &mut h,
        vec![
            Object::NetStatus(skarn_panel_proto::panel::NetStatus {
                primary: PrimaryLink::Wired,
                ..fixtures_net::status_wifi_off()
            }),
            Object::NetDevice(fixtures_net::devices()[0].clone()),
            Object::NetDevice(fixtures_net::ethernet_device()),
            Object::NetRow(fixtures_net::ethernet_row()),
        ],
    );
    h.click("network");
    assert_eq!(row_keys(&mut h), ["network:row:5"]);
    assert_eq!(h.anchor("network:message").1.label.as_deref(), Some("Wi-Fi is off"));
    assert_eq!(h.anchor("network:action").1.label.as_deref(), Some("Turn on"));
}

#[test]
fn an_unplugged_cable_says_so() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("an unplugged cable");
    report(&mut h, ServiceState::Ready);
    send_network(
        &mut h,
        vec![
            Object::NetStatus(fixtures_net::status()),
            Object::NetDevice(fixtures_net::devices()[0].clone()),
            Object::NetDevice(fixtures_net::devices()[1].clone()),
            Object::NetRow(fixtures_net::ethernet_row_unplugged()),
            Object::NetRow(fixtures_net::connected_row()),
        ],
    );
    h.click("network");
    let (_, wired) = h.anchor("network:row:5");
    assert_eq!(wired.label.as_deref(), Some("eno1 · Cable unplugged"));
}

#[test]
fn the_list_does_not_move_while_a_row_is_open_and_catches_up_when_it_closes() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("the delay rule");
    h.click("network:row:3");
    // A new, much stronger network appears, and Neighbour's own signal changes.
    h.helper.upsert(Object::NetRow(fixtures_net::wifi_row(
        7,
        "Newcomer",
        95,
        WifiSecurity::Wpa2Psk,
    )));
    h.helper.upsert(Object::NetRow(NetRow {
        signal: 58,
        ..fixtures_net::wifi_row(3, "Neighbour", 58, WifiSecurity::Wpa2Psk)
    }));
    h.helper.done();
    h.turn_until("the replica", |state| {
        state.panel.core.model.net_row(&NetRowId(7)).is_some()
    });
    h.turn();
    assert!(!has(&mut h, "network:row:7"), "inserted when the row closes");
    assert!(
        h.anchor("network:row:3:detail:0").1.label.as_deref() == Some("Signal: 58%"),
        "the open row stays current"
    );
    assert_eq!(
        row_keys(&mut h)[..3],
        ["network:row:5", "network:row:1", "network:row:2"]
    );
    h.click("network:row:3");
    assert!(has(&mut h, "network:row:7"));
    // The stronger unknown network is now above Neighbour.
    let keys = row_keys(&mut h);
    let position = |key: &str| keys.iter().position(|candidate| candidate == key).unwrap();
    assert!(position("network:row:7") < position("network:row:3"));
}

#[test]
fn a_row_that_goes_away_closes_its_details() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("a vanished row");
    h.click("network:row:2");
    h.click("network:row:2:forget");
    h.helper
        .remove(skarn_panel_proto::panel::ObjectRef::NetRow(NetRowId(2)));
    h.helper.done();
    h.turn_until("the removal", |state| {
        state.panel.core.model.net_row(&NetRowId(2)).is_none()
    });
    h.turn();
    assert!(!has(&mut h, "network:row:2") && !has(&mut h, "network:row:2:keep"));
    assert!(has(&mut h, "network:row:1"));
}

#[test]
fn the_portal_bar_and_the_agent_line_show_only_when_they_apply() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("the portal bar");
    report(&mut h, ServiceState::Ready);
    let status = skarn_panel_proto::panel::NetStatus {
        connectivity: skarn_panel_proto::panel::Connectivity::Portal,
        portal_url: Some("http://portal.example/check".into()),
        agent: skarn_panel_proto::panel::AgentState::NotRegistered(skarn_panel_proto::panel::AgentWhy::Refused),
        ..fixtures_net::status()
    };
    let mut objects = fixtures_net::objects_with_ethernet();
    objects[0] = Object::NetStatus(status);
    send_network(&mut h, objects);
    h.click("network");
    assert_eq!(h.anchor("network:portal").1.label.as_deref(), Some("Log in"));
    h.state.panel.ui.applied.clear();
    h.click("network:portal");
    assert_eq!(
        h.state.panel.ui.applied,
        [Intent::OpenUrl("http://portal.example/check".to_owned())]
    );
    // Without a portal there is no bar.
    send_network(&mut h, fixtures_net::objects_with_ethernet());
    assert!(!has(&mut h, "network:portal"));
}

#[test]
fn a_stale_popup_is_inert() {
    let mut world = world();
    world.services.insert(Service::Network, ServiceState::Ready);
    world.changed = DomainSet::NETWORK;
    let mut model = fixtures_net::model();
    model.mark_stale();
    let mut popup = NetworkPopup::new(
        Default::default(),
        NetView::default(),
        crate::panel::host::KeyboardMode::OnOpen,
    );
    assert!(popup.model_changed(&model, &world));
    let cx = world.cx(fixtures::OUTPUT, None);
    let anchors = popup.anchors(&cx);
    assert!(
        anchors
            .iter()
            .filter(|anchor| anchor.key != "network:popup")
            .all(|anchor| anchor.state.stale)
    );
    assert!(anchors.iter().any(|anchor| anchor.key == "network:row:1"));
}

#[test]
fn a_connection_being_made_animates_and_an_idle_popup_does_not() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("the connecting animation");
    // Idle: the popup asks for no repaint of its own.
    let popup = h.state.panel.ui.popup.as_ref().expect("the popup is open");
    assert_eq!(popup.popup.next_change(Duration::from_millis(100)), None);
    h.helper.upsert(Object::NetRow(NetRow {
        conn: ConnState::Activating,
        ..fixtures_net::wifi_row(3, "Neighbour", 41, WifiSecurity::Wpa2Psk)
    }));
    h.helper.done();
    h.turn_until("the replica", |state| {
        state
            .panel
            .core
            .model
            .net_row(&NetRowId(3))
            .is_some_and(|row| row.conn == ConnState::Activating)
    });
    h.turn();
    let popup = h.state.panel.ui.popup.as_ref().expect("the popup is open");
    assert_eq!(
        popup.popup.next_change(Duration::from_millis(100)),
        Some(Duration::from_millis(250))
    );
    assert_eq!(h.anchor("network:row:3:action").1.label.as_deref(), Some("Cancel"));
    assert_eq!(
        h.anchor("network:row:3").1.label.as_deref(),
        Some("Neighbour · Connecting")
    );
}

// ---- NET.3: passwords, prompts, the hidden-network form ------------------------------------------

use skarn_panel_proto::panel::{HiddenSecurity, NetPrompt, PromptId, PromptRef, SecretKind};

const PASSWORD: &str = "skarn-test-password";

/// `text` typed on the keyboard, key by key.
fn type_text(h: &mut PanelHarness, text: &str) {
    for c in text.chars() {
        let chord = match c {
            '-' => "minus".to_owned(),
            ' ' => "space".to_owned(),
            upper if upper.is_ascii_uppercase() => format!("shift+{}", upper.to_ascii_lowercase()),
            other => other.to_string(),
        };
        h.key(&chord);
    }
}

/// The next message of kind `wanted` Skarn sends the helper (others skipped).
fn next_secret_message(h: &mut PanelHarness) -> ToHelper {
    loop {
        let message = h.helper_next();
        if matches!(
            message,
            ToHelper::NetConnectSecret { .. } | ToHelper::NetConnectHidden { .. } | ToHelper::PromptSecret { .. }
        ) {
            return message;
        }
    }
}

fn dots(h: &mut PanelHarness, key: &str) -> usize {
    h.anchor(key).1.label.unwrap_or_default().chars().count()
}

#[test]
fn a_secured_unknown_network_asks_for_its_password_and_sends_it_through_the_outbox_only() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("the password card");
    h.helper.watch_secret(PASSWORD);
    requests(&mut h);
    h.click("network:row:3:action");
    assert!(has(&mut h, "network:prompt"), "the card asks");
    assert!(
        h.anchor("network:prompt")
            .1
            .label
            .as_deref()
            .unwrap()
            .starts_with("Password for Neighbour")
    );
    assert!(h.anchor("network:prompt:connect").1.state.disabled, "nothing typed yet");

    // Typing: too short is refused with a hint; long enough enables Connect.
    h.click("network:prompt:field");
    type_text(&mut h, "short");
    assert_eq!(
        dots(&mut h, "network:prompt:field"),
        5,
        "a dot per character, never the text"
    );
    assert!(h.anchor("network:prompt:connect").1.state.disabled);
    type_text(&mut h, "-test");
    h.key("BackSpace");
    assert!(dots(&mut h, "network:prompt:field") > 0);
    h.key("ctrl+u");
    assert_eq!(dots(&mut h, "network:prompt:field"), 0, "Ctrl+U clears");
    type_text(&mut h, PASSWORD);
    assert_eq!(dots(&mut h, "network:prompt:field"), PASSWORD.len());
    assert!(!h.anchor("network:prompt:connect").1.state.disabled);

    h.state.panel.ui.applied.clear();
    h.key("Return");
    let ToHelper::NetConnectSecret { row, secret } = next_secret_message(&mut h) else {
        panic!("a first connection sends NetConnectSecret");
    };
    assert_eq!(row, NetRowId(3));
    assert_eq!(secret.expose(), PASSWORD.as_bytes());
    // The password was never an intent, and the field and the card are gone.
    assert!(!format!("{:?}", h.state.panel.ui.applied).contains(PASSWORD));
    assert!(!has(&mut h, "network:prompt"), "the card closes once it is sent");
    assert_eq!(requests(&mut h), [], "no request carries it either");
}

#[test]
fn the_connect_button_and_the_escape_key_do_what_they_say() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("connect and cancel");
    h.helper.watch_secret(PASSWORD);
    h.click("network:row:3:action");
    h.click("network:prompt:field");
    type_text(&mut h, PASSWORD);
    h.click("network:prompt:connect");
    assert!(matches!(next_secret_message(&mut h), ToHelper::NetConnectSecret { .. }));

    // Cancel drops what was typed; Escape does the same, before anything else closes.
    h.click("network:row:3:action");
    h.click("network:prompt:field");
    type_text(&mut h, PASSWORD);
    h.click("network:prompt:cancel");
    assert!(!has(&mut h, "network:prompt"));
    h.click("network:row:3:action");
    h.click("network:prompt:field");
    type_text(&mut h, "abc");
    h.key("Escape");
    assert!(
        !has(&mut h, "network:prompt") && has(&mut h, "network:popup"),
        "Escape closed the card only"
    );
    // Reopening it shows an empty field.
    h.click("network:row:3:action");
    assert_eq!(dots(&mut h, "network:prompt:field"), 0);
}

#[test]
fn a_prompt_from_the_helper_shows_the_retry_and_its_answer_goes_to_that_prompt() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("a prompt");
    h.helper.watch_secret(PASSWORD);
    let prompt = NetPrompt {
        id: PromptId(41),
        row: Some(NetRowId(3)),
        name: "Neighbour".into(),
        kind: SecretKind::WifiPsk,
        retry: true,
        expires_in_s: 100,
    };
    h.helper.upsert(Object::NetPrompt(prompt));
    h.helper.done();
    h.turn_until("the prompt", |state| state.panel.core.model.net_prompts().count() == 1);
    h.turn();
    let (_, card) = h.anchor("network:prompt");
    assert_eq!(
        card.label.as_deref(),
        Some("Password for Neighbour · Wrong password, try again")
    );
    assert!(card.state.selected, "marked as a retry");
    // The field has the keyboard already: typing goes in.
    type_text(&mut h, PASSWORD);
    assert_eq!(dots(&mut h, "network:prompt:field"), PASSWORD.len());
    h.key("Return");
    let ToHelper::PromptSecret { prompt, secret } = next_secret_message(&mut h) else {
        panic!("an answer to a prompt is PromptSecret");
    };
    assert_eq!(prompt, PromptRef::Net(PromptId(41)));
    assert_eq!(secret.expose(), PASSWORD.as_bytes());

    // Cancelling is a decision, and what was typed goes with it.
    type_text(&mut h, "abc");
    h.click("network:prompt:cancel");
    let (_, body) = h.helper_request();
    assert_eq!(
        body,
        Req::PromptDecision {
            prompt: PromptRef::Net(PromptId(41)),
            accept: false,
            trust: false
        }
    );
    assert_eq!(dots(&mut h, "network:prompt:field"), 0);
    // The helper removes the prompt: the card goes.
    h.helper
        .remove(skarn_panel_proto::panel::ObjectRef::NetPrompt(PromptId(41)));
    h.helper.done();
    h.turn_until("the removal", |state| state.panel.core.model.net_prompts().count() == 0);
    h.turn();
    assert!(!has(&mut h, "network:prompt"));
}

#[test]
fn a_prompt_with_the_popup_closed_opens_it_without_taking_the_keyboard() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("a prompt while closed");
    report(&mut h, ServiceState::Ready);
    send_network(&mut h, fixtures_net::objects_with_ethernet());
    assert!(!has(&mut h, "network:popup"));
    h.helper.upsert(Object::NetPrompt(NetPrompt {
        id: PromptId(7),
        row: Some(NetRowId(3)),
        name: "Neighbour".into(),
        kind: SecretKind::WifiPsk,
        retry: false,
        expires_in_s: 100,
    }));
    h.helper.done();
    h.turn_until("the popup", |state| state.panel.ui.popup.is_some());
    h.turn();
    assert!(has(&mut h, "network:prompt"));
    let open = h.state.panel.ui.popup.as_ref().expect("the popup is open");
    assert_eq!(
        open.popup.keyboard(),
        crate::panel::host::KeyboardMode::OnClick,
        "keys typed elsewhere never reach it"
    );
}

#[test]
fn a_prompt_never_closes_the_popup_the_user_has_open() {
    let Some(mut h) = harness("", true) else { return };
    let _watchdog = Watchdog::new("a prompt over another popup");
    report(&mut h, ServiceState::Ready);
    send_network(&mut h, fixtures_net::objects_with_ethernet());
    h.click("mixer");
    assert!(has(&mut h, "mixer:tab:mixer"));
    h.helper.upsert(Object::NetPrompt(NetPrompt {
        id: PromptId(8),
        row: Some(NetRowId(3)),
        name: "Neighbour".into(),
        kind: SecretKind::WifiPsk,
        retry: false,
        expires_in_s: 100,
    }));
    h.helper.done();
    h.turn_until("the prompt", |state| state.panel.core.model.net_prompts().count() == 1);
    h.turn();
    assert!(
        has(&mut h, "mixer:tab:mixer") && !has(&mut h, "network:popup"),
        "the user's popup stays"
    );
    // The button waits for the click, and the click shows the card.
    h.click("network");
    assert!(has(&mut h, "network:prompt"));
}

#[test]
fn a_field_left_alone_is_zeroed_and_closing_the_popup_zeroes_it() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("the idle clear");
    h.click("network:row:3:action");
    h.click("network:prompt:field");
    type_text(&mut h, "abcdefgh");
    assert_eq!(dots(&mut h, "network:prompt:field"), 8);
    // The panel's clock moves on (as its tick does), 29 s and then 31 s after the last key.
    let advance = |h: &mut PanelHarness, seconds: u64| {
        let panel = &mut h.state.panel;
        panel.ui.world.wall.mono += Duration::from_secs(seconds);
        let id = panel.ui.popup.as_ref().map(|open| open.id).expect("the popup is open");
        if panel
            .ui
            .popup
            .as_mut()
            .is_some_and(|open| open.popup.wall_changed(&panel.ui.world))
        {
            panel.ui.bump(&mut panel.host, id);
        }
        h.turn();
    };
    advance(&mut h, 29);
    assert_eq!(dots(&mut h, "network:prompt:field"), 8);
    advance(&mut h, 2);
    assert_eq!(dots(&mut h, "network:prompt:field"), 0, "30 s without a key");
    // Closing the popup with something typed.
    h.click("network:prompt:field");
    type_text(&mut h, "abcdefgh");
    h.click("network");
    h.click("network");
    h.click("network:row:3:action");
    assert_eq!(dots(&mut h, "network:prompt:field"), 0);
}

#[test]
fn the_hidden_network_form_sends_its_name_security_and_password() {
    let Some(mut h) = open_popup() else { return };
    let _watchdog = Watchdog::new("the hidden form");
    h.helper.watch_secret(PASSWORD);
    h.click("network:hidden");
    assert!(has(&mut h, "network:hidden:ssid") && has(&mut h, "network:back"));
    assert!(
        h.anchor("network:hidden:security:wpa").1.state.selected,
        "WPA is the default"
    );
    assert!(h.anchor("network:hidden:connect").1.state.disabled);
    // The name field has the keyboard.
    type_text(&mut h, "Ghost");
    assert_eq!(h.anchor("network:hidden:ssid").1.label.as_deref(), Some("Ghost"));
    h.click("network:hidden:field");
    type_text(&mut h, PASSWORD);
    assert!(!h.anchor("network:hidden:connect").1.state.disabled);
    h.click("network:hidden:connect");
    let ToHelper::NetConnectHidden { ssid, security, secret } = next_secret_message(&mut h) else {
        panic!("the form sends NetConnectHidden");
    };
    assert_eq!((ssid, security), (b"Ghost".to_vec(), HiddenSecurity::WpaPsk));
    assert_eq!(secret.expect("a password for WPA").expose(), PASSWORD.as_bytes());
    assert!(has(&mut h, "network:saved"), "back on the list");

    // An open network has no password field and sends none.
    h.click("network:hidden");
    h.click("network:hidden:security:open");
    assert!(!has(&mut h, "network:hidden:field"));
    h.click("network:hidden:ssid");
    type_text(&mut h, "Quiet");
    h.click("network:hidden:connect");
    let ToHelper::NetConnectHidden { ssid, security, secret } = next_secret_message(&mut h) else {
        panic!("the form sends NetConnectHidden");
    };
    assert_eq!(
        (ssid, security, secret),
        (b"Quiet".to_vec(), HiddenSecurity::Open, None)
    );
    // Escape leaves the form without sending anything.
    h.click("network:hidden");
    h.key("Escape");
    assert!(!has(&mut h, "network:hidden:ssid") && has(&mut h, "network:saved"));
}
