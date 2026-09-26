//! Screenshot on a private bus.
//!
//! First the D-Bus side against the fake media thread (`common/mod.rs`): the properties; what a
//! Screenshot asks for (Skarn's picker, or nothing: the screen, for a request that is not
//! interactive and that the frontend checked), how the answers become responses, the PNG file
//! and the URI of the results; closing the request while it waits; PickColor, from the colour
//! picker to the colour of the pixel clicked; an application that asks again right after its
//! user dismissed a picker is not asked for a while. Then the media thread against the fake
//! Skarn (`common/skarn.rs`): screenshot pickers and colour pickers through the screenshot manager,
//! and stills of the screen, a monitor and a window, each one frame of one capture that goes
//! afterwards. Last the portal binary as Skarn starts it, with the fake Skarn: a screenshot of
//! the screen lands in the pictures directory `user-dirs.dirs` names, as a PNG of what the
//! output shows, PickColor answers the colour of the pixel the user clicked, and a dismissed
//! picker is response 1.
//!
//! Nothing reaches the desktop's session bus, compositor or pictures directory.

mod common;

use std::collections::HashMap;
use std::io::Cursor;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use common::skarn::{ALL_OUTPUTS, ColorAnswer, NOT_A_GPU, Output, Picked, PickerAnswer, Setup, Window, pattern};
use common::*;
use skarn_protocols::portal::v1::server::skarn_color_picker_v1;
use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::Capability;
use skarn_protocols::portal::v1::server::skarn_screencast_picker_v1::CancelReason;
use tokio::sync::oneshot;
use wayland_client::Connection as WaylandConnection;
use xdg_desktop_portal_skarn::dbus::options::Results;
use xdg_desktop_portal_skarn::dbus::{self, BUS_NAME, PORTAL_PATH, request};
use xdg_desktop_portal_skarn::media::api::{
    self, Capabilities, CastError, ColorPick, CursorModes, Image, MediaCommand, MediaHandle, OpId, PersistMode,
    PickOutcome, PickRequest, PickerCancel, PickerTypes, PixelOrder, ScreenshotSource, SourceRef, SourceTypes,
};
use xdg_desktop_portal_skarn::media::{self, MediaThread};
use xdg_desktop_portal_skarn::screenshot::INTERFACE;
use zbus::Connection;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const APP: &str = "org.example.Painter";

type Reply = (u32, Results);

/// Skarn with its pickers, all-outputs sources and screenshots.
fn skarn_capabilities() -> Capabilities {
    Capabilities {
        source_types: SourceTypes::MONITOR | SourceTypes::WINDOW,
        cursor_modes: CursorModes::HIDDEN | CursorModes::EMBEDDED,
        picker: true,
        all_outputs_source: true,
        screenshots: true,
        ..Capabilities::default()
    }
}

/// The D-Bus side with the fake media thread, serving, its screenshots going to `dir`.
async fn screenshot_portal(bus: &PrivateBus, dir: &Path) -> TestPortal {
    let config = dbus::Config {
        capabilities: skarn_capabilities(),
        screenshot_dir: Some(dir.to_owned()),
        ..config(None)
    };
    let mut portal = TestPortal::new(bus, config).await;
    portal.start().await;
    portal
}

fn path(path: &str) -> OwnedObjectPath {
    OwnedObjectPath::try_from(path).unwrap()
}

/// A request handle no call used before, as the frontend makes one for every call of the
/// application on connection `sender` (`1_42` for `:1.42`).
fn handle(sender: &str) -> OwnedObjectPath {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    path(&format!(
        "/org/freedesktop/portal/desktop/request/{sender}/t{}",
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// The options of a call.
fn options(entries: Vec<(&'static str, Value<'static>)>) -> HashMap<&'static str, Value<'static>> {
    entries.into_iter().collect()
}

/// Calls `method` with `options` on a task of its own, as `APP` from the window `x11:2a`;
/// returns its request handle and the task.
fn call_task(
    client: &Connection,
    method: &'static str,
    options: HashMap<&'static str, Value<'static>>,
) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    call_as(client, method, APP, "1_42", options)
}

/// Calls `method` with `options` on a task of its own, as application `app_id` on connection
/// `sender` from the window `x11:2a`; returns its request handle and the task.
fn call_as(
    client: &Connection,
    method: &'static str,
    app_id: &'static str,
    sender: &str,
    options: HashMap<&'static str, Value<'static>>,
) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    let handle = handle(sender);
    let body = (handle.clone(), app_id, "x11:2a", options);
    let client = client.clone();
    let task = tokio::spawn(async move { call(&client, PORTAL_PATH, INTERFACE, method, &body).await });
    (handle, task)
}

/// Screenshot with `options`.
fn screenshot(
    client: &Connection,
    options: HashMap<&'static str, Value<'static>>,
) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    call_task(client, "Screenshot", options)
}

/// PickColor.
fn pick_color(client: &Connection) -> (OwnedObjectPath, tokio::task::JoinHandle<zbus::Result<Reply>>) {
    call_task(client, "PickColor", HashMap::new())
}

/// The reply of a call started with [`call_task`].
async fn answered(task: tokio::task::JoinHandle<zbus::Result<Reply>>) -> Reply {
    within("the reply", task).await.unwrap().unwrap()
}

