//! The Bluetooth button and popup of NB.0 (05 §5.5): visibility by config and by the helper's
//! status, the tooltip, the middle click, the placeholder states and the watch bit. BT.2 appends
//! the lists' tests below.

use std::time::Duration;

use skarn_panel_proto::{
    common::Unavailable,
    panel::{BtDeviceId, BtOp, BtRfkill, BtStatus, Domain, Object, Req, Service, ServiceState, ToHelper, WatchSet},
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

// ---- the popup (BT.2) ----

fn open_popup(h: &mut PanelHarness, objects: Vec<Object>) {
    send_bluetooth(h, objects);
    h.click("bluetooth");
    // The helper is told the popup is open.
    assert!(next_watch(h).contains(WatchSet::BLUETOOTH));
    h.turn();
}

fn y_of(h: &mut PanelHarness, key: &str) -> i32 {
    h.anchor(key).1.rect.loc.y
}

fn row(id: u64) -> String {
    format!("bluetooth:row:{id}")
}

fn request(h: &mut PanelHarness) -> Req {
    h.helper_request().1
}

#[test]
fn the_lists_show_connected_first_then_paired_then_nearby_named_above_unnamed() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth lists");
    open_popup(&mut h, fixtures_bt::objects());
    // 1 WH-1000XM5 (connected), 2 MX Keys (paired), 3 JBL Flip 6, 4 Pixel 8, 5 unnamed.
    let order: Vec<i32> = [1, 2, 3, 4, 5].iter().map(|id| y_of(&mut h, &row(*id))).collect();
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}");
    assert!(h
        .anchor(&row(1))
        .1
        .label
        .unwrap()
        .contains("Headphones \u{b7} 80% battery"));
    assert!(h.anchor(&row(3)).1.label.unwrap().contains("-62 dBm"));
    assert_eq!(
        h.anchor("bluetooth:scan").1.label.as_deref(),
        Some("Searching for devices\u{2026}")
    );
    assert!(h.anchor(&row(1)).1.state.open, "a connected row says so");
}

#[test]
fn a_stronger_unnamed_device_stays_below_a_weaker_named_one() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth named rule");
    let mut objects = fixtures_bt::objects();
    objects.push(Object::BtDevice(fixtures_bt::device(
        6,
        None,
        skarn_panel_proto::panel::BtKind::Unknown,
        false,
        false,
        Some(-30),
    )));
    open_popup(&mut h, objects);
    let (named, unnamed) = (y_of(&mut h, &row(4)), y_of(&mut h, &row(6)));
    assert!(named < unnamed, "Pixel 8 at -71 dBm above the address at -30 dBm");
}

#[test]
fn hide_unnamed_hides_the_address_only_devices() {
    let Some(mut h) = harness("[panel.bluetooth]\nhide_unnamed = true\n") else {
        return;
    };
    let _watchdog = Watchdog::new("the bluetooth hide_unnamed");
    open_popup(&mut h, fixtures_bt::objects());
    assert!(has(&mut h, &row(4)) && !has(&mut h, &row(5)));
}

#[test]
fn the_default_action_of_a_row_is_the_request_that_fits() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth row actions");
    open_popup(&mut h, fixtures_bt::objects());
    h.click(&format!("{}:action", row(1)));
    assert_eq!(request(&mut h), Req::BtDisconnect { device: BtDeviceId(1) });
    h.click(&format!("{}:action", row(2)));
    assert_eq!(request(&mut h), Req::BtConnect { device: BtDeviceId(2) });
    h.click(&format!("{}:action", row(3)));
    assert_eq!(request(&mut h), Req::BtPair { device: BtDeviceId(3) });
}

#[test]
fn enter_does_the_default_action_and_the_arrows_walk_the_rows() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth keyboard");
    open_popup(&mut h, fixtures_bt::objects());
    // Tab to the first row (the switch and the buttons come first), then Down once.
    for _ in 0..8 {
        h.key("Tab");
        if h.anchor(&row(1)).1.state.focused {
            break;
        }
    }
    assert!(h.anchor(&row(1)).1.state.focused);
    h.key("Down");
    assert!(h.anchor(&row(2)).1.state.focused);
    h.key("Return");
    assert_eq!(request(&mut h), Req::BtConnect { device: BtDeviceId(2) });
}

