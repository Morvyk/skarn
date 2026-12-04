//! Mirroring: the rule that says who mirrors whom and the fit of a picture on their own, and
//! mirrors on a whole headless compositor (the seat harness made headless), whose outputs take
//! any name: which outputs are screens of the session as monitors come, go and are configured,
//! what a mirror's frames hold, and that the output it shows is drawn as before. The compositor
//! tests need a render node Skarn can render on; without one they print why and pass.

use std::{
    os::unix::net::UnixStream,
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{ExportMem, Texture},
    },
    utils::{Rectangle, Size},
};
use wayland_client::{
    protocol::{
        wl_callback::WlCallback,
        wl_registry::{self, WlRegistry},
    },
    Connection, QueueHandle,
};

use super::*;
use crate::{
    backend::{
        apply::{OutputConfigPatch, OutputOverrides},
        headless::{headless_for_tests, HeadlessOutputSpec},
    },
    client::ClientRole,
    config::{parse, Action, Config},
    input::seat_tests::{Harness, Watchdog},
    ipc::actions::{ActionContext, ActionStart},
    power::{OutputPower, PowerCause},
};
use skarn_ipc::action::ConfigureOutput;

fn size(w: i32, h: i32) -> Size<i32, Physical> {
    (w, h).into()
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
    Rectangle::new((x, y).into(), (w, h).into())
}

#[test]
fn a_picture_fills_the_screen_or_leaves_black_bars() {
    // The screen's own shape: all of it, at any size.
    assert_eq!(fit(size(1920, 1080), size(1920, 1080)), rect(0, 0, 1920, 1080));
    assert_eq!(fit(size(3840, 2160), size(1920, 1080)), rect(0, 0, 1920, 1080));
    assert_eq!(fit(size(1280, 720), size(3840, 2160)), rect(0, 0, 3840, 2160));
    // A wider picture: bars above and below.
    assert_eq!(fit(size(3440, 1440), size(1920, 1080)), rect(0, 138, 1920, 804));
    assert_eq!(fit(size(1920, 1080), size(1600, 1200)), rect(0, 150, 1600, 900));
    // A narrower one: bars at the sides.
    assert_eq!(fit(size(1600, 1200), size(1920, 1080)), rect(240, 0, 1440, 1080));
    // A screen stood on end.
    assert_eq!(fit(size(1920, 1080), size(1080, 1920)), rect(0, 656, 1080, 608));
    assert_eq!(fit(size(1080, 1920), size(1920, 1080)), rect(656, 0, 608, 1080));
    // Never outside the screen and never nothing, however odd the sizes.
    for (picture, screen) in [
        (size(1, 10_000), size(7, 5)),
        (size(10_000, 1), size(7, 5)),
        (size(3, 2), size(1, 1)),
        (size(7680, 4320), size(1366, 768)),
        (size(1366, 768), size(7680, 4320)),
    ] {
        let placed = fit(picture, screen);
        assert!(placed.size.w >= 1 && placed.size.h >= 1, "{picture:?} on {screen:?}: {placed:?}");
        assert!(Rectangle::from_size(screen).contains_rect(placed), "{picture:?} on {screen:?}: {placed:?}");
        assert!(placed.size.w == screen.w || placed.size.h == screen.h, "{picture:?} on {screen:?}: {placed:?}");
    }
    // Nothing to fit: the screen.
    assert_eq!(fit(size(0, 0), size(800, 600)), rect(0, 0, 800, 600));
}