/// The screenshot picker the D-Bus side asked for next.
async fn asked(media: &mut FakeMedia) -> (OpId, PickRequest, oneshot::Sender<PickOutcome>) {
    match media.command().await {
        MediaCommand::PickScreenshot { id, req, reply } => (id, req, reply),
        command => panic!("expected PickScreenshot, got {command:?}"),
    }
}

type StillReply = oneshot::Sender<Result<Image, CastError>>;

/// The still the D-Bus side asked for next.
async fn still_asked(media: &mut FakeMedia) -> (OpId, ScreenshotSource, bool, StillReply) {
    match media.command().await {
        MediaCommand::Screenshot {
            id,
            source,
            paint_cursors,
            reply,
        } => (id, source, paint_cursors, reply),
        command => panic!("expected Screenshot, got {command:?}"),
    }
}

/// The colour picker the D-Bus side asked for next.
async fn color_asked(media: &mut FakeMedia) -> (OpId, String, oneshot::Sender<ColorPick>) {
    match media.command().await {
        MediaCommand::PickColor {
            id,
            parent_window,
            reply,
        } => (id, parent_window, reply),
        command => panic!("expected PickColor, got {command:?}"),
    }
}

/// A 3x2 frame as Skarn writes an output's: B G R X in memory, the rows padded to 16 bytes.
fn frame() -> Image {
    Image {
        width: 3,
        height: 2,
        stride: 16,
        order: PixelOrder::Bgra,
        alpha: false,
        data: vec![
            1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 0, 0, 0, 0, //
            10, 11, 12, 0, 13, 14, 15, 0, 16, 17, 18, 0, 0, 0, 0, 0,
        ],
    }
}

/// The pixels of the PNG at `path`, red, green, blue (and alpha), row after row, with its size.
fn png_pixels(path: &Path) -> (Vec<u8>, (u32, u32)) {
    let bytes = std::fs::read(path).unwrap();
    let mut reader = png::Decoder::new(Cursor::new(bytes)).read_info().unwrap();
    let mut data = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut data).unwrap();
    data.truncate(info.buffer_size());
    (data, (info.width, info.height))
}

/// The file a `uri` of the results names.
fn uri_path(results: &Results) -> PathBuf {
    let uri = <&str>::try_from(&results["uri"]).unwrap();
    skarn_file_chooser::uri::decode_file_uri(uri).unwrap_or_else(|| panic!("not a file URI: {uri}"))
}

/// The files in `dir`, none when it does not exist.
fn files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries.map(|entry| entry.unwrap().path()).collect();
    files.sort();
    files
}

/// Closes the request at `handle`, as the frontend does when the application closes its own.
async fn close(client: &Connection, handle: &OwnedObjectPath) {
    let closed: zbus::Result<()> = call(client, handle.as_str(), request::INTERFACE, "Close", &()).await;
    closed.unwrap();
}

/// The colour of `results`.
fn color(results: &Results) -> (f64, f64, f64) {
    assert_eq!(results["color"].value_signature(), "(ddd)");
    <(f64, f64, f64)>::try_from(results["color"].try_clone().unwrap()).unwrap()
}

/*
 * The D-Bus side
 */

/// The interface is served with the properties the frontend copies: the targets Skarn offers
/// (the screen and a window) and version 3.
#[tokio::test]
async fn the_interface_has_its_properties() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dir = tempfile::tempdir().unwrap();
    let _portal = screenshot_portal(&bus, dir.path()).await;
    let properties: HashMap<String, OwnedValue> = call(
        &client,
        PORTAL_PATH,
        "org.freedesktop.DBus.Properties",
        "GetAll",
        &(INTERFACE,),
    )
    .await
    .unwrap();
    let value = |key: &str| u32::try_from(&properties[key]).unwrap();
    assert_eq!(value("AvailableTargets"), 3);
    assert_eq!(value("version"), 3);
    assert_eq!(properties.len(), 2, "{properties:?}");
}

/// An interactive screenshot shows what the user chose in Skarn's picker, for a screenshot: any
/// monitor, all of them or a window, the cursor off at first, nothing remembered. The frame of
/// the window, taken with the pointer as the user turned the switch on, is saved as a PNG whose
/// URI the results carry.
#[tokio::test]
async fn an_interactive_screenshot_is_what_the_user_chose() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dir = tempfile::tempdir().unwrap();
    let screenshots = dir.path().join("Screenshots");
    let mut portal = screenshot_portal(&bus, &screenshots).await;

    let (_handle, task) = screenshot(&client, options(vec![("interactive", Value::from(true))]));
    let (_id, req, reply) = asked(&mut portal.media).await;
    assert_eq!(
        req,
        PickRequest {
            app_id: APP.into(),
            app_name: String::new(),
            parent_window: "x11:2a".into(),
            types: PickerTypes::MONITOR | PickerTypes::ALL_OUTPUTS | PickerTypes::WINDOW,
            multiple: false,
            persist_mode: PersistMode::None,
            cursor_default_visible: false,
            remember_default: false,
            preselect: Vec::new(),
        }
    );
    let window = SourceRef::Toplevel {
        identifier: "f3a9".into(),
    };
    reply
        .send(PickOutcome::Selected {
            sources: vec![(window.clone(), Some((40, 30)))],
            cursor_visible: true,
            remember: false,
        })
        .unwrap();
    let (_id, source, paint_cursors, reply) = still_asked(&mut portal.media).await;
    assert_eq!((source, paint_cursors), (ScreenshotSource::Source(window), true));
    reply.send(Ok(frame())).unwrap();

    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    let saved = uri_path(&results);
    assert_eq!(files(&screenshots), std::slice::from_ref(&saved));
    let name = saved.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("Screenshot from ") && name.ends_with(".png"), "{name}");
    let (pixels, size) = png_pixels(&saved);
    assert_eq!(size, (3, 2));
    assert_eq!(pixels, [3, 2, 1, 6, 5, 4, 9, 8, 7, 12, 11, 10, 15, 14, 13, 18, 17, 16]);
}

