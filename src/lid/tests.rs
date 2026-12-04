//! The lid on a whole headless compositor (the seat harness made headless), whose outputs take
//! any name: `eDP-1` is the laptop's own screen, `DP-1` a monitor plugged into it. What is
//! under test is which outputs exist as the lid, the monitors and the configuration change, and
//! when an action runs. The compositor tests need a render node Skarn can render on; without
//! one they print why and pass.

use std::time::{Duration, Instant};

use super::*;
use crate::{
    backend::headless::{headless_for_tests, HeadlessOutputSpec},
    config::{parse, Config},
    input::seat_tests::{Harness, Watchdog},
};

#[test]
fn the_laptops_own_screen_is_told_by_its_connector() {
    for name in ["eDP-1", "eDP-2", "LVDS-1", "DSI-1"] {
        assert!(is_internal(name), "{name}");
    }
    for name in ["DP-1", "HDMI-A-1", "DVI-D-1", "VGA-1", "HEADLESS-1", "Virtual-1", "eDP", "DP-eDP-1"] {
        assert!(!is_internal(name), "{name}");
    }
}

#[test]
fn the_kernel_is_asked_whether_a_lid_is_closed() {
    let dir = std::env::temp_dir().join(format!("skarn-test-lid-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // No lid at all.
    assert_eq!(read_acpi(&dir), None);
    std::fs::create_dir_all(&dir).unwrap();
    assert_eq!(read_acpi(&dir), None);
    let lid = |name: &str, state: &str| {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(dir.join(name).join("state"), state).unwrap();
    };
    lid("LID0", "state:      open\n");
    assert_eq!(read_acpi(&dir), Some(false));
    lid("LID0", "state:      closed\n");
    assert_eq!(read_acpi(&dir), Some(true));
    // One closed lid among several is a closed lid; a directory without a state says nothing.
    lid("LID1", "state:      open\n");
    assert_eq!(read_acpi(&dir), Some(true));
    lid("LID0", "state:      open\n");
    std::fs::create_dir_all(dir.join("LID2")).unwrap();
    assert_eq!(read_acpi(&dir), Some(false));
    lid("LID1", "who knows\n");
    lid("LID0", "who knows\n");
    assert_eq!(read_acpi(&dir), None);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_table_reads_as_written_and_refuses_what_a_binding_cannot_run() {
    let config = Config::default().lid;
    assert_eq!(config, LidConfig::default());
    assert!(config.disable_internal && config.on_close.is_none() && config.on_open.is_none());
    assert_eq!(config.describe(), "disable_internal=true on_close=(nothing) on_open=(nothing)");

    let config = parse("[lid]\ndisable_internal = false\non_close = \"lock\"\non_open = { spawn = \"true\" }\n")
        .unwrap()
        .lid;
    assert!(!config.disable_internal);
    assert_eq!(config.on_close.as_ref().map(|action| action.name()), Some("lock"));
    assert_eq!(config.on_open.as_ref().map(|action| action.name()), Some("spawn"));
    assert_eq!(config.describe(), "disable_internal=false on_close=lock on_open=spawn");

    let error = parse("[lid]\non_close = \"move-window-interactive\"\n").unwrap_err();
    assert!(error.contains("on_close") && error.contains("pointer"), "{error}");
    let error = parse("[lid]\non_open = { type = \"hello\" }\n").unwrap_err();
    assert!(error.contains("on_open"), "{error}");
    assert!(parse("[lid]\non_close = \"no-such-action\"\n").is_err());
    assert!(parse("[lid]\nsuspend = true\n").is_err());
}

/// A headless compositor with `config`.
fn compositor(config: &str) -> Option<Harness> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    harness.state.config = parse(config).unwrap();
    Some(harness)
}

/// Plugs a monitor in.
fn plug(harness: &mut Harness, name: &str) {
    let spec = HeadlessOutputSpec::parse(&format!("{name}=320x240@60")).unwrap();
    harness.state.add_headless_output(&spec).expect("the output is added");
}

/// The outputs that are on, by name.
fn outputs(harness: &Harness) -> Vec<String> {
    let mut names: Vec<String> = harness.state.space.outputs().map(|output| output.name()).collect();
    names.sort();
    names
}

/// A few turns of the event loop: what was put off until the outputs settled happens.
fn settle(harness: &mut Harness) {
    let until = Instant::now() + Duration::from_millis(40);
    while Instant::now() < until {
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
            .expect("the event loop dispatches");
        harness.state.display_handle.flush_clients().expect("the clients are flushed");
    }
}

#[test]
fn a_closed_lid_switches_the_laptops_screen_off_while_another_monitor_is_on() {
    let _watchdog = Watchdog::new("a_closed_lid_switches_the_laptops_screen_off_while_another_monitor_is_on");
    let Some(mut harness) = compositor("") else {
        return;
    };
    plug(&mut harness, "eDP-1");
    plug(&mut harness, "DP-1");
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1", "eDP-1"], "a lid nobody heard of is an open one");

    harness.state.lid_switch(true);
    assert_eq!(outputs(&harness), ["DP-1"]);
    assert!(harness.state.lid_hides("eDP-1") && !harness.state.lid_hides("DP-1"));
    // What the configuration says of it is unchanged: the settings show that.
    assert!(harness.state.output_config("eDP-1").enabled);
    assert!(!harness.state.output_config_live("eDP-1").enabled);
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);

    // A reload leaves it off.
    let config = harness.state.config.clone();
    harness.state.apply_config(&config);
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);

    harness.state.lid_switch(false);
    assert_eq!(outputs(&harness), ["DP-1", "eDP-1"]);
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1", "eDP-1"]);
}