#[test]
fn an_output_mirrors_a_screen_that_is_on_and_never_a_mirror() {
    // What each output that is on asks for.
    fn asks<'a>(table: &'a [(&'a str, Option<&'a str>)]) -> impl Fn(&str) -> Option<Option<String>> + 'a {
        move |name| {
            table
                .iter()
                .find(|(output, _)| *output == name)
                .map(|(_, mirror)| mirror.map(str::to_owned))
        }
    }
    let table = [("DP-1", None), ("HDMI-A-1", Some("DP-1")), ("DP-2", None)];
    assert_eq!(source("HDMI-A-1", &asks(&table)), Some("DP-1".into()));
    assert_eq!(source("DP-1", &asks(&table)), None);
    assert_eq!(source("DP-2", &asks(&table)), None);
    // Not itself, not an output that is not on, and nothing while it is not on itself.
    assert_eq!(source("DP-1", &asks(&[("DP-1", Some("DP-1"))])), None);
    assert_eq!(source("HDMI-A-1", &asks(&[("HDMI-A-1", Some("DP-1"))])), None);
    assert_eq!(source("HDMI-A-1", &asks(&[("DP-1", None)])), None);
    // Two mirrors of one screen.
    let table = [("DP-1", None), ("HDMI-A-1", Some("DP-1")), ("DP-2", Some("DP-1"))];
    assert_eq!(source("HDMI-A-1", &asks(&table)), Some("DP-1".into()));
    assert_eq!(source("DP-2", &asks(&table)), Some("DP-1".into()));
    // No mirror of a mirror: the one that names a mirror is a screen.
    let table = [("DP-1", None), ("HDMI-A-1", Some("DP-1")), ("DP-2", Some("HDMI-A-1"))];
    assert_eq!(source("HDMI-A-1", &asks(&table)), Some("DP-1".into()));
    assert_eq!(source("DP-2", &asks(&table)), None);
    // An output that asks for one that is not on is a screen, and is not mirrored either: it
    // would be a mirror the moment that one comes.
    let table = [("DP-1", Some("DP-3")), ("HDMI-A-1", Some("DP-1"))];
    assert_eq!(source("DP-1", &asks(&table)), None);
    assert_eq!(source("HDMI-A-1", &asks(&table)), None);
    // Rings of any length: every output in one is a screen, so there always is one.
    for ring in [vec!["A", "B"], vec!["A", "B", "C"], vec!["A", "B", "C", "D", "E"]] {
        let table: Vec<(&str, Option<&str>)> = ring
            .iter()
            .enumerate()
            .map(|(index, name)| (*name, Some(ring[(index + 1) % ring.len()])))
            .collect();
        for name in &ring {
            assert_eq!(source(name, &asks(&table)), None, "{name} of {ring:?}");
        }
    }
}

#[test]
fn the_key_reads_as_written_and_configure_output_sets_and_ends_it() {
    assert_eq!(crate::config::OutputConfig::default().mirror, None);
    let config = parse("[outputs.\"HDMI-A-1\"]\nmirror = \"DP-1\"\n").unwrap();
    assert_eq!(config.outputs["HDMI-A-1"].mirror.as_deref(), Some("DP-1"));
    assert!(parse("[outputs.\"HDMI-A-1\"]\nmirror = 1\n").is_err());

    let action = |mirror: Option<&str>, clear: &[&str]| ConfigureOutput {
        output: "HDMI-A-1".into(),
        mirror: mirror.map(str::to_owned),
        clear: clear.iter().map(|key| (*key).to_owned()).collect(),
        ..Default::default()
    };
    let mut overrides = OutputOverrides::default();
    let patch = overrides.next("HDMI-A-1", &action(Some("DP-1"), &[])).unwrap();
    overrides.set("HDMI-A-1", patch);
    assert_eq!(overrides.effective(&Config::default(), "HDMI-A-1").mirror.as_deref(), Some("DP-1"));
    assert_eq!(overrides.effective(&Config::default(), "DP-1").mirror, None);
    // `clear` ends it, over the file's own too.
    let patch = overrides.next("HDMI-A-1", &action(None, &["mirror"])).unwrap();
    overrides.set("HDMI-A-1", patch);
    assert_eq!(overrides.effective(&config, "HDMI-A-1").mirror, None);
    // And a later one sets it again.
    let patch = overrides.next("HDMI-A-1", &action(Some("DP-2"), &[])).unwrap();
    overrides.set("HDMI-A-1", patch);
    assert_eq!(overrides.effective(&config, "HDMI-A-1").mirror.as_deref(), Some("DP-2"));

    // What cannot be: its own picture, no name, every output, set and cleared at once.
    for (mirror, clear) in [
        (Some("HDMI-A-1"), &[][..]),
        (Some(""), &[][..]),
        (Some("*"), &[][..]),
        (Some("DP-1"), &["mirror"][..]),
    ] {
        assert!(OutputConfigPatch::from_action(&action(mirror, clear)).is_err(), "{mirror:?} {clear:?}");
    }
}