/// A request that is not interactive, for the screen, and that the frontend checked against the
/// permission store is the screen, taken without asking and without the pointer. Unchecked it
/// asks, as it does for a window (only windows, then); a dismissed picker is response 1 and
/// writes nothing.
#[tokio::test]
async fn only_a_checked_request_for_the_screen_is_taken_without_asking() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dir = tempfile::tempdir().unwrap();
    let mut portal = screenshot_portal(&bus, dir.path()).await;
    let checked = || ("permission_store_checked", Value::from(true));

    for target in [None, Some(1u32)] {
        let mut entries = vec![checked(), ("interactive", Value::from(false))];
        entries.extend(target.map(|target| ("target", Value::from(target))));
        let (_handle, task) = screenshot(&client, options(entries));
        let (_id, source, paint_cursors, reply) = still_asked(&mut portal.media).await;
        assert_eq!((source, paint_cursors), (ScreenshotSource::Screen, false));
        reply.send(Ok(frame())).unwrap();
        assert_eq!(answered(task).await.0, 0);
    }
    assert_eq!(files(dir.path()).len(), 2, "two screenshots in one second, two files");

    let cases = [
        (
            vec![("target", Value::from(1u32))],
            PickerTypes::MONITOR | PickerTypes::ALL_OUTPUTS,
        ),
        (
            Vec::new(),
            PickerTypes::MONITOR | PickerTypes::ALL_OUTPUTS | PickerTypes::WINDOW,
        ),
        (vec![checked(), ("target", Value::from(2u32))], PickerTypes::WINDOW),
    ];
    for (entries, types) in cases {
        let (_handle, task) = screenshot(&client, options(entries));
        let (_id, req, reply) = asked(&mut portal.media).await;
        assert_eq!(req.types, types);
        reply
            .send(PickOutcome::Cancelled {
                reason: PickerCancel::Dismissed,
            })
            .unwrap();
        assert_eq!(answered(task).await, (1, Results::new()));
    }
    assert_eq!(files(dir.path()).len(), 2);
    assert!(portal.media.try_command().is_none(), "nothing captured");
}

/// A picker that ends without a choice other than the user's, a capture that fails and a
/// directory that cannot be written to are response 2, and leave no file.
#[tokio::test]
async fn a_screenshot_fails_as_its_picker_its_capture_or_its_file_does() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dir = tempfile::tempdir().unwrap();
    // A file where the directory would be made.
    let blocked = dir.path().join("blocked");
    std::fs::write(&blocked, b"").unwrap();
    let mut portal = screenshot_portal(&bus, &blocked.join("Screenshots")).await;

    let ends = [
        PickOutcome::Cancelled {
            reason: PickerCancel::ParentClosed,
        },
        PickOutcome::Unavailable,
        // Nothing the screenshot may show: a monitor where a window was asked for.
        PickOutcome::Selected {
            sources: vec![(SourceRef::Output { name: "DP-1".into() }, None)],
            cursor_visible: false,
            remember: false,
        },
    ];
    for end in ends {
        let (_handle, task) = screenshot(&client, options(vec![("target", Value::from(2u32))]));
        let (_id, _req, reply) = asked(&mut portal.media).await;
        reply.send(end).unwrap();
        assert_eq!(answered(task).await, (2, Results::new()));
    }

    let checked = || options(vec![("permission_store_checked", Value::from(true))]);
    let (_handle, task) = screenshot(&client, checked());
    let (_id, _source, _cursor, reply) = still_asked(&mut portal.media).await;
    reply.send(Err(CastError::SourceGone)).unwrap();
    assert_eq!(answered(task).await, (2, Results::new()));
    let (_handle, task) = screenshot(&client, checked());
    let (_id, _source, _cursor, reply) = still_asked(&mut portal.media).await;
    reply.send(Ok(frame())).unwrap();
    assert_eq!(answered(task).await, (2, Results::new()), "cannot write the file");
    assert_eq!(files(dir.path()), [blocked]);
}

/// Closing the request while the picker is up closes the picker, and while the frame is taken
/// stops the capture; either answers 1.
#[tokio::test]
async fn closing_the_request_closes_the_picker_or_stops_the_capture() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dir = tempfile::tempdir().unwrap();
    let mut portal = screenshot_portal(&bus, dir.path()).await;

    let (handle, task) = screenshot(&client, options(vec![("interactive", Value::from(true))]));
    let (id, _req, _reply) = asked(&mut portal.media).await;
    close(&client, &handle).await;
    assert_eq!(answered(task).await, (1, Results::new()));
    match portal.media.command().await {
        MediaCommand::CancelPick { id: cancelled } => assert_eq!(cancelled, id),
        command => panic!("expected CancelPick, got {command:?}"),
    }

    let (handle, task) = screenshot(&client, options(vec![("permission_store_checked", Value::from(true))]));
    let (id, _source, _cursor, _reply) = still_asked(&mut portal.media).await;
    close(&client, &handle).await;
    assert_eq!(answered(task).await, (1, Results::new()));
    match portal.media.command().await {
        MediaCommand::CancelScreenshot { id: cancelled } => assert_eq!(cancelled, id),
        command => panic!("expected CancelScreenshot, got {command:?}"),
    }
    assert!(files(dir.path()).is_empty());
}

