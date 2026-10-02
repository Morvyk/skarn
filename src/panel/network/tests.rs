//! The Network button and popup of NB.0 (05 §5.5): visibility by config and by what the helper
//! says, the tooltip, the middle click, the placeholder states, the watch bit and `panel-toggle`.
//! NET.2 appends the list's tests below.

use std::time::Duration;

use skarn_ipc::{
    action::{Action, PanelPopupName},
    OutputRef,
};
use skarn_panel_proto::{
    common::{DomainSet, Unavailable},
    panel::{Domain, Object, Req, Service, ServiceState, ToHelper, WatchSet},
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
        testkit::{Options, PanelHarness, OUT},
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
    // Always: there from the start, before the helper said a word, but never with enable off.
    let Some(mut h) = harness("[panel.network]\nshow_in_bar = \"always\"\n", false) else {
        return;
    };
    assert_eq!(h.anchor("network").1.label.as_deref(), Some("unavailable"));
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
    assert!(
        !next_watch(&mut h).contains(WatchSet::NETWORK),
        "closing stops them"
    );
    // Escape closes it too.
    h.click("network");
    assert!(next_watch(&mut h).contains(WatchSet::NETWORK));
    h.key("Escape");
    assert!(next_watch(&mut h).is_empty());
    assert!(!has(&mut h, "network:popup"));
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
    send_network(&mut h, vec![Object::NetStatus(fixtures_net::status_wifi_hardware_off())]);
    let at = h.anchor_point("network");
    h.click_at(at, MouseButton::Middle);
    h.turn();
    h.helper.nothing_for(Duration::from_millis(300));
}

#[test]
fn faces_and_tooltips_follow_the_status() {
    let mut world = world();
    world
        .services
        .insert(Service::Network, ServiceState::Ready);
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
    assert_eq!(network.face(&world), Face::Wifi);
    let tooltip = |network: &Network, world: &World| {
        network.tooltip(&world.cx(fixtures::OUTPUT, None), NETWORK).unwrap()
    };
    assert_eq!(tooltip(&network, &world), "Network\nMiddle-click: turn Wi-Fi off/on");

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
    assert_eq!(tooltip(&network, &world), "Network");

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

    // The service is not ready: unavailable, and its own tooltip.
    world.services.insert(Service::Network, ServiceState::Disabled);
    assert_eq!(network.face(&world), Face::Unavailable);
    assert_eq!(tooltip(&network, &world), "Network unavailable");
    assert_ne!(Face::Unavailable.glyph(), Face::Wifi.glyph());
}