/// A headless compositor with `config`, the panel off.
fn compositor(config: &str) -> Option<Harness> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    harness.state.config = configured(config);
    Some(harness)
}

/// `config` with the panel off.
fn configured(config: &str) -> Config {
    parse(&format!("[general]\npanel = false\n{config}")).unwrap()
}

/// Plugs a monitor in (`NAME=WxH@HZ[,hdr]`).
fn plug(harness: &mut Harness, spec: &str) {
    let spec = HeadlessOutputSpec::parse(spec).unwrap();
    harness.state.add_headless_output(&spec).expect("the output is added");
}

/// The screens of the session, by name.
fn screens(harness: &Harness) -> Vec<String> {
    let mut names: Vec<String> = harness.state.space.outputs().map(|output| output.name()).collect();
    names.sort();
    names
}

/// The mirrors, each with the output it shows.
fn mirrors(harness: &Harness) -> Vec<(String, String)> {
    let mut mirrors: Vec<(String, String)> = harness
        .state
        .mirror_outputs()
        .iter()
        .map(|output| (output.name(), harness.state.mirror_of(&output.name()).unwrap()))
        .collect();
    mirrors.sort();
    mirrors
}

fn pair(mirror: &str, source: &str) -> (String, String) {
    (mirror.to_owned(), source.to_owned())
}

/// One turn of the event loop.
fn turn(harness: &mut Harness) {
    harness
        .event_loop
        .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
        .expect("the event loop dispatches");
    harness.state.space.refresh();
    harness.state.display_handle.flush_clients().expect("the clients are flushed");
}

/// A few turns of the event loop: what was put off until the outputs settled happens, and the
/// frames that follow are drawn and shown.
fn settle(harness: &mut Harness) {
    let until = Instant::now() + Duration::from_millis(120);
    while Instant::now() < until {
        turn(harness);
    }
}

fn pump_until(harness: &mut Harness, what: &str, mut done: impl FnMut(&mut Harness) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(harness) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        turn(harness);
    }
}

/// Runs the `configure-output` the JSON `arguments` spell.
fn configure(harness: &mut Harness, arguments: serde_json::Value) -> Result<(), String> {
    let action: Action = serde_json::from_value(serde_json::json!({ "configure-output": arguments })).unwrap();
    match harness.state.run_action(&action, &ActionContext::bind()) {
        ActionStart::Done(Ok(_)) => Ok(()),
        ActionStart::Done(Err(err)) => Err(err.message),
        _ => panic!("configure-output did not finish at once"),
    }
}

/// What a client is told of the globals.
#[derive(Default)]
struct Seen {
    globals: Vec<String>,
    synced: bool,
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(seen: &mut Self, _: &WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { interface, .. } = event {
            seen.globals.push(interface);
        }
    }
}

impl wayland_client::Dispatch<WlCallback, ()> for Seen {
    fn event(seen: &mut Self, _: &WlCallback, _: wayland_client::protocol::wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        seen.synced = true;
    }
}

/// How many `wl_output`s a client that connects now is offered.
fn offered_outputs(harness: &mut Harness) -> usize {
    let (server, client) = UnixStream::pair().expect("a socket pair");
    harness.state.accept_client(server, ClientRole::Regular);
    let conn = Connection::from_socket(client).expect("client connection");
    let mut queue = conn.new_event_queue::<Seen>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());
    let _callback = conn.display().sync(&qh, ());
    let mut seen = Seen::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !seen.synced {
        assert!(Instant::now() < deadline, "the compositor never answered wl_display.sync");
        conn.flush().expect("the client's requests are sent");
        turn(harness);
        if let Some(guard) = conn.prepare_read() {
            let _ = guard.read();
        }
        queue.dispatch_pending(&mut seen).expect("the client's events are dispatched");
    }
    seen.globals.iter().filter(|interface| *interface == "wl_output").count()
}