/// Waits for the command that closes colour picker `id`.
async fn color_picker_closed(media: &mut FakeMedia, id: OpId) {
    match media.command().await {
        MediaCommand::CancelPickColor { id: closed } => assert_eq!(closed, id),
        command => panic!("expected CancelPickColor, got {command:?}"),
    }
}

/// PickColor shows Skarn's colour picker over the application's window, takes a frame of the
/// output the user clicked on, without the pointer, and answers the pixel's colour. The picker,
/// which holds Skarn's seat after the pick, is closed only once that frame came or failed.
/// Cancelled is 1; no picker, or a pixel the frame does not have, is 2; closing the request
/// closes the picker.
#[tokio::test]
async fn pick_color_answers_the_colour_of_the_pixel_clicked() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dir = tempfile::tempdir().unwrap();
    let mut portal = screenshot_portal(&bus, dir.path()).await;

    let (_handle, task) = pick_color(&client);
    let (picker, parent_window, reply) = color_asked(&mut portal.media).await;
    assert_eq!(parent_window, "x11:2a");
    reply
        .send(ColorPick::Picked {
            output: "DP-1".into(),
            x: 1,
            y: 1,
        })
        .unwrap();
    // The still comes first, the picker's closing after its frame.
    let (_id, source, paint_cursors, reply) = still_asked(&mut portal.media).await;
    let dp1 = ScreenshotSource::Source(SourceRef::Output { name: "DP-1".into() });
    assert_eq!((source, paint_cursors), (dp1, false));
    reply.send(Ok(frame())).unwrap();
    color_picker_closed(&mut portal.media, picker).await;
    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    // Pixel (1, 1) is 13 14 15 in memory: blue 13, green 14, red 15.
    assert_eq!(color(&results), (15.0 / 255.0, 14.0 / 255.0, 13.0 / 255.0));
    assert!(files(dir.path()).is_empty(), "no file for a colour");

    for (answer, response) in [(ColorPick::Cancelled, 1), (ColorPick::Unavailable, 2)] {
        let (_handle, task) = pick_color(&client);
        let (_id, _parent, reply) = color_asked(&mut portal.media).await;
        reply.send(answer).unwrap();
        assert_eq!(answered(task).await, (response, Results::new()));
    }

    // The output's mode changed before its frame was taken; then the capture fails.
    for still in [Ok(frame()), Err(CastError::SourceGone)] {
        let (_handle, task) = pick_color(&client);
        let (picker, _parent, reply) = color_asked(&mut portal.media).await;
        reply
            .send(ColorPick::Picked {
                output: "DP-1".into(),
                x: 3,
                y: 0,
            })
            .unwrap();
        let (_id, _source, _cursor, reply) = still_asked(&mut portal.media).await;
        reply.send(still).unwrap();
        color_picker_closed(&mut portal.media, picker).await;
        assert_eq!(answered(task).await, (2, Results::new()));
    }

    let (handle, task) = pick_color(&client);
    let (id, _parent, _reply) = color_asked(&mut portal.media).await;
    close(&client, &handle).await;
    assert_eq!(answered(task).await, (1, Results::new()));
    color_picker_closed(&mut portal.media, id).await;
}