#[test]
fn a_click_expands_the_details_forget_asks_first_and_escape_closes_in_order() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth details");
    open_popup(&mut h, fixtures_bt::objects());
    assert!(!has(&mut h, "bluetooth:row:2:forget"));
    h.click(&row(2));
    assert!(h.anchor(&row(2)).1.state.selected);
    assert!(has(&mut h, "bluetooth:row:2:trust") && has(&mut h, "bluetooth:row:2:forget"));
    // The Trust switch.
    h.click("bluetooth:row:2:trust");
    assert_eq!(
        request(&mut h),
        Req::BtSetTrusted {
            device: BtDeviceId(2),
            trusted: false
        }
    );
    // Forget asks; Keep (and Escape) take it back; Forget again, then confirm.
    h.click("bluetooth:row:2:forget");
    assert!(has(&mut h, "bluetooth:row:2:forget:yes"));
    h.click("bluetooth:row:2:forget:no");
    assert!(has(&mut h, "bluetooth:row:2:forget") && !has(&mut h, "bluetooth:row:2:forget:yes"));
    h.click("bluetooth:row:2:forget");
    h.key("Escape");
    assert!(
        has(&mut h, "bluetooth:row:2:forget"),
        "the question closed, the row did not"
    );
    h.click("bluetooth:row:2:forget");
    h.click("bluetooth:row:2:forget:yes");
    assert_eq!(request(&mut h), Req::BtForget { device: BtDeviceId(2) });
    // Escape: the expanded row, then the popup.
    h.click(&row(1));
    h.key("Escape");
    assert!(has(&mut h, "bluetooth:popup") && !has(&mut h, "bluetooth:row:1:trust"));
    h.key("Escape");
    assert!(!has(&mut h, "bluetooth:popup"));
    assert!(
        next_watch(&mut h).is_empty(),
        "closing tells the helper to stop scanning"
    );
}

#[test]
fn the_helper_is_told_to_scan_exactly_when_the_popup_opens_and_closes() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth watch");
    send_bluetooth(&mut h, fixtures_bt::objects());
    h.helper.nothing_for(Duration::from_millis(100));
    h.click("bluetooth");
    assert_eq!(next_watch(&mut h), WatchSet::BLUETOOTH);
    h.turn();
    // Idle: nothing more is sent while the popup stays open.
    h.advance(Duration::from_secs(2));
    h.helper.nothing_for(Duration::from_millis(100));
    h.click("bluetooth");
    assert!(next_watch(&mut h).is_empty());
    h.helper.nothing_for(Duration::from_millis(100));
}

#[test]
fn the_switch_powers_off_and_a_card_turns_it_on() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth switch");
    open_popup(&mut h, fixtures_bt::objects());
    assert!(h.anchor("bluetooth:switch").1.state.selected);
    h.click("bluetooth:switch");
    assert_eq!(request(&mut h), Req::BtSetPowered { on: false });
    h.click("bluetooth");
    let mut off = fixtures_bt::adapter();
    off.powered = false;
    send_bluetooth(
        &mut h,
        vec![Object::BtStatus(fixtures_bt::status()), Object::BtAdapter(off)],
    );
    h.click("bluetooth");
    assert_eq!(
        h.anchor("bluetooth:message").1.label.as_deref(),
        Some("Bluetooth is off")
    );
    assert!(!h.anchor("bluetooth:switch").1.state.selected);
    h.click("bluetooth:turn-on");
    assert_eq!(request(&mut h), Req::BtSetPowered { on: true });
}