/// What the output `name` shows: its target's size and bytes, as its format holds them.
fn shown(harness: &mut Harness, name: &str) -> (i32, i32, Fourcc, Vec<u8>) {
    let device = harness
        .state
        .backend
        .devices
        .values_mut()
        .find(|device| device.surfaces.values().any(|surface| surface.output.name() == name))
        .unwrap_or_else(|| panic!("{name} is on"));
    let sink = device
        .surfaces
        .values()
        .find(|surface| surface.output.name() == name)
        .and_then(|surface| surface.sink.headless())
        .expect("a headless output");
    let (target, format) = (sink.target.clone(), sink.format);
    let size = target.size();
    let mapping = device
        .renderer
        .copy_texture(&target, Rectangle::from_size(size), format)
        .expect("a readback");
    let bytes = device.renderer.map_texture(&mapping).expect("mapped").to_vec();
    (size.w, size.h, format, bytes)
}

/// The pixel at (`x`, `y`) of an 8-bit picture read by [`shown`], as red, green, blue.
fn pixel(picture: &(i32, i32, Fourcc, Vec<u8>), x: i32, y: i32) -> [u8; 3] {
    let (width, _, format, bytes) = picture;
    let at = ((y * width + x) * 4) as usize;
    match format {
        Fourcc::Argb8888 | Fourcc::Xrgb8888 => [bytes[at + 2], bytes[at + 1], bytes[at]],
        Fourcc::Abgr8888 | Fourcc::Xbgr8888 => [bytes[at], bytes[at + 1], bytes[at + 2]],
        other => panic!("not an 8-bit target: {other:?}"),
    }
}

/// Every pixel of an 8-bit picture read by [`shown`], as red, green, blue.
fn pixels(picture: &(i32, i32, Fourcc, Vec<u8>)) -> Vec<[u8; 3]> {
    let (width, height, ..) = *picture;
    (0..height)
        .flat_map(|y| (0..width).map(move |x| (x, y)))
        .map(|(x, y)| pixel(picture, x, y))
        .collect()
}

/// Frames the output `name` presented.
fn presented(harness: &Harness, name: &str) -> u64 {
    harness
        .state
        .backend
        .devices
        .values()
        .flat_map(|device| device.surfaces.values())
        .find(|surface| surface.output.name() == name)
        .and_then(|surface| surface.sink.headless())
        .map_or(0, |sink| sink.presented)
}

const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];

const MIRRORED: &str = "[outputs.\"HDMI-A-1\"]\nmirror = \"DP-1\"\n";

#[test]
fn a_mirror_is_no_screen_of_the_session() {
    let _watchdog = Watchdog::new("a_mirror_is_no_screen_of_the_session");
    let Some(mut harness) = compositor(MIRRORED) else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60");
    plug(&mut harness, "HDMI-A-1=320x240@60");
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1"]);
    assert_eq!(mirrors(&harness), [pair("HDMI-A-1", "DP-1")]);
    // Clients are offered the one screen; nothing of the session is on the mirror.
    assert_eq!(offered_outputs(&mut harness), 1);
    let mirror = harness.state.mirror_outputs().remove(0);
    assert!(harness.state.space.output_geometry(&mirror).is_none());
    assert_eq!(harness.state.output_power(&mirror), OutputPower::On);
    // It keeps its own mode all the same, and is listed for those who arrange the monitors.
    assert_eq!(mirror.current_mode().map(|mode| (mode.size.w, mode.size.h)), Some((320, 240)));
    let listed = harness.state.ipc_output_settings();
    let entry = |name: &str| listed.outputs.iter().find(|output| output.name == name).unwrap();
    assert_eq!(entry("HDMI-A-1").mirroring.as_deref(), Some("DP-1"));
    assert!(entry("HDMI-A-1").current.is_none());
    assert_eq!(entry("DP-1").mirroring, None);
    assert!(entry("DP-1").current.is_some());

    // A window opens on the screen, and the pointer stays there.
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    settle(&mut harness);
    let window = harness.state.space.elements().next().cloned().expect("the window is mapped");
    let on: Vec<String> = harness
        .state
        .space
        .outputs_for_element(&window)
        .iter()
        .map(|output| output.name())
        .collect();
    assert_eq!(on, ["DP-1"]);

    // A second mirror of the same screen.
    harness.state.apply_config(&configured(&format!("{MIRRORED}[outputs.\"DP-2\"]\nmirror = \"DP-1\"\n")));
    plug(&mut harness, "DP-2=640x480@60");
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1"]);
    assert_eq!(mirrors(&harness), [pair("DP-2", "DP-1"), pair("HDMI-A-1", "DP-1")]);
    assert_eq!(offered_outputs(&mut harness), 1);
}