#[test]
fn the_session_is_never_left_without_a_screen() {
    let _watchdog = Watchdog::new("the_session_is_never_left_without_a_screen");
    let Some(mut harness) = compositor("") else {
        return;
    };
    plug(&mut harness, "eDP-1");
    settle(&mut harness);

    // Closed with nothing else to show the session: it stays on.
    harness.state.lid_switch(true);
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["eDP-1"]);

    // A monitor is plugged in behind the closed lid: once it is on, the laptop's screen goes.
    plug(&mut harness, "DP-1");
    assert_eq!(outputs(&harness), ["DP-1", "eDP-1"], "not in the middle of the monitor's arrival");
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);

    // A second one changes nothing.
    plug(&mut harness, "HDMI-A-1");
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1", "HDMI-A-1"]);
    harness.state.remove_headless_output("HDMI-A-1").unwrap();
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);

    // The last other monitor is unplugged: the laptop's screen is back, lid closed or not.
    harness.state.remove_headless_output("DP-1").unwrap();
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["eDP-1"]);

    // The same when the last other monitor is switched off in the configuration.
    plug(&mut harness, "DP-1");
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);
    let config = parse("[outputs.\"DP-1\"]\nenabled = false\n").unwrap();
    harness.state.apply_config(&config);
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["eDP-1"]);
    harness.state.apply_config(&Config::without_panel());
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);
}

#[test]
fn the_laptops_screen_follows_its_own_configuration_too() {
    let _watchdog = Watchdog::new("the_laptops_screen_follows_its_own_configuration_too");
    let Some(mut harness) = compositor("[lid]\ndisable_internal = false\n") else {
        return;
    };
    plug(&mut harness, "eDP-1");
    plug(&mut harness, "DP-1");
    harness.state.lid_switch(true);
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1", "eDP-1"], "disable_internal = false: the lid changes nothing");

    // Switched on by a reload while the lid is closed.
    harness.state.apply_config(&parse("").unwrap());
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);
    // And off again.
    harness.state.apply_config(&parse("[lid]\ndisable_internal = false\n").unwrap());
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1", "eDP-1"]);

    // A laptop screen its configuration disables is not brought back by the lid opening.
    harness.state.apply_config(&parse("[outputs.\"eDP-1\"]\nenabled = false\n").unwrap());
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);
    harness.state.lid_switch(false);
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);
    harness.state.lid_switch(true);
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);
}

#[test]
fn a_lid_that_was_closed_all_along_is_learnt_from_the_kernel_without_running_anything() {
    let _watchdog = Watchdog::new("a_lid_that_was_closed_all_along_is_learnt_from_the_kernel_without_running_anything");
    let Some(mut harness) = compositor("[lid]\non_close = \"exit\"\non_open = \"exit\"\n") else {
        return;
    };
    // As the session starts: the lid is read before the monitors are found.
    harness.state.lid_sync(None);
    assert_eq!(harness.state.lid.closed, None);
    harness.state.lid_sync(Some(true));
    plug(&mut harness, "eDP-1");
    plug(&mut harness, "DP-1");
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1"]);
    assert!(harness.state.running, "no action for a lid that did not move");
    // libinput tells of the closed lid as well, on machines whose switch it trusts: nothing new.
    harness.state.lid_switch(true);
    assert!(harness.state.running);

    // Opened while another virtual terminal had the screen.
    harness.state.lid_sync(Some(false));
    settle(&mut harness);
    assert_eq!(outputs(&harness), ["DP-1", "eDP-1"]);
    assert!(harness.state.running);
    // Nothing the kernel could say changes what is known.
    harness.state.lid_sync(None);
    assert_eq!(harness.state.lid.closed, Some(false));
}

#[test]
fn the_lids_actions_run_when_it_moves() {
    let _watchdog = Watchdog::new("the_lids_actions_run_when_it_moves");
    let Some(mut harness) = Harness::new() else {
        return;
    };
    harness.add_output("eDP-1", (1920, 1080), (0, 0));
    harness.state.config = parse("[lid]\non_close = \"exit\"\n").unwrap();
    assert!(harness.state.running);
    harness.state.lid_switch(true);
    assert!(!harness.state.running, "on_close ran");
    // The same state again is no event.
    harness.state.running = true;
    harness.state.lid_switch(true);
    assert!(harness.state.running);
    // Nothing is set for the lid opening.
    harness.state.lid_switch(false);
    assert!(harness.state.running);

    harness.state.config = parse("[lid]\non_open = \"exit\"\n").unwrap();
    harness.state.lid_switch(true);
    assert!(harness.state.running);
    harness.state.lid_switch(false);
    assert!(!harness.state.running, "on_open ran");
}