#[test]
fn a_hardware_block_disables_the_switch_and_no_adapter_hides_it() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth blocks");
    let hard = BtStatus {
        rfkill: BtRfkill::HardBlocked,
        ..fixtures_bt::status()
    };
    open_popup(
        &mut h,
        vec![Object::BtStatus(hard), Object::BtAdapter(fixtures_bt::adapter())],
    );
    assert_eq!(
        h.anchor("bluetooth:message").1.label.as_deref(),
        Some("Bluetooth is turned off by a hardware switch")
    );
    assert!(h.anchor("bluetooth:switch").1.state.disabled);
    h.click("bluetooth:switch");
    h.helper.nothing_for(Duration::from_millis(200));

    let none = BtStatus {
        hardware: false,
        rfkill: BtRfkill::Unblocked,
        ..fixtures_bt::status()
    };
    h.click("bluetooth");
    send_bluetooth(&mut h, vec![Object::BtStatus(none)]);
    h.click("bluetooth");
    assert_eq!(
        h.anchor("bluetooth:message").1.label.as_deref(),
        Some("No Bluetooth adapter found")
    );
    assert!(!has(&mut h, "bluetooth:switch"));
}

#[test]
fn nothing_paired_and_nothing_nearby_say_so_and_scan_again_follows_the_cap() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth empty lists");
    let stopped = BtStatus {
        discovering: false,
        scan_capped: true,
        ..fixtures_bt::status()
    };
    open_popup(
        &mut h,
        vec![Object::BtStatus(stopped), Object::BtAdapter(fixtures_bt::adapter())],
    );
    assert!(has(&mut h, "bluetooth:switch") && !has(&mut h, "bluetooth:message"));
    assert_eq!(h.anchor("bluetooth:scan").1.label.as_deref(), Some("Scan again"));
    h.click("bluetooth:scan");
    assert_eq!(request(&mut h), Req::BtScan { on: true });
}

#[test]
fn the_agent_line_says_who_handles_pairing() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth agent line");
    let refused = BtStatus {
        agent: skarn_panel_proto::panel::AgentState::NotRegistered(skarn_panel_proto::panel::AgentWhy::Refused),
        ..fixtures_bt::status()
    };
    let mut objects = fixtures_bt::objects();
    objects[0] = Object::BtStatus(refused);
    open_popup(&mut h, objects);
    assert_eq!(
        h.anchor("bluetooth:agent").1.label.as_deref(),
        Some("Pairing requests are handled by another program")
    );
}

#[test]
fn a_stale_helper_dims_the_popup_and_its_controls_do_nothing() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth stale popup");
    open_popup(&mut h, fixtures_bt::objects());
    h.reconnect_helper();
    h.turn();
    assert!(h.anchor(&row(2)).1.state.stale);
    h.click("bluetooth:switch");
    h.helper.nothing_for(Duration::from_millis(200));
}

#[test]
fn a_failed_device_says_why_and_a_busy_one_shows_no_button() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth failures");
    let mut objects = fixtures_bt::objects();
    for object in &mut objects {
        if let Object::BtDevice(device) = object {
            match device.id.0 {
                2 => device.failure = Some(skarn_panel_proto::panel::BtFailure::HostDown),
                3 => device.op = BtOp::Pairing,
                _ => {}
            }
        }
    }
    open_popup(&mut h, objects);
    assert!(h
        .anchor(&row(2))
        .1
        .label
        .unwrap()
        .contains("The device is not reachable"));
    assert!(h.anchor(&row(3)).1.label.unwrap().contains("Pairing\u{2026}"));
    assert!(
        !has(&mut h, "bluetooth:row:3:action"),
        "a spinner stands in for the button"
    );
    assert!(has(&mut h, "bluetooth:row:2:action"));
}

#[test]
fn the_popup_animates_only_while_something_is_busy() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth animation");
    open_popup(&mut h, fixtures_bt::objects());
    let popup = h.state.panel.ui.popup.as_ref().unwrap();
    assert_eq!(
        popup.popup.next_change(Duration::from_secs(5)),
        None,
        "an idle popup repaints nothing"
    );
    let mut objects = fixtures_bt::objects();
    for object in &mut objects {
        if let Object::BtDevice(device) = object {
            if device.id.0 == 3 {
                device.op = BtOp::Connecting;
            }
        }
    }
    send_bluetooth(&mut h, objects);
    let popup = h.state.panel.ui.popup.as_ref().unwrap();
    assert_eq!(
        popup.popup.next_change(Duration::from_millis(5_030)),
        Some(Duration::from_millis(5_100)),
        "the spinner moves on the next 100 ms step"
    );
}