/// Skarn's pickers are system-modal, so an application that asks again right after its user
/// dismissed its screenshot picker is not asked for a while: its Screenshots that would show the
/// picker answer 1 without one. A screenshot taken without asking is still taken, another
/// application is asked (host applications told apart by their connections), and the colour
/// picker, which keeps dismissals of its own, is shown. After the cooldown the picker comes
/// back, and a choice in it forgets the dismissals: the next one holds back for the first
/// cooldown, not twice as long.
#[tokio::test]
async fn an_application_is_not_asked_again_right_after_a_dismissal() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dir = tempfile::tempdir().unwrap();
    let cooldown = Duration::from_secs(2);
    let config = dbus::Config {
        capabilities: skarn_capabilities(),
        screenshot_dir: Some(dir.path().to_owned()),
        dismissal_cooldown: cooldown,
        ..config(None)
    };
    let mut portal = TestPortal::new(&bus, config).await;
    portal.start().await;
    let interactive = || options(vec![("interactive", Value::from(true))]);
    let dismissed = || PickOutcome::Cancelled {
        reason: PickerCancel::Dismissed,
    };
    let after = |instant: Instant| tokio::time::sleep_until(tokio::time::Instant::from_std(instant));

    // Dismissed, then asked for again at once: nobody is asked.
    let (_handle, task) = screenshot(&client, interactive());
    let (_id, _req, reply) = asked(&mut portal.media).await;
    reply.send(dismissed()).unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    let first = Instant::now();
    let (_handle, task) = screenshot(&client, interactive());
    assert_eq!(answered(task).await, (1, Results::new()));
    assert!(portal.media.try_command().is_none(), "no picker");
    // A screenshot taken without asking is not held back.
    let (_handle, task) = screenshot(&client, options(vec![("permission_store_checked", Value::from(true))]));
    let (_id, source, _cursor, reply) = still_asked(&mut portal.media).await;
    assert_eq!(source, ScreenshotSource::Screen);
    reply.send(Ok(frame())).unwrap();
    assert_eq!(answered(task).await.0, 0);

    // Another application is asked, and host applications count by their connections.
    for (app_id, sender) in [("org.example.Other", "1_42"), ("", "1_43"), ("", "1_44")] {
        let (_handle, task) = call_as(&client, "Screenshot", app_id, sender, interactive());
        let (_id, req, reply) = asked(&mut portal.media).await;
        assert_eq!(req.app_id, app_id);
        reply.send(dismissed()).unwrap();
        assert_eq!(answered(task).await, (1, Results::new()), "{app_id:?} on {sender}");
    }
    let (_handle, task) = call_as(&client, "Screenshot", "", "1_43", interactive());
    assert_eq!(answered(task).await, (1, Results::new()));
    assert!(portal.media.try_command().is_none(), "none for the host application");

    // The colour picker is not held back by the other's dismissals, but by its own.
    let (_handle, task) = pick_color(&client);
    let (_id, _parent, reply) = color_asked(&mut portal.media).await;
    reply.send(ColorPick::Cancelled).unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    let (_handle, task) = pick_color(&client);
    assert_eq!(answered(task).await, (1, Results::new()));
    assert!(portal.media.try_command().is_none(), "no colour picker");

    // The cooldown over, the picker comes back (while the colour picker is still held back);
    // the user chooses, which forgets the dismissal.
    after(first + cooldown).await;
    let (_handle, task) = screenshot(&client, interactive());
    let (_id, _req, reply) = asked(&mut portal.media).await;
    let dp1 = SourceRef::Output { name: "DP-1".into() };
    reply
        .send(PickOutcome::Selected {
            sources: vec![(dp1, None)],
            cursor_visible: false,
            remember: false,
        })
        .unwrap();
    let (_id, _source, _cursor, reply) = still_asked(&mut portal.media).await;
    reply.send(Ok(frame())).unwrap();
    assert_eq!(answered(task).await.0, 0);
    let (_handle, task) = screenshot(&client, interactive());
    let (_id, _req, reply) = asked(&mut portal.media).await;
    reply.send(dismissed()).unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
    after(Instant::now() + cooldown + Duration::from_millis(100)).await;
    let (_handle, task) = screenshot(&client, interactive());
    let (_id, _req, reply) = asked(&mut portal.media).await;
    reply.send(dismissed()).unwrap();
    assert_eq!(answered(task).await, (1, Results::new()));
}

/*
 * The media thread against the fake Skarn
 */

/// Small sources, so that frames are cheap to write and compare: DP-1 64x32, HDMI-A-1 48x24
/// right of it, one window of 40x30; screenshots and all-outputs sources; memfds only.
fn small_setup() -> Setup {
    let output = |name: &str, x, mode| Output {
        mode,
        logical_size: mode,
        ..Output::new(name, x, None)
    };
    Setup {
        capabilities: Capability::Picker | Capability::AllOutputsSource,
        outputs: vec![output("DP-1", 0, (64, 32)), output("HDMI-A-1", 64, (48, 24))],
        windows: vec![Window {
            size: (40, 30),
            ..Window::new("f3a9", "org.gnome.Nautilus", "Home")
        }],
        dmabuf_device: NOT_A_GPU,
        screenshots: true,
        ..Setup::default()
    }
}

/// The fake Skarn with `setup`, and the media thread on its socket.
struct MediaRun {
    skarn: FakeSkarn,
    media: MediaHandle,
    thread: Option<MediaThread>,
}

impl MediaRun {
    fn start(setup: Setup) -> MediaRun {
        let (skarn, portal_end) = FakeSkarn::start(setup);
        let (media, _events, end) = api::channels();
        let thread = media::spawn(WaylandConnection::from_socket(portal_end).unwrap(), end).unwrap();
        MediaRun {
            skarn,
            media,
            thread: Some(thread),
        }
    }

    fn capabilities(&self) -> Capabilities {
        self.thread.as_ref().unwrap().capabilities
    }

    /// Asks for a screenshot picker for `req` and waits for the answer.
    fn pick(&self, req: PickRequest) -> PickOutcome {
        let (reply, answer) = oneshot::channel();
        let id = api::next_picker();
        self.media
            .send(MediaCommand::PickScreenshot { id, req, reply })
            .unwrap();
        answer.blocking_recv().expect("the media thread dropped the reply")
    }

    /// Asks for colour picker `id` above `parent_window`; returns where its answer arrives.
    fn pick_color(&self, id: OpId, parent_window: &str) -> oneshot::Receiver<ColorPick> {
        let (reply, answer) = oneshot::channel();
        let parent_window = parent_window.to_owned();
        let command = MediaCommand::PickColor {
            id,
            parent_window,
            reply,
        };
        self.media.send(command).unwrap();
        answer
    }

    /// Asks for still `id` of `source`; returns where its picture arrives.
    fn still(
        &self,
        id: OpId,
        source: ScreenshotSource,
        paint_cursors: bool,
    ) -> oneshot::Receiver<Result<Image, CastError>> {
        let (reply, answer) = oneshot::channel();
        let command = MediaCommand::Screenshot {
            id,
            source,
            paint_cursors,
            reply,
        };
        self.media.send(command).unwrap();
        answer
    }

    /// Takes a still of `source` and waits for it.
    fn take(&self, source: ScreenshotSource, paint_cursors: bool) -> Result<Image, CastError> {
        self.still(1, source, paint_cursors)
            .blocking_recv()
            .expect("the media thread dropped the reply")
    }
}