#[test]
fn a_mirror_is_a_screen_again_while_the_output_it_shows_is_gone() {
    let _watchdog = Watchdog::new("a_mirror_is_a_screen_again_while_the_output_it_shows_is_gone");
    let Some(mut harness) = compositor(MIRRORED) else {
        return;
    };
    // The mirror first: with nothing to show it is a screen.
    plug(&mut harness, "HDMI-A-1=320x240@60");
    settle(&mut harness);
    assert_eq!(screens(&harness), ["HDMI-A-1"]);
    assert!(mirrors(&harness).is_empty());
    assert_eq!(offered_outputs(&mut harness), 1);
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    settle(&mut harness);
    assert_eq!(harness.state.space.elements().count(), 1);
    // Where the session's one window is: the output its workspace is on.
    let window_on = |harness: &mut Harness| -> Vec<String> {
        // The windows are listed once per turn of the main loop.
        harness.state.capture_refresh();
        let windows = harness.state.ipc_windows();
        windows.iter().map(|window| window.output.clone().unwrap_or_default()).collect()
    };
    assert_eq!(window_on(&mut harness), ["HDMI-A-1"]);

    // The output it names comes: once that is done it mirrors, and its window went to the
    // screen with its workspace, as the windows of an unplugged monitor do.
    plug(&mut harness, "DP-1=320x240@60");
    assert_eq!(screens(&harness), ["DP-1", "HDMI-A-1"], "not in the middle of the monitor's arrival");
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1"]);
    assert_eq!(mirrors(&harness), [pair("HDMI-A-1", "DP-1")]);
    assert_eq!(offered_outputs(&mut harness), 1);
    assert_eq!(window_on(&mut harness), ["DP-1"]);

    // And goes: the session is not left without a screen.
    harness.state.remove_headless_output("DP-1").unwrap();
    settle(&mut harness);
    assert_eq!(screens(&harness), ["HDMI-A-1"]);
    assert!(mirrors(&harness).is_empty());
    assert_eq!(window_on(&mut harness), ["HDMI-A-1"]);

    // The same when it is switched off in the configuration, and back when it is on again.
    plug(&mut harness, "DP-1=320x240@60");
    settle(&mut harness);
    assert_eq!(mirrors(&harness), [pair("HDMI-A-1", "DP-1")]);
    harness.state.apply_config(&configured(&format!("{MIRRORED}[outputs.\"DP-1\"]\nenabled = false\n")));
    settle(&mut harness);
    assert_eq!(screens(&harness), ["HDMI-A-1"]);
    assert!(mirrors(&harness).is_empty());
    harness.state.apply_config(&configured(MIRRORED));
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1"]);
    assert_eq!(mirrors(&harness), [pair("HDMI-A-1", "DP-1")]);
}