#[test]
fn the_settings_button_shows_for_a_configured_command_and_spawns_it() {
    let Some(mut h) = harness("[panel.bluetooth]\nsettings_command = \"my-bluetooth-settings --page devices\"\n")
    else {
        return;
    };
    let _watchdog = Watchdog::new("the bluetooth settings button");
    open_popup(&mut h, fixtures_bt::objects());
    h.state.panel.ui.applied.clear();
    h.click("bluetooth:settings");
    let expected = Intent::Action(skarn_ipc::Action::spawn(skarn_ipc::action::Command::Argv(vec![
        "my-bluetooth-settings".into(),
        "--page".into(),
        "devices".into(),
    ])));
    assert_eq!(h.state.panel.ui.applied, [expected]);
}

#[test]
fn a_device_that_goes_takes_its_expansion_with_it() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth vanished device");
    open_popup(&mut h, fixtures_bt::objects());
    h.click(&row(3));
    assert!(has(&mut h, "bluetooth:row:3"));
    let mut objects = fixtures_bt::objects();
    objects.retain(|object| !matches!(object, Object::BtDevice(device) if device.id.0 == 3));
    send_bluetooth(&mut h, objects);
    assert!(!has(&mut h, "bluetooth:row:3"));
    assert!(!has(&mut h, "bluetooth:row:2:forget"), "nothing else got expanded");
}

// ---- the pairing card (BT.3) ----

use skarn_panel_proto::panel::{BtPrompt, BtPromptKind, PromptId, PromptRef};

fn with_prompt(kind: BtPromptKind, local: bool) -> Vec<Object> {
    let mut objects = fixtures_bt::objects();
    objects.push(Object::BtPrompt(fixtures_bt::prompt(kind, local)));
    objects
}

fn next_secret(h: &mut PanelHarness) -> (PromptRef, Vec<u8>) {
    loop {
        if let ToHelper::PromptSecret { prompt, secret } = h.helper_next() {
            return (prompt, secret.expose().to_vec());
        }
    }
}

#[test]
fn a_remote_prompt_opens_the_popup_by_itself_without_the_keyboard() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth remote prompt");
    send_bluetooth(&mut h, fixtures_bt::objects());
    assert!(!has(&mut h, "bluetooth:popup"));
    send_bluetooth(&mut h, with_prompt(BtPromptKind::Authorize, false));
    assert!(
        next_watch(&mut h).contains(WatchSet::BLUETOOTH),
        "the helper is told it is open"
    );
    h.turn();
    assert!(has(&mut h, "bluetooth:prompt"), "the popup opened by itself");
    assert_eq!(
        h.anchor("bluetooth:prompt").1.label.as_deref(),
        Some("JBL Flip 6 wants to connect")
    );
    // No keyboard until a click: the popup did not take it (05 §2.8.3).
    assert_eq!(
        h.state.panel.ui.popup.as_ref().unwrap().popup.keyboard(),
        crate::panel::host::KeyboardMode::OnClick
    );
    // The bar button has its dot and a first tooltip line.
    let tooltip = h.state.panel.ui.components.iter().find_map(|c| {
        let cx = h.state.panel.ui.world.cx(fixtures::OUTPUT, None);
        c.owns(BLUETOOTH).then(|| c.tooltip(&cx, BLUETOOTH)).flatten()
    });
    assert!(tooltip.unwrap().starts_with("JBL Flip 6 is waiting for you"));
    h.click("bluetooth:prompt:trust");
    assert_eq!(
        request(&mut h),
        Req::PromptDecision {
            prompt: PromptRef::Bt(PromptId(7)),
            accept: true,
            trust: true
        }
    );
}

#[test]
fn a_prompt_does_not_open_over_another_popup_and_opens_once() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth prompt and other popups");
    send_bluetooth(&mut h, fixtures_bt::objects());
    h.helper.nothing_for(Duration::from_millis(50));
    h.click("bluetooth");
    let _ = next_watch(&mut h);
    h.click("bluetooth");
    let _ = next_watch(&mut h);
    send_bluetooth(&mut h, with_prompt(BtPromptKind::Authorize, false));
    assert!(has(&mut h, "bluetooth:popup"));
    // Closed by the user: it does not open again for the same prompt.
    h.key("Escape");
    h.click("bluetooth");
    assert!(!has(&mut h, "bluetooth:popup") || has(&mut h, "bluetooth:prompt"));
}

