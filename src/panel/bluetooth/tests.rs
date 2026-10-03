//! The Bluetooth button and popup of NB.0 (05 §5.5): visibility by config and by the helper's
//! status, the tooltip, the middle click, the placeholder states and the watch bit. BT.2 appends
//! the lists' tests below.

use std::time::Duration;

use skarn_panel_proto::{
    common::Unavailable,
    panel::{BtRfkill, BtStatus, Domain, Object, Req, Service, ServiceState, ToHelper, WatchSet},
};

use super::*;
use crate::{
    config::parse,
    input::seat_tests::Watchdog,
    panel::{
        component::World,
        core::model::Staged,
        fixtures, fixtures_bt,
        host::MouseButton,
        testkit::{Options, PanelHarness},
        theme::PanelTheme,
    },
};

fn harness(config: &str) -> Option<PanelHarness> {
    let mut services = Options::default().services;
    services.extend([Service::Network, Service::Bluetooth]);
    PanelHarness::with(Options {
        config: parse(config).unwrap(),
        services,
        ..Options::default()
    })
}

fn send_bluetooth(h: &mut PanelHarness, objects: Vec<Object>) {
    h.helper.snapshot(Domain::Bluetooth, objects);
    h.helper.done();
    h.turn_until("the bluetooth domain", |state| {
        state.panel.core.model.domain(Domain::Bluetooth).synced
    });
    h.turn();
}

fn has(h: &mut PanelHarness, key: &str) -> bool {
    h.anchors().iter().any(|(_, anchor)| anchor.key == key)
}

fn next_watch(h: &mut PanelHarness) -> WatchSet {
    loop {
        if let ToHelper::Watch(watch) = h.helper_next() {
            return watch;
        }
    }
}

fn model_of(objects: Vec<Object>) -> PanelModel {
    let mut model = PanelModel::default();
    model.stage(Staged::Snapshot(Domain::Bluetooth)).unwrap();
    for object in objects {
        model.stage(Staged::Upsert(object)).unwrap();
    }
    model.apply_done().unwrap();
    model
}

#[test]
fn auto_shows_the_button_only_where_there_is_bluetooth() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth button");
    assert!(!has(&mut h, "bluetooth"), "no status: no hardware known");
    send_bluetooth(
        &mut h,
        vec![Object::BtStatus(BtStatus {
            hardware: false,
            rfkill: BtRfkill::Unknown,
            ..fixtures_bt::status()
        })],
    );
    assert!(!has(&mut h, "bluetooth"), "a desktop without Bluetooth has no icon");
    send_bluetooth(&mut h, fixtures_bt::objects());
    assert_eq!(h.anchor("bluetooth").1.label.as_deref(), Some("connected"));
    // An rfkill switch alone is enough.
    send_bluetooth(
        &mut h,
        vec![Object::BtStatus(BtStatus {
            hardware: false,
            ..fixtures_bt::status()
        })],
    );
    assert!(has(&mut h, "bluetooth"));
}

#[test]
fn show_in_bar_and_enable_decide_the_button() {
    for config in [
        "[panel.bluetooth]\nshow_in_bar = \"never\"\n",
        "[panel.bluetooth]\nenable = false\n",
    ] {
        let Some(mut h) = harness(config) else { return };
        send_bluetooth(&mut h, fixtures_bt::objects());
        assert!(!has(&mut h, "bluetooth"), "{config}");
    }
    let Some(mut h) = harness("[panel.bluetooth]\nshow_in_bar = \"always\"\n") else {
        return;
    };
    assert_eq!(h.anchor("bluetooth").1.label.as_deref(), Some("unavailable"));
}

#[test]
fn the_popup_says_why_it_cannot_help_scans_only_while_open() {
    let Some(mut h) = harness("[panel.bluetooth]\nshow_in_bar = \"always\"\n") else {
        return;
    };
    let _watchdog = Watchdog::new("the bluetooth popup");
    h.helper.status(Service::Bluetooth, fixtures_bt::not_running());
    h.helper.done();
    h.turn_until("the state", |s| {
        s.panel.core.services.get(&Service::Bluetooth) == Some(&fixtures_bt::not_running())
    });
    h.click("bluetooth");
    assert!(next_watch(&mut h).contains(WatchSet::BLUETOOTH));
    let message = h.anchor("bluetooth:message").1;
    assert_eq!(message.label.as_deref(), Some("The Bluetooth service is not running"));
    h.state.panel.ui.applied.clear();
    h.click("bluetooth:copy");
    assert_eq!(
        h.state.panel.ui.applied,
        [Intent::CopyText("systemctl enable --now bluetooth".to_owned())]
    );
    h.click("bluetooth");
    assert!(next_watch(&mut h).is_empty());
    let _ = Unavailable::NotRunning;
}

#[test]
fn a_middle_click_powers_the_adapters_unless_a_switch_forbids_it() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth middle click");
    send_bluetooth(&mut h, fixtures_bt::objects());
    let at = h.anchor_point("bluetooth");
    h.click_at(at, MouseButton::Middle);
    assert_eq!(h.helper_request().1, Req::BtSetPowered { on: false });

    let mut off = fixtures_bt::adapter();
    off.powered = false;
    send_bluetooth(
        &mut h,
        vec![Object::BtStatus(fixtures_bt::status()), Object::BtAdapter(off)],
    );
    let at = h.anchor_point("bluetooth");
    h.click_at(at, MouseButton::Middle);
    assert_eq!(h.helper_request().1, Req::BtSetPowered { on: true });

    let hard = BtStatus {
        rfkill: BtRfkill::HardBlocked,
        ..fixtures_bt::status()
    };
    send_bluetooth(
        &mut h,
        vec![Object::BtStatus(hard), Object::BtAdapter(fixtures_bt::adapter())],
    );
    let at = h.anchor_point("bluetooth");
    h.click_at(at, MouseButton::Middle);
    h.turn();
    h.helper.nothing_for(Duration::from_millis(300));
}

#[test]
fn faces_and_tooltips_follow_the_status() {
    let mut world = World::new(PanelTheme::default(), Default::default());
    world.desk = fixtures::desk();
    world.services.insert(Service::Bluetooth, ServiceState::Ready);
    world.changed = skarn_panel_proto::common::DomainSet::BLUETOOTH;
    let mut bluetooth = Bluetooth::default();
    let tooltip = |b: &Bluetooth, w: &World| b.tooltip(&w.cx(fixtures::OUTPUT, None), BLUETOOTH).unwrap();
    assert_eq!(bluetooth.face(&world), Face::Unavailable);

    bluetooth.model_changed(&fixtures_bt::model(), &world);
    assert_eq!(bluetooth.face(&world), Face::Connected);
    assert_eq!(
        tooltip(&bluetooth, &world),
        "Bluetooth\nWH-1000XM5 connected (80%)\nMiddle-click: turn Bluetooth off/on"
    );

    let mut idle = fixtures_bt::objects();
    idle.retain(|o| !matches!(o, Object::BtDevice(_)));
    bluetooth.model_changed(&model_of(idle), &world);
    assert_eq!(bluetooth.face(&world), Face::On);
    assert!(tooltip(&bluetooth, &world).contains("No connected devices"));

    let blocked = BtStatus {
        rfkill: BtRfkill::SoftBlocked,
        ..fixtures_bt::status()
    };
    bluetooth.model_changed(&model_of(vec![Object::BtStatus(blocked)]), &world);
    assert_eq!(bluetooth.face(&world), Face::Off);
    assert!(tooltip(&bluetooth, &world).contains("No adapter"));
    assert_ne!(Face::Off.glyph(), Face::On.glyph());
}