#[test]
fn outputs_that_name_each_other_are_all_screens() {
    let _watchdog = Watchdog::new("outputs_that_name_each_other_are_all_screens");
    let ring = "[outputs.\"DP-1\"]\nmirror = \"HDMI-A-1\"\n[outputs.\"HDMI-A-1\"]\nmirror = \"DP-1\"\n";
    let Some(mut harness) = compositor(ring) else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60");
    plug(&mut harness, "HDMI-A-1=320x240@60");
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1", "HDMI-A-1"]);
    assert!(mirrors(&harness).is_empty());

    // An output that names itself, or one that is not there.
    harness
        .state
        .apply_config(&configured("[outputs.\"DP-1\"]\nmirror = \"DP-1\"\n[outputs.\"HDMI-A-1\"]\nmirror = \"DP-9\"\n"));
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1", "HDMI-A-1"]);
    assert!(mirrors(&harness).is_empty());

    // A mirror shows a screen, not a mirror: the one that names a mirror stays a screen.
    harness
        .state
        .apply_config(&configured(&format!("{MIRRORED}[outputs.\"DP-2\"]\nmirror = \"HDMI-A-1\"\n")));
    plug(&mut harness, "DP-2=320x240@60");
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1", "DP-2"]);
    assert_eq!(mirrors(&harness), [pair("HDMI-A-1", "DP-1")]);
}

#[test]
fn mirroring_starts_and_ends_at_run_time() {
    let _watchdog = Watchdog::new("mirroring_starts_and_ends_at_run_time");
    let Some(mut harness) = compositor("") else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60");
    plug(&mut harness, "HDMI-A-1=320x240@60");
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1", "HDMI-A-1"]);
    assert_eq!(offered_outputs(&mut harness), 2);

    configure(&mut harness, serde_json::json!({ "output": "HDMI-A-1", "mirror": "DP-1" })).unwrap();
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1"]);
    assert_eq!(mirrors(&harness), [pair("HDMI-A-1", "DP-1")]);
    assert_eq!(offered_outputs(&mut harness), 1);
    // The screen it shows is the only one: it cannot be switched off.
    let refused = configure(&mut harness, serde_json::json!({ "output": "DP-1", "enabled": false })).unwrap_err();
    assert!(refused.contains("only output"), "{refused}");
    assert_eq!(screens(&harness), ["DP-1"]);
    // Its own picture is none.
    assert!(configure(&mut harness, serde_json::json!({ "output": "DP-1", "mirror": "DP-1" })).is_err());

    // The other way round at once: the mirror is the screen and the screen the mirror.
    configure(&mut harness, serde_json::json!({ "output": "HDMI-A-1", "clear": ["mirror"] })).unwrap();
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1", "HDMI-A-1"]);
    assert!(mirrors(&harness).is_empty());
    assert_eq!(offered_outputs(&mut harness), 2);
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "mirror": "HDMI-A-1" })).unwrap();
    settle(&mut harness);
    assert_eq!(screens(&harness), ["HDMI-A-1"]);
    assert_eq!(mirrors(&harness), [pair("DP-1", "HDMI-A-1")]);

    // A mirror's own mode and transform are its own to set.
    configure(&mut harness, serde_json::json!({ "output": "DP-1", "transform": "90" })).unwrap();
    settle(&mut harness);
    assert_eq!(mirrors(&harness), [pair("DP-1", "HDMI-A-1")]);
    let mirror = harness.state.mirror_outputs().remove(0);
    assert_eq!(mirror.current_transform(), smithay::utils::Transform::_90);

    // A reload forgets the overrides: both are screens, as the file has them.
    harness.state.backend.output_overrides.clear();
    harness.state.apply_config(&configured(""));
    settle(&mut harness);
    assert_eq!(screens(&harness), ["DP-1", "HDMI-A-1"]);
    assert!(mirrors(&harness).is_empty());
}