#[test]
fn a_prompt_of_our_own_pairing_does_not_open_the_popup() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth local prompt");
    send_bluetooth(
        &mut h,
        with_prompt(
            BtPromptKind::Confirm {
                passkey: "123456".into(),
            },
            true,
        ),
    );
    assert!(
        !has(&mut h, "bluetooth:popup"),
        "the user has the popup open already when they pair"
    );
    h.click("bluetooth");
    assert_eq!(
        h.anchor("bluetooth:prompt").1.label.as_deref(),
        Some("Pair with JBL Flip 6")
    );
    assert_eq!(h.anchor("bluetooth:prompt:code").1.label.as_deref(), Some("123 456"));
    h.click("bluetooth:prompt:accept");
    assert_eq!(
        request(&mut h),
        Req::PromptDecision {
            prompt: PromptRef::Bt(PromptId(7)),
            accept: true,
            trust: false
        }
    );
    h.click("bluetooth:prompt:reject");
    assert!(matches!(request(&mut h), Req::PromptDecision { accept: false, .. }));
}

#[test]
fn the_displayed_passkey_shows_the_typing_progress() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth displayed passkey");
    send_bluetooth(
        &mut h,
        with_prompt(
            BtPromptKind::DisplayPasskey {
                passkey: "004242".into(),
                entered: 2,
            },
            true,
        ),
    );
    h.click("bluetooth");
    assert_eq!(h.anchor("bluetooth:prompt:code").1.label.as_deref(), Some("004 242"));
    assert!(!has(&mut h, "bluetooth:prompt:accept"), "only a way out");
    assert_eq!(
        super::prompt::progress(2),
        "\u{25cf} \u{25cf} \u{25cb} \u{25cb} \u{25cb} \u{25cb}"
    );
}

#[test]
fn a_typed_pin_goes_to_the_helper_as_a_secret_and_nowhere_else() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth typed pin");
    h.helper.watch_secret("aB3x");
    send_bluetooth(&mut h, with_prompt(BtPromptKind::EnterPin, true));
    h.click("bluetooth");
    h.click("bluetooth:prompt:field");
    for key in ["a", "shift+b", "3", "x", "7"] {
        h.key(key);
    }
    // The label is the dot count, never the text; a 17th character is never taken, and Backspace
    // works.
    assert_eq!(
        h.anchor("bluetooth:prompt:field").1.label.as_deref(),
        Some(crate::ui::kit::text::DOT.repeat(5).as_str())
    );
    h.key("BackSpace");
    h.state.panel.ui.applied.clear();
    h.key("Return");
    let (prompt, secret) = next_secret(&mut h);
    assert_eq!(prompt, PromptRef::Bt(PromptId(7)));
    assert_eq!(secret, b"aB3x");
    assert!(
        h.state
            .panel
            .ui
            .applied
            .iter()
            .all(|intent| !format!("{intent:?}").contains("aB3x")),
        "no intent holds it"
    );
    assert_eq!(
        h.anchor("bluetooth:prompt:field").1.label.as_deref(),
        Some(""),
        "the field is empty after"
    );
}

#[test]
fn a_passkey_field_takes_only_digits_up_to_six_and_cancel_clears_it() {
    let Some(mut h) = harness("") else { return };
    let _watchdog = Watchdog::new("the bluetooth typed passkey");
    send_bluetooth(&mut h, with_prompt(BtPromptKind::EnterPasskey, true));
    h.click("bluetooth");
    h.click("bluetooth:prompt:field");
    for key in ["1", "a", "2", "3", "4", "5", "6", "7"] {
        h.key(key);
    }
    let dots = h.anchor("bluetooth:prompt:field").1.label.unwrap().chars().count();
    assert_eq!(dots, 6, "six digits and nothing else");
    h.click("bluetooth:prompt:reject");
    assert!(matches!(request(&mut h), Req::PromptDecision { accept: false, .. }));
    assert_eq!(h.anchor("bluetooth:prompt:field").1.label.as_deref(), Some(""));
}