impl Drop for MediaRun {
    fn drop(&mut self) {
        let _ = self.media.send(MediaCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            thread.join(PATIENCE);
        }
    }
}

/// Waits until the fake has received `line`.
fn wait_for(skarn: &FakeSkarn, line: &str) {
    skarn.wait_for(line).unwrap();
}

/// Whether `image` shows what source `name` of `size` shows until painted on (the fake's
/// gradient), opaque.
fn shows_pattern(image: &Image, size: (i32, i32)) -> bool {
    let pattern = pattern(size);
    (image.width, image.height) == (size.0 as u32, size.1 as u32)
        && (0..image.height).all(|y| {
            (0..image.width).all(|x| {
                let [_, red, green, blue] = pattern[(y * image.width + x) as usize].to_be_bytes();
                image.pixel(x, y) == Some([red, green, blue, 255])
            })
        })
}

/// A screenshot picker comes from the screenshot manager, described as the request says but for
/// what it ignores (several sources, remembering), and brings the answer; a colour picker comes
/// from it too, with the parent window, and brings the pixel clicked or the cancel; the request
/// closed, it goes.
#[test]
fn screenshot_and_colour_pickers_come_from_the_screenshot_manager() {
    let run = MediaRun::start(small_setup());
    assert!(run.capabilities().screenshots);
    wait_for(&run.skarn, "bind skarn_screenshot_manager_v1 1");
    run.skarn.with(|skarn, _| {
        skarn.picker_answer = PickerAnswer::Share {
            sources: vec![Picked::Toplevel("f3a9".into(), (40, 30))],
            cursor_visible: true,
            remember: false,
        };
    });
    let outcome = run.pick(PickRequest {
        app_id: APP.into(),
        app_name: String::new(),
        parent_window: "x11:2a".into(),
        types: PickerTypes::MONITOR | PickerTypes::ALL_OUTPUTS | PickerTypes::WINDOW,
        multiple: true,
        persist_mode: PersistMode::Persistent,
        cursor_default_visible: false,
        remember_default: true,
        preselect: Vec::new(),
    });
    let window = SourceRef::Toplevel {
        identifier: "f3a9".into(),
    };
    assert_eq!(
        outcome,
        PickOutcome::Selected {
            sources: vec![(window, Some((40, 30)))],
            cursor_visible: true,
            remember: false,
        }
    );
    let requests = run.skarn.requests();
    let created = requests
        .iter()
        .position(|line| line == "create_screenshot_picker")
        .unwrap();
    let picker: Vec<&str> = requests[created + 1..]
        .iter()
        .filter_map(|line| line.strip_prefix("picker "))
        .collect();
    assert_eq!(
        picker,
        [
            format!("set_app {APP:?} \"\""),
            "set_parent_window \"x11:2a\"".into(),
            "set_source_types 7".into(),
            "set_cursor_visible 0".into(),
            "show".into(),
        ]
    );
    assert_eq!(run.skarn.count("create_screencast_picker"), 0);

    run.skarn.with(|skarn, _| {
        skarn.color_answer = ColorAnswer::Pick {
            output: "HDMI-A-1".into(),
            x: 3,
            y: 4,
        };
    });
    let picked = run.pick_color(1, "x11:2a").blocking_recv().unwrap();
    assert_eq!(
        picked,
        ColorPick::Picked {
            output: "HDMI-A-1".into(),
            x: 3,
            y: 4
        }
    );
    wait_for(&run.skarn, "create_color_picker \"x11:2a\"");
    // Skarn holds the seat after a pick until the picker goes: it is kept while the pixel is
    // captured, and goes when the D-Bus side is done with it.
    let hdmi = ScreenshotSource::Source(SourceRef::Output {
        name: "HDMI-A-1".into(),
    });
    assert!(run.take(hdmi, false).is_ok());
    assert_eq!(
        run.skarn.count("skarn_color_picker_v1.destroy"),
        0,
        "kept after the pick"
    );
    run.media.send(MediaCommand::CancelPickColor { id: 1 }).unwrap();
    wait_for(&run.skarn, "skarn_color_picker_v1.destroy");
    let requests = run.skarn.requests();
    let captured = requests
        .iter()
        .position(|line| line == "create_session HDMI-A-1")
        .unwrap();
    let destroyed = requests
        .iter()
        .position(|line| line == "skarn_color_picker_v1.destroy")
        .unwrap();
    assert!(captured < destroyed, "{requests:?}");

    let reason = skarn_color_picker_v1::CancelReason::Dismissed;
    run.skarn
        .with(move |skarn, _| skarn.color_answer = ColorAnswer::Cancel(reason));
    assert_eq!(run.pick_color(2, "").blocking_recv().unwrap(), ColorPick::Cancelled);
    run.skarn.with(|skarn, _| skarn.color_answer = ColorAnswer::Unavailable);
    assert_eq!(run.pick_color(3, "").blocking_recv().unwrap(), ColorPick::Unavailable);

    // Closed while it is up: it goes, unanswered.
    run.skarn.with(|skarn, _| skarn.color_answer = ColorAnswer::Wait);
    let destroyed = run.skarn.count("skarn_color_picker_v1.destroy");
    let waiting = run.pick_color(4, "");
    let deadline = Instant::now() + PATIENCE;
    while run.skarn.query(|skarn, _| skarn.waiting_color_pickers()) == 0 {
        assert!(Instant::now() < deadline, "the colour picker was never asked for");
        std::thread::sleep(Duration::from_millis(5));
    }
    run.media.send(MediaCommand::CancelPickColor { id: 4 }).unwrap();
    let deadline = Instant::now() + PATIENCE;
    while run.skarn.count("skarn_color_picker_v1.destroy") == destroyed {
        assert!(Instant::now() < deadline, "the colour picker was never destroyed");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(waiting.blocking_recv().is_err(), "no answer");
}

/// A still is one frame of one capture session, which goes once the frame came: of every
/// output as laid out for the screen, of the only output when there is one, of a monitor or a
/// window as chosen, the pointer painted in only when asked for.
#[test]
fn a_still_is_one_frame_of_the_screen_a_monitor_or_a_window() {
    let run = MediaRun::start(small_setup());
    let all_outputs = run.take(ScreenshotSource::Screen, false).unwrap();
    assert!(shows_pattern(&all_outputs, (112, 32)), "{all_outputs:?}");
    assert!(!all_outputs.alpha);
    wait_for(&run.skarn, "create_session all-outputs");
    wait_for(&run.skarn, "ext_image_copy_capture_session_v1.destroy all-outputs");

    let dp1 = ScreenshotSource::Source(SourceRef::Output { name: "DP-1".into() });
    let monitor = run.take(dp1, false).unwrap();
    assert!(shows_pattern(&monitor, (64, 32)));
    wait_for(&run.skarn, "ext_image_copy_capture_session_v1.destroy DP-1");

    let window = ScreenshotSource::Source(SourceRef::Toplevel {
        identifier: "f3a9".into(),
    });
    let window = run.take(window, true).unwrap();
    assert!(shows_pattern(&window, (40, 30)));
    assert!(window.alpha, "a window keeps its alpha");
    wait_for(&run.skarn, "create_session f3a9 paint_cursors");
    assert_eq!(run.skarn.count("create_session DP-1 paint_cursors"), 0);

    // An output that is gone.
    let gone = ScreenshotSource::Source(SourceRef::Output { name: "DP-9".into() });
    assert_eq!(run.take(gone, false), Err(CastError::SourceGone));

    // One output: the screen is that output.
    let one = Setup {
        outputs: small_setup().outputs[..1].to_vec(),
        ..small_setup()
    };
    let run = MediaRun::start(one);
    assert!(shows_pattern(
        &run.take(ScreenshotSource::Screen, false).unwrap(),
        (64, 32)
    ));
    wait_for(&run.skarn, "create_session DP-1");
    assert_eq!(run.skarn.count("create_all_outputs_source"), 0);

    // Two outputs without Skarn's all-outputs sources make no single screenshot.
    let without = Setup {
        capabilities: Capability::Picker,
        ..small_setup()
    };
    let run = MediaRun::start(without);
    assert_eq!(run.take(ScreenshotSource::Screen, false), Err(CastError::Unsupported));
}

/// A still whose source goes away before its frame fails; one nobody waits for any more is
/// stopped.
#[test]
fn a_still_ends_with_its_source_or_its_request() {
    let run = MediaRun::start(small_setup());
    run.skarn.with(|skarn, _| skarn.answer_captures = false);
    let dp1 = || ScreenshotSource::Source(SourceRef::Output { name: "DP-1".into() });
    let answer = run.still(1, dp1(), false);
    let deadline = Instant::now() + PATIENCE;
    while !run.skarn.requests().iter().any(|line| line.starts_with("capture DP-1")) {
        assert!(Instant::now() < deadline, "never captured");
        std::thread::sleep(Duration::from_millis(5));
    }
    run.skarn.with(|skarn, _| skarn.stop_capture("DP-1"));
    assert_eq!(answer.blocking_recv().unwrap(), Err(CastError::SourceGone));

    let _answer = run.still(2, dp1(), false);
    let deadline = Instant::now() + PATIENCE;
    while run.skarn.count("create_session DP-1") < 2 {
        assert!(Instant::now() < deadline, "never captured");
        std::thread::sleep(Duration::from_millis(5));
    }
    run.media.send(MediaCommand::CancelScreenshot { id: 2 }).unwrap();
    let deadline = Instant::now() + PATIENCE;
    while run.skarn.count("ext_image_copy_capture_session_v1.destroy DP-1") < 2 {
        assert!(Instant::now() < deadline, "the capture was never stopped");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Without the screenshot manager there is no screenshot picker and no colour picker; stills
/// are taken all the same.
#[test]
fn without_the_screenshot_manager_the_pickers_are_unavailable() {
    let run = MediaRun::start(Setup {
        screenshots: false,
        ..small_setup()
    });
    assert!(!run.capabilities().screenshots);
    let req = PickRequest {
        app_id: APP.into(),
        app_name: String::new(),
        parent_window: String::new(),
        types: PickerTypes::MONITOR,
        multiple: false,
        persist_mode: PersistMode::None,
        cursor_default_visible: false,
        remember_default: false,
        preselect: Vec::new(),
    };
    assert_eq!(run.pick(req), PickOutcome::Unavailable);
    assert_eq!(run.pick_color(1, "").blocking_recv().unwrap(), ColorPick::Unavailable);
    let dp1 = ScreenshotSource::Source(SourceRef::Output { name: "DP-1".into() });
    assert!(run.take(dp1, false).is_ok());
    assert!(!run.skarn.requests().iter().any(|line| line.contains("screenshot")));
}

/*
 * The portal binary
 */

/// The portal binary as Skarn starts it, on a fake Skarn with `setup`, on `bus`, with its home
/// and configuration in `home`, where `user-dirs.dirs` names `home/Pictures` the pictures
/// directory.
fn spawn_portal(setup: Setup, dirs: &Dirs, home: &Path, bus: &PrivateBus) -> (FakeSkarn, Child) {
    std::fs::create_dir_all(&dirs.config).unwrap();
    let pictures = home.join("Pictures");
    std::fs::write(
        dirs.config.join("user-dirs.dirs"),
        format!("XDG_PICTURES_DIR=\"{}\"\n", pictures.display()),
    )
    .unwrap();
    let (skarn, portal_end) = FakeSkarn::start(setup);
    let mut command = portal(dirs);
    command
        .arg("--allow-any-sender")
        .env("WAYLAND_SOCKET", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("HOME", home)
        .env("SKARN_PORTAL_LOG", "off")
        .env("SKARN_PORTAL_NO_XDP_RESTART", "1")
        .env_remove("SKARN_PORTAL_AUTOPICK")
        // Never the desktop's PipeWire.
        .env_remove("PIPEWIRE_REMOTE")
        .env_remove("PIPEWIRE_RUNTIME_DIR")
        .stdin(Stdio::from(OwnedFd::from(portal_end)))
        .stderr(Stdio::piped());
    (skarn, command.spawn().unwrap())
}

/// Waits until the portal owns its name.
async fn serving(client: &Connection) {
    let bus = zbus::fdo::DBusProxy::new(client).await.unwrap();
    let deadline = Instant::now() + PATIENCE;
    while bus.get_name_owner(BUS_NAME.try_into().unwrap()).await.is_err() {
        assert!(Instant::now() < deadline, "the portal did not claim its name");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The screenshot of the screen that the frontend checked lands in `Screenshots` of the pictures
/// directory as a PNG of what the only output shows; PickColor answers the colour of the pixel
/// the user clicked, as the output's frame has it; a dismissed screenshot picker is 1.
#[tokio::test]
async fn the_portal_saves_the_screen_and_picks_colours() {
    let bus = PrivateBus::start();
    let client = bus.connect().await;
    let dirs = Dirs::new();
    let home = tempfile::tempdir().unwrap();
    let one = Setup {
        outputs: small_setup().outputs[..1].to_vec(),
        ..small_setup()
    };
    let (skarn, mut child) = spawn_portal(one, &dirs, home.path(), &bus);
    serving(&client).await;

    let checked = options(vec![
        ("interactive", Value::from(false)),
        ("permission_store_checked", Value::from(true)),
        ("target", Value::from(1u32)),
    ]);
    let (_handle, task) = screenshot(&client, checked);
    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    let saved = uri_path(&results);
    let screenshots = home.path().join("Pictures").join("Screenshots");
    assert_eq!(files(&screenshots), std::slice::from_ref(&saved));
    let (pixels, size) = png_pixels(&saved);
    assert_eq!(size, (64, 32));
    let expected: Vec<u8> = pattern((64, 32))
        .iter()
        .flat_map(|pixel| {
            let [_, red, green, blue] = pixel.to_be_bytes();
            [red, green, blue]
        })
        .collect();
    assert_eq!(pixels, expected);
    assert_eq!(skarn.count("create_session DP-1"), 1, "without the pointer");
    assert_eq!(skarn.count("create_screenshot_picker"), 0, "without asking");

    skarn.with(|skarn, _| {
        skarn.color_answer = ColorAnswer::Pick {
            output: "DP-1".into(),
            x: 5,
            y: 7,
        };
    });
    let (_handle, task) = pick_color(&client);
    let (response, results) = answered(task).await;
    assert_eq!(response, 0);
    let [_, red, green, blue] = pattern((64, 32))[7 * 64 + 5].to_be_bytes();
    let channel = |value: u8| f64::from(value) / 255.0;
    assert_eq!(color(&results), (channel(red), channel(green), channel(blue)));
    assert_eq!(skarn.count("create_color_picker \"x11:2a\""), 1);
    // The picker, which holds Skarn's seat after the pick, went only after the frame was taken.
    skarn.wait_for("skarn_color_picker_v1.destroy").unwrap();
    let requests = skarn.requests();
    let picker = requests
        .iter()
        .position(|line| line.starts_with("create_color_picker"))
        .unwrap();
    let captured = requests[picker..].iter().position(|line| line == "create_session DP-1");
    let destroyed = requests[picker..]
        .iter()
        .position(|line| line == "skarn_color_picker_v1.destroy");
    assert!(captured.unwrap() < destroyed.unwrap(), "{requests:?}");

    skarn.with(|skarn, _| skarn.picker_answer = PickerAnswer::Cancel(CancelReason::Dismissed));
    let (_handle, task) = screenshot(&client, options(vec![("interactive", Value::from(true))]));
    assert_eq!(answered(task).await, (1, Results::new()));
    assert_eq!(skarn.count("create_screenshot_picker"), 1);
    assert_eq!(files(&screenshots).len(), 1);
    assert_eq!(skarn.count(&format!("create_session {ALL_OUTPUTS}")), 0);

    rustix::process::kill_process(rustix::process::Pid::from_child(&child), rustix::process::Signal::TERM).unwrap();
    let status = wait_exit(&mut child).await;
    assert_eq!(status.code(), Some(0), "stderr:\n{}", stderr_of(&mut child));
}