#[test]
fn a_mirror_shows_what_the_screen_shows() {
    let _watchdog = Watchdog::new("a_mirror_shows_what_the_screen_shows");
    let Some(mut harness) = compositor(MIRRORED) else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60");
    plug(&mut harness, "HDMI-A-1=320x240@60");
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    settle(&mut harness);
    assert_eq!(mirrors(&harness), [pair("HDMI-A-1", "DP-1")]);

    // The same size: the same picture, pixel for pixel, the pointer and the window in it.
    let screen = shown(&mut harness, "DP-1");
    let mirror = shown(&mut harness, "HDMI-A-1");
    assert_eq!((mirror.0, mirror.1), (320, 240));
    assert!(pixels(&screen).contains(&[255, 0, 0]), "the window is on the screen");
    assert_eq!(pixels(&mirror), pixels(&screen));

    // What changes on the screen changes on the mirror, and nothing is drawn while nothing does.
    let mut other = harness.connect();
    other.window_filled(&mut harness, 60, 60, GREEN);
    settle(&mut harness);
    let screen = shown(&mut harness, "DP-1");
    assert!(pixels(&screen).contains(&[0, 255, 0]));
    assert_eq!(pixels(&shown(&mut harness, "HDMI-A-1")), pixels(&screen));
    let (screen_frames, mirror_frames) = (presented(&harness, "DP-1"), presented(&harness, "HDMI-A-1"));
    settle(&mut harness);
    assert_eq!(presented(&harness, "DP-1"), screen_frames, "an idle screen draws nothing");
    assert_eq!(presented(&harness, "HDMI-A-1"), mirror_frames, "and neither does its mirror");

    // A mirror of another shape: the picture in the middle, black above and below.
    harness.state.remove_headless_output("HDMI-A-1").unwrap();
    plug(&mut harness, "HDMI-A-1=320x480@60,modes=320x240@60");
    settle(&mut harness);
    assert_eq!(mirrors(&harness), [pair("HDMI-A-1", "DP-1")]);
    let screen = shown(&mut harness, "DP-1");
    let mirror = shown(&mut harness, "HDMI-A-1");
    assert_eq!((mirror.0, mirror.1), (320, 480));
    for y in [0, 60, 119, 360, 420, 479] {
        for x in [0, 160, 319] {
            assert_eq!(pixel(&mirror, x, y), [0, 0, 0], "a bar at {x},{y}");
        }
    }
    for y in 0..240 {
        for x in 0..320 {
            assert_eq!(pixel(&mirror, x, y + 120), pixel(&screen, x, y), "the picture at {x},{y}");
        }
    }

    // A mirror turned on its side shows the picture upright for whoever stands before it: on
    // its 240 × 320 screen the 320 × 240 picture is 240 × 180, in the middle.
    configure(&mut harness, serde_json::json!({ "output": "HDMI-A-1", "mode": "320x240", "transform": "90" }))
        .unwrap_or_else(|err| panic!("{err}"));
    settle(&mut harness);
    let mirror = harness.state.mirror_outputs().remove(0);
    let mode = mirror.current_mode().unwrap().size;
    assert_eq!(fit(size(320, 240), mirror.current_transform().transform_size(mode)), rect(0, 70, 240, 180));
}

#[test]
fn a_mirror_goes_dark_with_the_output_it_shows() {
    let _watchdog = Watchdog::new("a_mirror_goes_dark_with_the_output_it_shows");
    let Some(mut harness) = compositor(MIRRORED) else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60");
    plug(&mut harness, "HDMI-A-1=320x240@60");
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    settle(&mut harness);
    let screen = harness.state.space.outputs().next().cloned().unwrap();
    let mirror = harness.state.mirror_outputs().remove(0);

    harness.state.set_output_power(&screen, OutputPower::Off, PowerCause::Ipc);
    pump_until(&mut harness, "both to be off", |harness| {
        harness.state.output_power(&screen) == OutputPower::Off && harness.state.output_power(&mirror) == OutputPower::Off
    });
    settle(&mut harness);
    assert!(pixels(&shown(&mut harness, "HDMI-A-1")).iter().all(|pixel| *pixel == [0, 0, 0]), "a dark mirror");

    harness.state.set_output_power(&screen, OutputPower::On, PowerCause::Ipc);
    settle(&mut harness);
    assert_eq!(harness.state.output_power(&mirror), OutputPower::On);
    let picture = shown(&mut harness, "DP-1");
    assert!(pixels(&picture).contains(&[255, 0, 0]));
    assert_eq!(pixels(&shown(&mut harness, "HDMI-A-1")), pixels(&picture));

    // Every output off (the idle timer) and on again (a key).
    harness.state.set_all_outputs_power(OutputPower::Off, PowerCause::Idle);
    settle(&mut harness);
    assert_eq!(harness.state.output_power(&mirror), OutputPower::Off);
    harness.state.set_all_outputs_power(OutputPower::On, PowerCause::Wake);
    settle(&mut harness);
    assert_eq!(harness.state.output_power(&mirror), OutputPower::On);
    assert_eq!(pixels(&shown(&mut harness, "HDMI-A-1")), pixels(&shown(&mut harness, "DP-1")));

    // A mirror set up while its screen is dark is dark.
    harness.state.set_output_power(&screen, OutputPower::Off, PowerCause::Ipc);
    settle(&mut harness);
    harness.state.remove_headless_output("HDMI-A-1").unwrap();
    plug(&mut harness, "HDMI-A-1=320x240@60");
    settle(&mut harness);
    let mirror = harness.state.mirror_outputs().remove(0);
    assert_eq!(harness.state.output_power(&mirror), OutputPower::Off);
}

/// The HDR rule (`docs/HDR.md`, "SDR settings never reach HDR content"), for mirrors: an output
/// in HDR mode is drawn bit for bit as it was before something mirrored it, and what its mirror
/// shows is its picture read as the HDR signal it is.
#[test]
fn mirroring_changes_nothing_of_an_hdr_screen() {
    let _watchdog = Watchdog::new("mirroring_changes_nothing_of_an_hdr_screen");
    let Some(mut harness) = compositor("[outputs.\"DP-1\"]\nhdr = \"on\"\n") else {
        return;
    };
    plug(&mut harness, "DP-1=320x240@60,hdr");
    plug(&mut harness, "HDMI-A-1=320x240@60");
    let hdr = |harness: &Harness, name: &str| {
        harness
            .state
            .backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .find(|surface| surface.output.name() == name)
            .is_some_and(|surface| surface.color.state.is_hdr())
    };
    let mut app = harness.connect();
    app.window_filled(&mut harness, 100, 80, RED);
    settle(&mut harness);
    if !hdr(&harness, "DP-1") {
        eprintln!("skipped: the renderer cannot draw an HDR target here");
        return;
    }
    let window = harness.state.space.elements().next().cloned().expect("the window is mapped");
    let on: Vec<String> = harness
        .state
        .space
        .outputs_for_element(&window)
        .iter()
        .map(|output| output.name())
        .collect();
    assert_eq!(on, ["DP-1"], "the window is on the HDR screen");
    let before = shown(&mut harness, "DP-1");
    assert_eq!(before.2, Fourcc::Abgr16161616f);

    configure(&mut harness, serde_json::json!({ "output": "HDMI-A-1", "mirror": "DP-1" })).unwrap();
    settle(&mut harness);
    assert_eq!(mirrors(&harness), [pair("HDMI-A-1", "DP-1")]);
    assert!(hdr(&harness, "DP-1") && !hdr(&harness, "HDMI-A-1"));
    // The screen: the very same bytes.
    let after = shown(&mut harness, "DP-1");
    assert_eq!((after.0, after.1, after.2), (before.0, before.1, before.2));
    assert!(after.3 == before.3, "the HDR screen's frame changed when it was mirrored");

    // The mirror, an SDR output: the SDR window is its own red again, not the PQ code values
    // of the screen's frame taken for sRGB (which would be a dull 148 or so).
    let mirror = shown(&mut harness, "HDMI-A-1");
    let reds: Vec<[u8; 3]> = pixels(&mirror).into_iter().filter(|pixel| pixel[0] > 200 && pixel[1] < 40).collect();
    // To the precision of the screen's half floats, which near black is a few steps of 8 bits.
    let exact = reds.iter().filter(|pixel| pixel[0] >= 253 && pixel[1] <= 6 && pixel[2] <= 6).count();
    // All of the window but what its frame's rounded corners blend with.
    assert!(exact >= 100 * 80 * 9 / 10, "{exact} of {} reddish pixels are the window's red", reds.len());

    // And it stays so when the mirroring ends.
    configure(&mut harness, serde_json::json!({ "output": "HDMI-A-1", "clear": ["mirror"] })).unwrap();
    settle(&mut harness);
    assert!(mirrors(&harness).is_empty());
    assert!(shown(&mut harness, "DP-1").3 == before.3, "the HDR screen's frame changed when the mirroring ended");
}
