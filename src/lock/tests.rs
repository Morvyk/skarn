//! The session lock: its decisions (pure: which lock request starts, takes over or is refused,
//! what an `unlock` means, when `locked` is sent), `[lock]`, then on a whole headless compositor
//! (the seat harness made headless, with a render node that renders) as lockers see it: who
//! sees the global, the configure, the blanking and `locked` after a presented frame, what an
//! output shows and captures while locked, a second locker refused whose `unlock_and_destroy`
//! does not unlock, a locker that dies leaving the session locked for a new one to take over.
//! The compositor tests need a render node Skarn can render on; without one they print why and
//! pass.

use std::{
    io::{Read, Write},
    os::{
        fd::AsFd,
        unix::{fs::DirBuilderExt, net::UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use smithay::{
    backend::renderer::element::{Element, Id},
    reexports::wayland_server::{backend::ClientData, Client},
    wayland::{seat::WaylandFocus, security_context::SecurityContext},
};
use wayland_client::{
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_output::WlOutput,
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface as ClientSurface,
    },
    Connection, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::ext::session_lock::v1::client::{
    ext_session_lock_manager_v1::ExtSessionLockManagerV1,
    ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
    ext_session_lock_v1::{self, ExtSessionLockV1 as ClientLock},
};

use super::*;
use crate::{
    backend::{
        device::OutputId,
        headless::{headless_for_tests, HeadlessOutputSpec},
    },
    capture::policy::ClientClass,
    client::{ClientRole, ClientState},
    input::seat_tests::Harness,
};

/*
 * The decisions
 */

#[test]
fn a_lock_request_starts_takes_over_or_is_refused() {
    for auth_failed in [false, true] {
        assert_eq!(lock_request(PhaseKind::Unlocked, auth_failed), LockRequest::Start);
        assert_eq!(
            lock_request(PhaseKind::Abandoned, auth_failed),
            LockRequest::TakeOver,
            "a new locker takes over from one that died"
        );
        assert_eq!(lock_request(PhaseKind::Locking, auth_failed), LockRequest::Refuse);
        assert_eq!(lock_request(PhaseKind::Locked, auth_failed), LockRequest::Refuse);
    }
}

/// The native lock (S2 CMP.14, 03 §6.11.1): a client locker is refused while skarn-auth can open
/// the lock screen.
#[test]
fn client_lock_refused_while_internal() {
    assert_eq!(lock_request(PhaseKind::Internal, false), LockRequest::Refuse);
}

/// ... and takes over, as from a locker that died, once skarn-auth cannot (missing, given up
/// on, PAM unavailable): the session is never left without a way to unlock.
#[test]
fn client_takes_over_when_auth_failed() {
    assert_eq!(lock_request(PhaseKind::Internal, true), LockRequest::TakeOver);
}

/// A frame of the native lock counts for `locked` (and the sleep lock) once it held the lock
/// screen (`with_surface`, from `ShellHost::secure_drawn`), or any locked frame of its
/// generation once the wait passed; a frame of an earlier lock never.
#[test]
fn ready_counts_internal_ui_frames() {
    assert!(
        !lock_ready(3, true, false, [presented(3, false)]),
        "the lock colour only"
    );
    assert!(lock_ready(3, true, false, [presented(3, true)]), "the lock screen");
    assert!(lock_ready(3, true, true, [presented(3, false)]), "after the wait");
    assert!(
        !lock_ready(3, true, true, [presented(2, true)]),
        "an earlier lock's frame"
    );
}

#[test]
fn only_the_holders_own_unlock_unlocks() {
    // Its lock was destroyed by `unlock_and_destroy` and its client is connected.
    assert_eq!(unlock_verdict(false, true), UnlockVerdict::Unlock);
    // Its lock is alive: the request came from a denied locker (Smithay calls `unlock` for it).
    assert_eq!(unlock_verdict(true, true), UnlockVerdict::Refuse);
    assert_eq!(unlock_verdict(true, false), UnlockVerdict::Refuse);
    // Its client is gone (a protocol error killed it): locked, abandoned.
    assert_eq!(unlock_verdict(false, false), UnlockVerdict::Abandon);
}

fn presented(generation: u64, with_surface: bool) -> OutputLockStatus {
    OutputLockStatus {
        dark: false,
        presented: (generation, with_surface),
    }
}

const DARK: OutputLockStatus = OutputLockStatus {
    dark: true,
    presented: (0, false),
};

#[test]
fn locked_waits_for_a_presented_frame_on_every_output() {
    // One output that presented a frame of this lock with its lock surface.
    assert!(lock_ready(3, true, false, [presented(3, true)]));
    // Without its surface: only once the wait is over.
    assert!(!lock_ready(3, true, false, [presented(3, false)]));
    assert!(lock_ready(3, true, true, [presented(3, false)]));
    // A frame of an earlier lock never counts, waited or not.
    assert!(!lock_ready(3, true, true, [presented(2, true)]));
    assert!(!lock_ready(3, true, true, [presented(0, false)]));
    // Every output: one that has not presented holds the others back.
    assert!(!lock_ready(3, true, true, [presented(3, true), presented(2, false)]));
    assert!(lock_ready(3, true, false, [presented(3, true), presented(3, true)]));
}

#[test]
fn dark_outputs_and_an_inactive_session_count_as_locked() {
    // Powered off (or without backend state): it shows nothing.
    assert!(lock_ready(1, true, false, [DARK]));
    assert!(lock_ready(1, true, false, [presented(1, true), DARK]));
    assert!(!lock_ready(1, true, false, [presented(0, false), DARK]));
    // Another VT has the display: nothing of the session is on screen.
    assert!(lock_ready(1, false, false, [presented(0, false)]));
    // No output at all: nothing shows the session.
    assert!(lock_ready(1, true, false, []));
}

#[test]
fn only_regular_clients_may_lock() {
    let classes = [
        ClientClass::Portal,
        ClientClass::Regular,
        ClientClass::Dialog,
        ClientClass::Sandboxed,
        ClientClass::Denied,
    ];
    let allowed: Vec<ClientClass> = classes.into_iter().filter(|class| may_lock(*class)).collect();
    assert_eq!(allowed, [ClientClass::Regular]);
}

#[test]
fn the_lock_table_parses_with_positions() {
    let config: crate::config::Config =
        toml::from_str("[lock]\ncolor = \"#102030\"\nrecovery = [\"swaylock\", \"-f\"]\n").unwrap();
    assert_eq!(
        config.lock,
        LockConfig {
            color: Rgba::rgb(0x10, 0x20, 0x30),
            recovery: Some(Command::Argv(vec!["swaylock".into(), "-f".into()])),
            ..LockConfig::default()
        }
    );
    assert_eq!(
        config.lock.describe(),
        "color=#102030 recovery=\"swaylock -f\" pam_service=skarn-lock pam_config_dir=unset lock_on_sleep=true \
         lock_on_logind_request=true"
    );
    let shell: crate::config::Config = toml::from_str("[lock]\nrecovery = \"qs -c skarn\"\n").unwrap();
    assert_eq!(shell.lock.recovery, Some(Command::Shell("qs -c skarn".into())));
    assert_eq!(shell.lock.color, Rgba::rgb(0, 0, 0));

    assert_eq!(crate::config::Config::without_panel().lock, LockConfig::default());
    assert_eq!(
        LockConfig::default().describe(),
        "color=#000000 recovery=unset pam_service=skarn-lock pam_config_dir=unset lock_on_sleep=true \
         lock_on_logind_request=true"
    );

    let err = toml::from_str::<crate::config::Config>("[lock]\ncolour = \"#000000\"\n").unwrap_err();
    assert!(err.to_string().contains("colour"), "{err}");
    assert!(err.span().is_some(), "the error has a position");
    let err = toml::from_str::<crate::config::Config>("[lock]\ncolor = \"black\"\n").unwrap_err();
    assert!(err.span().is_some(), "{err}");
}

#[test]
fn the_example_config_has_the_lock_defaults() {
    let example = include_str!("../../config.example.toml");
    let config: crate::config::Config = toml::from_str(example).unwrap();
    assert_eq!(config.lock, LockConfig::default());
}

#[test]
fn the_native_locks_keys_parse_with_their_defaults() {
    let defaults = LockConfig::default();
    assert_eq!(defaults.pam_service.as_str(), "skarn-lock");
    assert_eq!(defaults.pam_config_dir, None);
    assert!(defaults.lock_on_sleep);
    assert!(defaults.lock_on_logind_request);

    let config: crate::config::Config = toml::from_str(
        "[lock]\npam_service = \"my.lock_2-test\"\npam_config_dir = \"~/pam\"\nlock_on_sleep = false\n\
         lock_on_logind_request = false\n",
    )
    .unwrap();
    assert_eq!(config.lock.pam_service.as_str(), "my.lock_2-test");
    assert_eq!(
        config.lock.pam_config_dir.as_ref().map(ConfigPath::as_str),
        Some("~/pam")
    );
    assert!(!config.lock.lock_on_sleep && !config.lock.lock_on_logind_request);
    assert_eq!(
        config.lock.describe(),
        "color=#000000 recovery=unset pam_service=my.lock_2-test pam_config_dir=~/pam lock_on_sleep=false \
         lock_on_logind_request=false"
    );
    // `config-get`'s JSON reads back as the same table.
    let json = serde_json::to_value(&config.lock).unwrap();
    assert_eq!(json["pam_service"], "my.lock_2-test");
    assert_eq!(json["pam_config_dir"], "~/pam");
    assert_eq!(serde_json::from_value::<LockConfig>(json).unwrap(), config.lock);
    let unset = serde_json::to_value(LockConfig::default()).unwrap();
    assert_eq!(
        serde_json::from_value::<LockConfig>(unset).unwrap(),
        LockConfig::default()
    );

    for bad in [
        "\"pam/../x\"",
        "\"\"",
        "\"..\"",
        "\"skarn lock\"",
        "\"sk\u{e4}rn\"",
        "true",
    ] {
        let text = format!("[lock]\npam_service = {bad}\n");
        let err = toml::from_str::<crate::config::Config>(&text).unwrap_err();
        let span = err.span().unwrap_or_else(|| panic!("{bad}: no position in {err}"));
        assert_eq!(&text[span], bad, "{err}");
    }
    let long = format!("[lock]\npam_service = \"{}\"\n", "a".repeat(65));
    let err = toml::from_str::<crate::config::Config>(&long).unwrap_err();
    assert!(err.to_string().contains("1 ... 64"), "{err}");
    let longest = format!("[lock]\npam_service = \"{}\"\n", "a".repeat(64));
    toml::from_str::<crate::config::Config>(&longest).unwrap();

    for bad in ["\"relative/pam\"", "\"\"", "\"$FOO/pam\""] {
        let text = format!("[lock]\npam_config_dir = {bad}\n");
        let err = toml::from_str::<crate::config::Config>(&text).unwrap_err();
        assert!(err.span().is_some(), "{bad}: {err}");
    }
    let err = toml::from_str::<crate::config::Config>("[lock]\npam_dir = \"/x\"\n").unwrap_err();
    assert!(err.to_string().contains("pam_dir"), "{err}");
}

#[test]
fn pam_service_names_only_a_file() {
    for good in ["skarn-lock", "login", "a", "x.y_z-0", "..."] {
        assert!(PamService::try_from(good.to_string()).is_ok(), "{good}");
    }
    for bad in ["", ".", "..", "a/b", "/etc/shadow", "a b", "a\nb", "\u{e5}"] {
        assert!(PamService::try_from(bad.to_string()).is_err(), "{bad:?}");
    }
}

#[test]
fn a_pam_directory_must_be_roots_or_the_users_and_writable_by_nobody_else() {
    const USER: u32 = 1000;
    let meta = |uid, mode| PamPathMeta { uid, mode };
    // Directories (S_IFDIR) and files (S_IFREG) alike: only the owner and the write bits count.
    for kind in [0o040_000, 0o100_000] {
        assert_eq!(pam_dir_safe(meta(0, kind | 0o755), USER), Ok(()));
        assert_eq!(pam_dir_safe(meta(USER, kind | 0o700), USER), Ok(()));
        assert_eq!(pam_dir_safe(meta(USER, kind | 0o644), USER), Ok(()));
        assert_eq!(
            pam_dir_safe(meta(0, kind | 0o1755), USER),
            Ok(()),
            "the sticky bit is no write bit"
        );
        // Another owner, whatever the mode.
        assert_eq!(
            pam_dir_safe(meta(1001, kind | 0o700), USER),
            Err(PamPathUnsafe::Owner(1001))
        );
        assert_eq!(
            pam_dir_safe(meta(65534, kind | 0o755), USER),
            Err(PamPathUnsafe::Owner(65534))
        );
        // Group- or world-writable, even when root's.
        assert_eq!(
            pam_dir_safe(meta(0, kind | 0o775), USER),
            Err(PamPathUnsafe::GroupWritable)
        );
        assert_eq!(
            pam_dir_safe(meta(USER, kind | 0o720), USER),
            Err(PamPathUnsafe::GroupWritable)
        );
        assert_eq!(
            pam_dir_safe(meta(0, kind | 0o757), USER),
            Err(PamPathUnsafe::WorldWritable)
        );
        assert_eq!(
            pam_dir_safe(meta(USER, kind | 0o1777), USER),
            Err(PamPathUnsafe::GroupWritable)
        );
        assert_eq!(
            pam_dir_safe(meta(USER, kind | 0o702), USER),
            Err(PamPathUnsafe::WorldWritable)
        );
    }
    // Root checks as root.
    assert_eq!(pam_dir_safe(meta(0, 0o700), 0), Ok(()));
    assert_eq!(pam_dir_safe(meta(1000, 0o700), 0), Err(PamPathUnsafe::Owner(1000)));
}

#[test]
fn check_config_refuses_an_unsafe_pam_directory_on_disk() {
    use std::os::unix::fs::PermissionsExt;

    let user = rustix::process::getuid().as_raw();
    let dir = Dir::new("pam-dir-safe");
    let pam = dir.0.join("pam.d");
    std::fs::DirBuilder::new().mode(0o755).create(&pam).unwrap();
    let service = PamService::default();
    assert_eq!(
        check_pam_config_dir(&pam, &service, user),
        Ok(()),
        "no service file yet is fine"
    );
    let file = pam.join("skarn-lock");
    std::fs::write(&file, "auth required pam_unix.so\naccount required pam_unix.so\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(check_pam_config_dir(&pam, &service, user), Ok(()));

    // A group-writable directory, then a world-writable service file.
    std::fs::set_permissions(&pam, std::fs::Permissions::from_mode(0o775)).unwrap();
    let err = check_pam_config_dir(&pam, &service, user).unwrap_err();
    assert!(err.contains("group may write"), "{err}");
    std::fs::set_permissions(&pam, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o646)).unwrap();
    let err = check_pam_config_dir(&pam, &service, user).unwrap_err();
    assert!(
        err.contains("skarn-lock") && err.contains("everyone may write"),
        "{err}"
    );
    // Another service is not looked at.
    let other = PamService::try_from("other".to_string()).unwrap();
    assert_eq!(check_pam_config_dir(&pam, &other, user), Ok(()));

    // Not there, or not a directory.
    assert!(check_pam_config_dir(&dir.0.join("missing"), &service, user)
        .unwrap_err()
        .contains("cannot be read"));
    assert!(check_pam_config_dir(&file, &service, user)
        .unwrap_err()
        .contains("not a directory"));
    // Another owner (the tests run as the user, so a directory of theirs belongs to another user
    // when checked on behalf of some other uid; skipped as root, whose files every check allows).
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    if user != 0 {
        let err = check_pam_config_dir(&pam, &service, user + 1).unwrap_err();
        assert!(err.contains(&format!("owned by uid {user}")), "{err}");
    }

    // Through the config, as --check-config asks.
    let config = LockConfig {
        pam_config_dir: Some(ConfigPath::try_from(pam.display().to_string()).unwrap()),
        ..LockConfig::default()
    };
    assert_eq!(config.pam_config_dir_problem(), None);
    std::fs::set_permissions(&pam, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(config.pam_config_dir_problem().is_some());
    assert_eq!(
        LockConfig::default().pam_config_dir_problem(),
        None,
        "unset: the system's directory"
    );
}

#[test]
fn an_output_that_was_never_locked_has_no_view() {
    let physical = smithay::output::PhysicalProperties {
        size: (600, 340).into(),
        subpixel: smithay::output::Subpixel::Unknown,
        make: "Skarn".into(),
        model: "Test".into(),
        serial_number: String::new(),
    };
    let output = Output::new("DP-1".into(), physical);
    assert!(lock_view(&output).is_none());
    set_lock_view(
        &output,
        Some(LockView {
            surface: None,
            color: Color32F::new(0.0, 0.0, 0.0, 1.0),
            generation: 4,
        }),
    );
    assert_eq!(lock_view(&output).map(|view| view.generation), Some(4));
    set_lock_view(&output, None);
    assert!(lock_view(&output).is_none());
}

/*
 * The compositor
 */

/// The seat harness made headless, with one 320x240 output that has shown its first frame.
fn headless() -> Option<(Harness, Output)> {
    let mut harness = Harness::new()?;
    if let Err(why) = headless_for_tests(&mut harness.state) {
        eprintln!("skipped: {why}");
        return None;
    }
    let spec = HeadlessOutputSpec::parse("HEADLESS-1=320x240@60").unwrap();
    let output = harness
        .state
        .add_headless_output(&spec)
        .expect("the output is added")
        .expect("the output is enabled");
    let before = sink_presented(&harness, &output);
    pump_until(&mut harness, "the first frame", |state| {
        state.backend.devices.values().any(|device| {
            device
                .surfaces
                .values()
                .any(|surface| surface.sink.headless().is_some_and(|sink| sink.presented > before))
        })
    });
    Some((harness, output))
}

/// Frames presented on `output`.
fn sink_presented(harness: &Harness, output: &Output) -> u64 {
    let id = output.user_data().get::<OutputId>().copied().expect("a backend output");
    harness.state.backend.devices[&id.node].surfaces[&id.crtc]
        .sink
        .headless()
        .expect("a headless sink")
        .presented
}

/// Turns the event loop, with the per-turn steps of the main loop that the lock needs, until
/// `done` holds.
fn pump_until(harness: &mut Harness, what: &str, mut done: impl FnMut(&mut Skarn) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done(&mut harness.state) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        turn(harness);
    }
}

/// One turn of the main loop (the parts the lock takes part in).
fn turn(harness: &mut Harness) {
    harness
        .event_loop
        .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
        .expect("the event loop dispatches");
    harness.state.space.refresh();
    harness.state.lock_refresh();
    harness.state.refresh_focus();
    harness
        .state
        .display_handle
        .flush_clients()
        .expect("the clients are flushed");
}

/// Turns the event loop for `time`.
fn pump_for(harness: &mut Harness, time: Duration) {
    let until = Instant::now() + time;
    pump_until(harness, "time to pass", |_| Instant::now() >= until);
}

/// A private directory for the socket and the readbacks, removed when dropped.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("sk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A connection to the test control socket, for readbacks.
struct TestSocket {
    stream: UnixStream,
    buffer: Vec<u8>,
    next_id: u64,
}

impl TestSocket {
    fn connect(harness: &mut Harness, path: &Path) -> TestSocket {
        harness.state.start_test_socket(path).expect("the test socket listens");
        let stream = UnixStream::connect(path).expect("the test socket accepts");
        stream.set_nonblocking(true).unwrap();
        TestSocket {
            stream,
            buffer: Vec::new(),
            next_id: 1,
        }
    }

    fn request(&mut self, harness: &mut Harness, mut request: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        request["id"] = json!(id);
        let mut line = request.to_string();
        line.push('\n');
        self.stream.write_all(line.as_bytes()).unwrap();
        let mut reply = None;
        pump_until(harness, "a test socket reply", |_| {
            let mut chunk = [0u8; 4096];
            loop {
                match self.stream.read(&mut chunk) {
                    Ok(0) => panic!("the test socket closed"),
                    Ok(n) => self.buffer.extend_from_slice(&chunk[..n]),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(err) => panic!("reading the test socket: {err}"),
                }
            }
            while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                let value: Value = serde_json::from_slice(&line).unwrap();
                if value["id"] == json!(id) {
                    reply = Some(value);
                }
            }
            reply.is_some()
        });
        let reply = reply.unwrap();
        assert!(reply.get("error").is_none(), "{request}: {reply}");
        reply["ok"].clone()
    }

    /// The pixels (RGB, 8-bit) of a readback of `output`.
    fn readback(&mut self, harness: &mut Harness, dir: &Dir, output: &str) -> Vec<[u8; 3]> {
        let path = dir.0.join(format!("readback-{}.png", self.next_id));
        self.request(harness, json!({"verb": "readback", "output": output, "path": path}));
        let bytes = std::fs::read(&path).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut buf).unwrap();
        buf.truncate(frame.buffer_size());
        buf.chunks_exact(3).map(|rgb| [rgb[0], rgb[1], rgb[2]]).collect()
    }
}

/// The share of `pixels` that are `colour`.
fn share(pixels: &[[u8; 3]], colour: [u8; 3]) -> f64 {
    pixels.iter().filter(|pixel| **pixel == colour).count() as f64 / pixels.len() as f64
}

/*
 * A locker
 */

/// What a locker received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    locked: bool,
    finished: bool,
    /// The sizes its lock surfaces were configured to, in order.
    configures: Vec<(u32, u32)>,
    /// Draws every configured lock surface in this colour (B, G, R, A in memory), if set.
    draw: Option<[u8; 4]>,
    shm: Option<WlShm>,
}

impl wayland_client::Dispatch<WlRegistry, ()> for Seen {
    fn event(
        seen: &mut Self,
        _registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            seen.globals.push((name, interface, version));
        }
    }
}

impl wayland_client::Dispatch<WlCallback, ()> for Seen {
    fn event(
        seen: &mut Self,
        _callback: &WlCallback,
        _event: wayland_client::protocol::wl_callback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        seen.syncs += 1;
    }
}

impl wayland_client::Dispatch<ClientLock, ()> for Seen {
    fn event(
        seen: &mut Self,
        _lock: &ClientLock,
        event: ext_session_lock_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => seen.locked = true,
            ext_session_lock_v1::Event::Finished => seen.finished = true,
            _ => {}
        }
    }
}

impl wayland_client::Dispatch<ExtSessionLockSurfaceV1, ClientSurface> for Seen {
    fn event(
        seen: &mut Self,
        lock_surface: &ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        surface: &ClientSurface,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let ext_session_lock_surface_v1::Event::Configure { serial, width, height } = event else {
            return;
        };
        seen.configures.push((width, height));
        lock_surface.ack_configure(serial);
        let (Some(pixel), Some(shm)) = (seen.draw, seen.shm.as_ref()) else {
            return;
        };
        fill(shm, qh, surface, width as i32, height as i32, pixel);
    }
}

/// Attaches a `width` × `height` buffer of `pixel` (B, G, R, A in memory) to `surface` and
/// commits it.
fn fill(shm: &WlShm, qh: &QueueHandle<Seen>, surface: &ClientSurface, width: i32, height: i32, pixel: [u8; 4]) {
    let fd = rustix::fs::memfd_create("skarn-lock-test", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    let size = width * height * 4;
    rustix::fs::ftruncate(&fd, size as u64).unwrap();
    let pixels: Vec<u8> = pixel.iter().copied().cycle().take(size as usize).collect();
    rustix::io::pwrite(&fd, &pixels, 0).unwrap();
    let pool = shm.create_pool(fd.as_fd(), size, qh, ());
    let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, width, height);
    surface.commit();
}

wayland_client::delegate_noop!(Seen: ignore WlOutput);
wayland_client::delegate_noop!(Seen: ignore WlShm);
wayland_client::delegate_noop!(Seen: WlShmPool);
wayland_client::delegate_noop!(Seen: ignore WlBuffer);
wayland_client::delegate_noop!(Seen: WlCompositor);
wayland_client::delegate_noop!(Seen: ignore ClientSurface);
wayland_client::delegate_noop!(Seen: ExtSessionLockManagerV1);

const MANAGER: &str = "ext_session_lock_manager_v1";

/// A client of the compositor that may lock the session.
struct Locker {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
    lock: Option<ClientLock>,
    surfaces: Vec<(ExtSessionLockSurfaceV1, ClientSurface)>,
    /// Its server side.
    client: Client,
}

impl Locker {
    fn connect(harness: &mut Harness, data: std::sync::Arc<dyn ClientData>) -> Locker {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        let server = harness
            .state
            .display_handle
            .insert_client(server, data)
            .expect("the client is inserted");
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut locker = Locker {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
            lock: None,
            surfaces: Vec::new(),
            client: server,
        };
        assert!(locker.sync(harness));
        locker
    }

    fn with_role(harness: &mut Harness, role: ClientRole) -> Locker {
        Locker::connect(harness, std::sync::Arc::new(ClientState::with_role(role)))
    }

    /// A regular client that draws its lock surfaces in `pixel` (B, G, R, A), if set.
    fn regular(harness: &mut Harness, pixel: Option<[u8; 4]>) -> Locker {
        let mut locker = Locker::with_role(harness, ClientRole::Regular);
        locker.seen.draw = pixel;
        locker.seen.shm = Some(locker.bind("wl_shm", 1));
        locker
    }

    /// Sends what is queued and returns once the compositor answered everything; `false` when
    /// the connection died (a protocol error).
    fn sync(&mut self, harness: &mut Harness) -> bool {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            if self.conn.flush().is_err() {
                return false;
            }
            pump_for(harness, Duration::from_millis(2));
            if self.queue.blocking_dispatch(&mut self.seen).is_err() {
                return false;
            }
            if self.seen.syncs > syncs {
                return true;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    fn offered(&self, interface: &str) -> Option<u32> {
        self.seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .map(|(_, _, version)| *version)
    }

    fn bind<I: Proxy + 'static>(&self, interface: &str, version: u32) -> I
    where
        Seen: wayland_client::Dispatch<I, ()>,
    {
        let name = self
            .seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .unwrap_or_else(|| panic!("{interface} is not listed"))
            .0;
        self.registry.bind(name, version, &self.qh, ())
    }

    /// Asks for the lock, with a lock surface on every output.
    fn lock(&mut self, harness: &mut Harness) {
        let manager: ExtSessionLockManagerV1 = self.bind(MANAGER, 1);
        let compositor: WlCompositor = self.bind("wl_compositor", 4);
        let output: WlOutput = self.bind("wl_output", 4);
        let lock = manager.lock(&self.qh, ());
        let surface = compositor.create_surface(&self.qh, ());
        let lock_surface = lock.get_lock_surface(&surface, &output, &self.qh, surface.clone());
        self.surfaces.push((lock_surface, surface));
        self.lock = Some(lock);
        assert!(self.sync(harness));
    }

    /// Waits for `locked` (or `finished`).
    fn wait_locked(&mut self, harness: &mut Harness) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.seen.locked && !self.seen.finished {
            assert!(Instant::now() < deadline, "no locked event");
            assert!(self.sync(harness), "the locker's connection lasts");
        }
    }

    /// `unlock_and_destroy`; whether the connection lasted.
    fn unlock(&mut self, harness: &mut Harness) -> bool {
        let lock = self.lock.take().expect("a lock");
        lock.unlock_and_destroy();
        self.sync(harness)
    }
}

/// The keyboard's focus.
fn keyboard_focus(harness: &Harness) -> Option<KeyboardFocusTarget> {
    harness
        .state
        .seat
        .get_keyboard()
        .and_then(|keyboard| keyboard.current_focus())
}

const RED: [u8; 4] = [0, 0, 255, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];

/// A red window, mapped and focused, from a client of the seat harness.
fn red_window(harness: &mut Harness) -> (crate::input::seat_tests::App, smithay::desktop::Window) {
    let mut app = harness.connect();
    app.window_filled(harness, 100, 80, RED);
    pump_until(harness, "the window to map", |state| {
        state.space.elements().next().is_some()
    });
    let window = harness.state.space.elements().next().cloned().unwrap();
    assert!(keyboard_focus(harness).is_some_and(|focus| focus.same_window(&window)));
    (app, window)
}

#[test]
fn the_manager_is_offered_to_regular_clients_only() {
    let Some((mut harness, _output)) = headless() else {
        return;
    };
    let regular = Locker::with_role(&mut harness, ClientRole::Regular);
    assert_eq!(regular.offered(MANAGER), Some(1));
    let sandboxed = ClientRole::Sandboxed(SecurityContext {
        sandbox_engine: Some("org.flatpak".into()),
        app_id: Some("org.example.App".into()),
        instance_id: Some("1".into()),
        creator_client_id: regular.client.id(),
    });
    for (who, role) in [
        ("sandboxed", sandboxed),
        ("dialog", ClientRole::PortalDialog { dialog: 1 }),
        ("portal", ClientRole::Portal),
    ] {
        let peer = Locker::with_role(&mut harness, role);
        assert!(peer.offered("wl_output").is_some(), "{who} lists the globals");
        assert_eq!(peer.offered(MANAGER), None, "{who}");
    }
}

#[test]
fn a_lock_blanks_at_once_and_is_confirmed_once_its_surface_is_on_screen() {
    let Some((mut harness, output)) = headless() else {
        return;
    };
    let dir = Dir::new("lock-blank");
    let mut socket = TestSocket::connect(&mut harness, &dir.0.join("test.sock"));
    let (_app, window) = red_window(&mut harness);
    pump_for(&mut harness, Duration::from_millis(50));
    let desktop = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert!(share(&desktop, [255, 0, 0]) > 0.05, "the window shows");

    // A locker that has not drawn yet: blanked at once, `locked` not before a frame shows it.
    let mut locker = Locker::regular(&mut harness, None);
    locker.lock(&mut harness);
    assert!(harness.state.is_locked());
    assert_eq!(locker.seen.configures, [(320, 240)], "the output's size");
    assert!(
        keyboard_focus(&harness).is_none(),
        "nobody has the keyboard until a lock surface maps"
    );
    assert!(lock_view(&output).is_some());
    let blank = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert_eq!(share(&blank, [255, 0, 0]), 0.0, "nothing of the session shows");
    assert!(share(&blank, [0, 0, 0]) > 0.9, "[lock] color");

    // Without a surface it is confirmed after the wait, once a blank frame was on screen.
    locker.wait_locked(&mut harness);
    assert!(locker.seen.locked && !locker.seen.finished);
    assert_eq!(harness.state.lock.phase(), PhaseKind::Locked);

    // The surface drawn now shows, and gets the keyboard.
    let shm = locker.seen.shm.clone().unwrap();
    fill(&shm, &locker.qh, &locker.surfaces[0].1, 320, 240, BLUE);
    assert!(locker.sync(&mut harness));
    pump_until(&mut harness, "the lock surface to take the keyboard", |state| {
        matches!(
            state.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus()),
            Some(KeyboardFocusTarget::Lock(_))
        )
    });
    pump_for(&mut harness, Duration::from_millis(50));
    let locked = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert!(share(&locked, [0, 0, 255]) > 0.9, "the lock surface fills the output");
    assert_eq!(share(&locked, [255, 0, 0]), 0.0);

    // A click on the window's place does not reach it, nor move the keyboard.
    let place = harness.state.space.element_geometry(&window).unwrap().loc.to_f64() + Point::from((10.0, 10.0));
    harness
        .state
        .pointer_motion_to(place, 1, crate::input::InputSource::Physical);
    assert!(
        !harness
            .state
            .surface_under(place)
            .is_some_and(|(surface, _)| Some(surface) == window.wl_surface().map(|surface| surface.into_owned())),
        "only the lock surface is under the pointer"
    );
    harness.state.pointer_button(
        0x110,
        smithay::backend::input::ButtonState::Pressed,
        2,
        crate::input::InputSource::Physical,
    );
    harness.state.pointer_button(
        0x110,
        smithay::backend::input::ButtonState::Released,
        3,
        crate::input::InputSource::Physical,
    );
    assert!(matches!(keyboard_focus(&harness), Some(KeyboardFocusTarget::Lock(_))));
    // A window path that asks for the keyboard is recorded for the unlock.
    harness
        .state
        .focus_window(&window, smithay::utils::SERIAL_COUNTER.next_serial());
    assert!(matches!(keyboard_focus(&harness), Some(KeyboardFocusTarget::Lock(_))));

    // The unlock: the session shows again, the window has the keyboard back.
    assert!(locker.unlock(&mut harness), "a valid unlock");
    pump_until(&mut harness, "the unlock", |state| !state.is_locked());
    assert!(lock_view(&output).is_none());
    assert!(keyboard_focus(&harness).is_some_and(|focus| focus.same_window(&window)));
    pump_for(&mut harness, Duration::from_millis(50));
    let back = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert!(share(&back, [255, 0, 0]) > 0.05, "the window shows again");
}

/// A mirror ([`crate::mirror`]) shows what its screen shows: while the session is locked that is
/// the lock or nothing, and `locked` waits for the mirror's frame as for every output's.
#[test]
fn a_mirror_shows_the_lock_or_nothing_and_locked_waits_for_it() {
    let Some((mut harness, _output)) = headless() else {
        return;
    };
    harness.state.config =
        crate::config::parse("[general]\npanel = false\n[outputs.\"HDMI-A-1\"]\nmirror = \"HEADLESS-1\"\n").unwrap();
    let spec = HeadlessOutputSpec::parse("HDMI-A-1=320x240@60").unwrap();
    harness.state.add_headless_output(&spec).expect("the output is added");
    pump_until(&mut harness, "the second monitor to mirror the first", |state| {
        state.mirror_of("HDMI-A-1").as_deref() == Some("HEADLESS-1")
    });
    let mirror = harness.state.mirror_outputs().remove(0);
    let dir = Dir::new("lock-mirror");
    let mut socket = TestSocket::connect(&mut harness, &dir.0.join("test.sock"));
    let (_app, _window) = red_window(&mut harness);
    pump_for(&mut harness, Duration::from_millis(80));
    let desktop = socket.readback(&mut harness, &dir, "HDMI-A-1");
    assert!(share(&desktop, [255, 0, 0]) > 0.05, "the mirror shows the window");

    // A locker that has not drawn yet: nothing of the session on the mirror either, and
    // `locked` only once the mirror showed a frame of this lock.
    let mut locker = Locker::regular(&mut harness, None);
    locker.lock(&mut harness);
    assert!(harness.state.is_locked());
    let generation = harness.state.lock.current_generation();
    assert!(
        harness.state.lock_presented(&mirror).is_some_and(|(of, _)| of < generation) || !locker.seen.locked,
        "not confirmed before the mirror showed the lock"
    );
    locker.wait_locked(&mut harness);
    assert!(locker.seen.locked && !locker.seen.finished);
    assert!(
        harness.state.lock_presented(&mirror).is_some_and(|(of, _)| of >= generation),
        "the mirror showed a frame of the lock before it was confirmed"
    );
    let blank = socket.readback(&mut harness, &dir, "HDMI-A-1");
    assert_eq!(share(&blank, [255, 0, 0]), 0.0, "nothing of the session shows on the mirror");
    assert!(share(&blank, [0, 0, 0]) > 0.9, "[lock] color");

    // The lock surface, once drawn, is what the mirror shows.
    let shm = locker.seen.shm.clone().unwrap();
    fill(&shm, &locker.qh, &locker.surfaces[0].1, 320, 240, BLUE);
    assert!(locker.sync(&mut harness));
    pump_for(&mut harness, Duration::from_millis(100));
    let locked = socket.readback(&mut harness, &dir, "HDMI-A-1");
    assert!(share(&locked, [0, 0, 255]) > 0.9, "the lock surface fills the mirror");
    assert_eq!(share(&locked, [255, 0, 0]), 0.0);

    // A mirror that is asked for a frame while it has no picture of this lock draws black: the
    // picture of the session it had before is not one.
    let mut again = Locker::regular(&mut harness, None);
    assert!(locker.unlock(&mut harness), "a valid unlock");
    pump_until(&mut harness, "the unlock", |state| !state.is_locked());
    pump_for(&mut harness, Duration::from_millis(100));
    let back = socket.readback(&mut harness, &dir, "HDMI-A-1");
    assert!(share(&back, [255, 0, 0]) > 0.05, "the window shows again on the mirror");
    again.lock(&mut harness);
    again.wait_locked(&mut harness);
    let relocked = socket.readback(&mut harness, &dir, "HDMI-A-1");
    assert_eq!(share(&relocked, [255, 0, 0]), 0.0, "locked again: nothing of the session");
}

#[test]
fn a_locked_output_shows_and_captures_only_its_lock_surface_and_the_pointer() {
    let Some((mut harness, output)) = headless() else {
        return;
    };
    let (_app, window) = red_window(&mut harness);
    let mut locker = Locker::regular(&mut harness, Some(GREEN));
    locker.lock(&mut harness);
    locker.wait_locked(&mut harness);
    pump_until(&mut harness, "the lock surface to show", |_| {
        lock_view(&output).is_some_and(|view| view.surface.is_some())
    });
    let lock_surface = lock_view(&output).and_then(|view| view.surface).unwrap();
    let window_surface = window.wl_surface().map(|surface| surface.into_owned()).unwrap();

    // The list an output capture draws (`capture::scene`), from the same function the display's
    // comes from.
    let scale = smithay::utils::Scale::from(1.0);
    let sdr = crate::color::OutputColorState::SDR;
    let id = output.user_data().get::<OutputId>().copied().unwrap();
    let state = &mut harness.state;
    let device = state.backend.devices.get_mut(&id.node).unwrap();
    let (elements, clear, content) = crate::backend::render_elements::output_elements_at(
        &output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        &mut device.renderer,
        &sdr,
        scale,
        None,
    );
    let ids: Vec<Id> = elements.iter().map(|element| element.id().clone()).collect();
    assert_eq!(
        ids,
        [Id::from_wayland_resource(&lock_surface)],
        "the lock surface, no window, no decoration"
    );
    assert!(!ids.contains(&Id::from_wayland_resource(&window_surface)));
    assert_eq!(clear, Rgba::rgb(0, 0, 0).to_color32f(), "[lock] color");
    assert_eq!(content.lock, Some((state.lock.current_generation(), true)));

    // The pointer (the display's `custom` elements) stays in front.
    let pointer_like =
        crate::backend::render_elements::SkarnRenderElement::Solid(crate::backend::render_elements::ColorManaged::new(
            smithay::backend::renderer::element::solid::SolidColorRenderElement::new(
                Id::new(),
                smithay::utils::Rectangle::from_size((4, 4).into()),
                smithay::backend::renderer::utils::CommitCounter::default(),
                Color32F::new(1.0, 1.0, 1.0, 1.0),
                smithay::backend::renderer::element::Kind::Cursor,
            ),
            crate::color::ImageDescription::SDR_SRGB,
            &sdr,
        ));
    let pointer_id = pointer_like.id().clone();
    let (elements, _, _) = crate::backend::render_elements::output_elements_at(
        &output,
        &state.space,
        &mut state.decorations,
        vec![pointer_like],
        &mut device.renderer,
        &sdr,
        scale,
        None,
    );
    let ids: Vec<Id> = elements.iter().map(|element| element.id().clone()).collect();
    assert_eq!(ids, [pointer_id, Id::from_wayland_resource(&lock_surface)]);

    // Once unlocked, the window is back in the list.
    assert!(locker.unlock(&mut harness));
    pump_until(&mut harness, "the unlock", |state| !state.is_locked());
    let state = &mut harness.state;
    let device = state.backend.devices.get_mut(&id.node).unwrap();
    let (elements, _, content) = crate::backend::render_elements::output_elements_at(
        &output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        &mut device.renderer,
        &sdr,
        scale,
        None,
    );
    assert!(content.lock.is_none());
    assert!(elements
        .iter()
        .any(|element| *element.id() == Id::from_wayland_resource(&window_surface)));
}

#[test]
fn a_second_locker_is_refused_and_its_unlock_does_not_unlock() {
    let Some((mut harness, _output)) = headless() else {
        return;
    };
    let (_app, window) = red_window(&mut harness);
    let mut first = Locker::regular(&mut harness, Some(BLUE));
    first.lock(&mut harness);
    first.wait_locked(&mut harness);
    assert_eq!(harness.state.lock.phase(), PhaseKind::Locked);

    // A second lock while the first holds the session: `finished` at once.
    let mut second = Locker::regular(&mut harness, Some(GREEN));
    second.lock(&mut harness);
    assert!(second.seen.finished, "refused");
    assert!(!second.seen.locked);
    assert!(
        second.seen.configures.iter().all(|size| *size == (0, 0)),
        "its surfaces are never sized: {:?}",
        second.seen.configures
    );

    // Its unlock_and_destroy is a protocol error (Smithay calls `unlock` all the same): the
    // session stays locked.
    assert!(!second.unlock(&mut harness), "invalid_unlock ends the connection");
    for _ in 0..5 {
        turn(&mut harness);
    }
    assert!(harness.state.is_locked(), "a denied locker cannot unlock the session");
    assert_eq!(harness.state.lock.phase(), PhaseKind::Locked);

    // The holder's own unlock does.
    assert!(first.unlock(&mut harness));
    pump_until(&mut harness, "the unlock", |state| !state.is_locked());
    assert!(keyboard_focus(&harness).is_some_and(|focus| focus.same_window(&window)));
}

/// Qt's lock screen at the unlock sends, in one go, `unlock_and_destroy`, the destruction of
/// each lock surface and a commit of its bare `wl_surface` with a null buffer. Smithay's check
/// for lock surfaces, still on the surface, refused the null buffer with a protocol error on the
/// dead lock surface and disconnected the whole shell. A lock surface the lock holds is still
/// checked.
#[test]
fn a_lock_surface_let_go_at_the_unlock_may_drop_its_buffer() {
    let Some((mut harness, _output)) = headless() else {
        return;
    };
    let mut locker = Locker::regular(&mut harness, Some(BLUE));
    locker.lock(&mut harness);
    locker.wait_locked(&mut harness);

    let lock = locker.lock.take().expect("a lock");
    let (lock_surface, surface) = locker.surfaces.pop().expect("a lock surface");
    lock.unlock_and_destroy();
    lock_surface.destroy();
    surface.attach(None, 0, 0);
    surface.commit();
    assert!(locker.sync(&mut harness), "the locker is still connected");
    pump_until(&mut harness, "the unlock", |state| !state.is_locked());
    // A later commit of the bare surface too.
    surface.attach(None, 0, 0);
    surface.commit();
    assert!(locker.sync(&mut harness), "the locker is still connected");

    // The lock surface of a lock that holds the session may not drop its buffer.
    let mut locker = Locker::regular(&mut harness, Some(BLUE));
    locker.lock(&mut harness);
    locker.wait_locked(&mut harness);
    let surface = locker.surfaces[0].1.clone();
    surface.attach(None, 0, 0);
    surface.commit();
    assert!(
        !locker.sync(&mut harness),
        "a null buffer on a lock surface is a protocol error"
    );
}

#[test]
fn a_dead_locker_leaves_the_session_locked_for_a_new_one_to_take_over() {
    let Some((mut harness, output)) = headless() else {
        return;
    };
    let dir = Dir::new("lock-recovery");
    let mut socket = TestSocket::connect(&mut harness, &dir.0.join("test.sock"));
    let marker = dir.0.join("recovered");
    harness.state.config.lock.recovery = Some(Command::Argv(vec![
        "touch".into(),
        marker.to_string_lossy().into_owned(),
    ]));
    harness.state.config.lock.color = Rgba::rgb(0x40, 0x00, 0x40);
    let (_app, window) = red_window(&mut harness);
    let mut first = Locker::regular(&mut harness, Some(BLUE));
    first.lock(&mut harness);
    first.wait_locked(&mut harness);
    let generation = harness.state.lock.current_generation();

    // It dies (`kill -9`): the session stays locked, on [lock] color, and the recovery runs.
    drop(first);
    pump_until(&mut harness, "the locker's death to be noticed", |state| {
        state.lock.phase() == PhaseKind::Abandoned
    });
    assert!(harness.state.is_locked());
    assert!(keyboard_focus(&harness).is_none(), "nobody has the keyboard");
    pump_until(&mut harness, "the recovery command", |_| marker.exists());
    pump_for(&mut harness, Duration::from_millis(50));
    let abandoned = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert!(share(&abandoned, [0x40, 0x00, 0x40]) > 0.9, "[lock] color");
    assert_eq!(share(&abandoned, [255, 0, 0]), 0.0, "nothing of the session");
    // Keys go nowhere (no lock surface has the keyboard) and focus requests wait for the unlock.
    harness
        .state
        .focus_window(&window, smithay::utils::SERIAL_COUNTER.next_serial());
    assert!(keyboard_focus(&harness).is_none());

    // A new locker takes over: same lock, then its unlock unlocks.
    let mut second = Locker::regular(&mut harness, Some(GREEN));
    second.lock(&mut harness);
    second.wait_locked(&mut harness);
    assert!(second.seen.locked && !second.seen.finished, "it took over");
    assert_eq!(harness.state.lock.current_generation(), generation);
    assert_eq!(second.seen.configures, [(320, 240)]);
    pump_until(&mut harness, "its surface to show", |_| {
        lock_view(&output).is_some_and(|view| view.surface.is_some())
    });
    pump_for(&mut harness, Duration::from_millis(50));
    let taken = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert!(share(&taken, [0, 255, 0]) > 0.9, "the new lock screen");
    assert!(second.unlock(&mut harness));
    pump_until(&mut harness, "the unlock", |state| !state.is_locked());
    assert!(keyboard_focus(&harness).is_some_and(|focus| focus.same_window(&window)));
}

#[test]
fn keys_while_locked_reach_the_lock_surface_and_when_locked_binds_only() {
    let Some((mut harness, _output)) = headless() else {
        return;
    };
    let (_app, _window) = red_window(&mut harness);
    // Super+Shift+E (exit) is not when-locked by default; Super+F12 as a when-locked exit is.
    let mut locker = Locker::regular(&mut harness, Some(BLUE));
    locker.lock(&mut harness);
    locker.wait_locked(&mut harness);
    pump_until(&mut harness, "the lock surface to take the keyboard", |state| {
        matches!(
            state.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus()),
            Some(KeyboardFocusTarget::Lock(_))
        )
    });
    harness.super_shift_e(crate::input::InputSource::Physical, true);
    assert!(harness.state.running, "the exit bind does not fire while locked");
    assert!(
        harness.state.suppressed_keys.is_empty(),
        "the keys went to the lock surface"
    );

    let config: crate::config::Config =
        toml::from_str("[binds]\n\"Super+Shift+E\" = { exit = {}, when-locked = true }\n").unwrap();
    harness.state.binds = crate::config::compile_binds(&config);
    harness.super_shift_e(crate::input::InputSource::Physical, true);
    assert!(!harness.state.running, "a when-locked bind fires");
    assert!(locker.unlock(&mut harness));
}

/// A dialog of Skarn's own that shows an empty card and answers nothing.
struct Card;

impl crate::ui::Dialog for Card {
    fn layout(
        &self,
        _theme: &crate::ui::kit::Theme,
        _state: &crate::ui::kit::WidgetState,
        _host: smithay::utils::Size<i32, Logical>,
    ) -> crate::ui::kit::Frame {
        crate::ui::kit::Frame::new((200, 100).into())
    }

    fn activate(
        &mut self,
        _id: crate::ui::kit::WidgetId,
        _how: crate::ui::Activation,
        _now: Duration,
    ) -> crate::ui::Reaction {
        crate::ui::Reaction::Ignored
    }
}

#[test]
fn dialogs_are_suspended_while_locked_and_come_back_at_unlock() {
    let Some((mut harness, _output)) = headless() else {
        return;
    };
    let (_app, window) = red_window(&mut harness);
    let owner = crate::ui::ModalOwner::Picker(smithay::reexports::wayland_server::backend::ObjectId::null());
    harness.state.ui_open(crate::ui::Modal::new(Card), owner.clone(), None);
    assert!(harness.state.ui.is_modal());
    assert!(keyboard_focus(&harness).is_none(), "the dialog holds the keyboard");

    // Locked: the dialog gives the seat to the lock screen and draws nothing; keys go to the
    // lock surface.
    let mut locker = Locker::regular(&mut harness, Some(BLUE));
    locker.lock(&mut harness);
    locker.wait_locked(&mut harness);
    assert!(!harness.state.ui.is_modal() && harness.state.ui.is_suspended());
    let keyboard = harness.state.seat.get_keyboard().unwrap();
    assert!(!keyboard.is_grabbed() && !harness.state.pointer.is_grabbed());
    pump_until(&mut harness, "the lock surface to take the keyboard", |state| {
        matches!(
            state.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus()),
            Some(KeyboardFocusTarget::Lock(_))
        )
    });
    harness.key(
        38,
        smithay::backend::input::KeyState::Pressed,
        crate::input::InputSource::Physical,
        true,
    );
    harness.key(
        38,
        smithay::backend::input::KeyState::Released,
        crate::input::InputSource::Physical,
        true,
    );
    assert!(
        harness.state.suppressed_keys.is_empty(),
        "the key went to the lock surface"
    );

    // A dialog asked for meanwhile waits: nothing shows over the lock screen.
    let second = crate::ui::ModalOwner::Shortcuts(smithay::reexports::wayland_server::backend::ObjectId::null());
    harness.state.ui_open(crate::ui::Modal::new(Card), second.clone(), None);
    assert!(!harness.state.ui.is_modal());
    assert_eq!(harness.state.ui.modals().count(), 2);

    // Unlocked: the dialog has the seat again.
    assert!(locker.unlock(&mut harness));
    pump_until(&mut harness, "the unlock", |state| !state.is_locked());
    assert!(harness.state.ui.is_modal() && !harness.state.ui.is_suspended());
    assert!(keyboard.is_grabbed(), "the dialogs grabbed the keyboard again");
    assert!(keyboard_focus(&harness).is_none());

    // When both close, the window the user was in gets the keyboard back.
    harness.state.ui.cancel(owner, crate::ui::Cancel::Dismissed);
    harness.state.ui_apply();
    assert!(harness.state.ui.is_modal(), "the second dialog shows");
    harness.state.ui.cancel(second, crate::ui::Cancel::Dismissed);
    harness.state.ui_apply();
    assert!(!harness.state.ui.is_modal());
    assert!(keyboard_focus(&harness).is_some_and(|focus| focus.same_window(&window)));
}

/// The native panel's sleep lock with an S1 client locker (S2 CORE.5, contract A11): asked for
/// while the session is locking, `SleepLockReady` goes to the panel helper only once every
/// output presented a locked frame (the phase `Locked`), never before.
#[test]
fn a_sleep_lock_is_answered_only_once_every_output_shows_the_lock() {
    use skarn_panel_proto::{
        panel::{Event, HelperHello, ToHelper, ToSkarn},
        testing::Peer,
        BUILD_ID,
    };

    let Some((mut harness, _output)) = headless() else {
        return;
    };
    // A peer in the panel helper's place, past its handshake, says the machine is about to sleep.
    // The lock screen does not hear it: this is the core's sleep lock with a client locker alone
    // (S2 CORE.5, contract A11), the test playing the UI.
    harness.state.config.general.panel = true;
    harness.state.panel.ui.lock.deaf = true;
    let (mut peer, fd) = Peer::pair().unwrap();
    harness.state.attach_for_test(fd, None);
    assert!(matches!(peer.recv::<ToHelper>().unwrap().0, ToHelper::Hello(_)));
    let hello = HelperHello {
        build: BUILD_ID,
        pid: 4242,
        version: "0.1.0 (test)".into(),
        services: Vec::new(),
    };
    peer.send(&ToSkarn::Hello(hello), Vec::new()).unwrap();
    peer.send(&ToSkarn::Event(Event::SleepImminent { cookie: 5 }), Vec::new())
        .unwrap();
    peer.send(&ToSkarn::Done { seq: 1 }, Vec::new()).unwrap();
    pump_until(&mut harness, "the sleep notice", |state| {
        state.panel_refresh();
        state
            .panel_take_heard()
            .1
            .contains(&crate::panel::core::PanelEvent::SleepImminent { cookie: 5 })
    });

    // A locker that has not drawn: locking, then `locked` after the wait and a presented frame.
    let mut locker = Locker::regular(&mut harness, None);
    locker.lock(&mut harness);
    assert_eq!(harness.state.lock.phase(), PhaseKind::Locking);
    harness.state.panel_sleep_lock_ready(5);
    let mut answered = false;
    pump_until(&mut harness, "the sleep lock's answer", |state| {
        state.panel_refresh();
        let locked = state.lock.phase() == PhaseKind::Locked;
        while let Some((message, _)) = peer.try_recv::<ToHelper>().unwrap() {
            if message == (ToHelper::SleepLockReady { cookie: 5 }) {
                assert!(locked, "answered before every output showed the lock");
                answered = true;
            }
        }
        answered
    });
    locker.wait_locked(&mut harness);
    assert!(locker.seen.locked);
}

#[test]
fn a_locked_output_shows_the_panels_secure_band_and_its_capture_only_the_lock() {
    use crate::panel::{
        host::{
            tests::{Shared, TestSource, TestSurface},
            Band, Place, SurfaceSpec,
        },
        StandIn,
    };

    let Some((mut harness, output)) = headless() else {
        return;
    };
    let dir = Dir::new("lock-secure-band");
    let mut socket = TestSocket::connect(&mut harness, &dir.0.join("test.sock"));
    // The panel on, with a lock card standing in for the native lock screen (CMP.14).
    let source = std::rc::Rc::new(TestSource::default());
    harness.state.panel.stand_in = Some(StandIn(Box::new(Shared(source.clone()))));
    let mut on = crate::config::Config::without_panel();
    on.general.panel = true;
    harness.state.apply_panel_config(&crate::config::Config::without_panel(), &on);
    let mut locker = Locker::regular(&mut harness, Some(GREEN));
    locker.lock(&mut harness);
    locker.wait_locked(&mut harness);
    let now: Duration = harness.state.clock.now().into();
    let card = harness
        .state
        .panel
        .host
        .open(SurfaceSpec::new(Band::Secure, "HEADLESS-1", Place::Cover), now);
    source.set(card, TestSurface::Lock);
    pump_until(&mut harness, "the lock card on screen", |state| {
        state.panel.host.secure_drawn("HEADLESS-1")
    });

    // The display shows the card over everything (an overlay).
    let shown = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert!(share(&shown, [0x20, 0x40, 0xa0]) > 0.9, "the lock card shows");

    // A capture's list is the lock's alone: the panel adds nothing to it, no secure band (L3).
    let scale = smithay::utils::Scale::from(1.0);
    let sdr = crate::color::OutputColorState::SDR;
    let id = output.user_data().get::<OutputId>().copied().unwrap();
    let state = &mut harness.state;
    let device = state.backend.devices.get_mut(&id.node).unwrap();
    let mut shell = state.panel.scene(now, true);
    assert!(shell.is_some(), "the panel has surfaces");
    if let Some(shell) = shell.as_mut() {
        shell.begin(&output, &mut device.renderer, &mut state.decorations);
    }
    let (with_panel, clear, _) = crate::backend::render_elements::output_elements_at(
        &output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        &mut device.renderer,
        &sdr,
        scale,
        shell.as_mut(),
    );
    let lock_surface = lock_view(&output).and_then(|view| view.surface).unwrap();
    let ids: Vec<Id> = with_panel.iter().map(|element| element.id().clone()).collect();
    assert_eq!(ids, [Id::from_wayland_resource(&lock_surface)]);
    assert_eq!(clear, Rgba::rgb(0, 0, 0).to_color32f(), "[lock] color");
}

/// The panel's keyboard (S2 KIT.8, 02 §9.7): a lock closes the panel's popups before it takes
/// the keyboard, and at the unlock the keyboard goes back to the window the popup took it from,
/// not to the popup.
#[test]
fn a_lock_closes_the_panels_popups_and_the_unlock_gives_the_keyboard_to_their_window() {
    use crate::panel::{
        host::{
            tests::{Shared, TestSource, TestSurface},
            Band, KeyboardMode, Place, SurfaceSpec,
        },
        StandIn,
    };

    let Some((mut harness, _output)) = headless() else {
        return;
    };
    let (_app, window) = red_window(&mut harness);
    let source = std::rc::Rc::new(TestSource::default());
    harness.state.panel.stand_in = Some(StandIn(Box::new(Shared(source.clone()))));
    let mut on = crate::config::Config::without_panel();
    on.general.panel = true;
    harness.state.apply_panel_config(&crate::config::Config::without_panel(), &on);
    let now: Duration = harness.state.clock.now().into();
    let spec = SurfaceSpec {
        keyboard: KeyboardMode::OnOpen,
        ..SurfaceSpec::new(Band::Popup, "HEADLESS-1", Place::Fixed((8, 8).into()))
    };
    let popup = harness.state.panel.host.open(spec, now);
    source.set(popup, TestSurface::Popup);
    pump_until(
        &mut harness,
        "the popup to take the keyboard",
        |state| matches!(state.keyboard_focus(), Some(KeyboardFocusTarget::Shell(focus)) if focus.id == popup),
    );
    harness.state.panel.host.dismissed();

    let mut locker = Locker::regular(&mut harness, Some(BLUE));
    locker.lock(&mut harness);
    locker.wait_locked(&mut harness);
    assert_eq!(harness.state.panel.host.dismissed(), [popup]);
    pump_until(&mut harness, "the lock surface to take the keyboard", |state| {
        matches!(
            state.seat.get_keyboard().and_then(|keyboard| keyboard.current_focus()),
            Some(KeyboardFocusTarget::Lock(_))
        )
    });

    assert!(locker.unlock(&mut harness));
    pump_until(&mut harness, "the unlock", |state| !state.is_locked());
    assert!(keyboard_focus(&harness).is_some_and(|focus| focus.same_window(&window)));
}

/// The native lock (S2 CMP.14, contract A10): its lock screen is drawn on the display, a frame
/// counts as locked once it held the lock screen, and a capture of the output holds only the lock
/// colour, never the secure band.
#[test]
fn the_lock_screen_is_on_the_display_and_in_no_capture() {
    use skarn_panel_proto::auth::{Service as AuthService, ServiceState};

    use crate::panel::{
        host::Band,
        testkit::{FakeAuth, FakeHelper},
    };

    let Some((mut harness, output)) = headless() else {
        return;
    };
    let dir = Dir::new("lock-screen");
    let mut socket = TestSocket::connect(&mut harness, &dir.0.join("test.sock"));
    let mut on = crate::config::Config::without_panel();
    on.general.panel = true;
    harness.state.config = on.clone();
    harness.state.apply_panel_config(&crate::config::Config::without_panel(), &on);
    // Both helpers faked, skarn-auth's PAM ready: locking is allowed.
    let (mut helper, helper_fd) = FakeHelper::pair();
    let (mut auth, auth_fd) = FakeAuth::pair();
    harness.state.attach_for_test(helper_fd, Some(auth_fd));
    auth.expect_hello();
    auth.hello(&[AuthService::Pam, AuthService::Polkit]);
    auth.ready();
    helper.expect_hello();
    helper.hello(&[]);
    pump_until(&mut harness, "skarn-auth's PAM", |state| {
        state.panel_refresh();
        state.panel.core.auth.services.get(&AuthService::Pam) == Some(&ServiceState::Ready)
    });

    assert_eq!(harness.state.lock_internal(LockReason::User), LockStart::Locked);
    assert_eq!(harness.state.lock.phase(), PhaseKind::Internal);
    assert!(!harness.state.lock_ready_now(), "no locked frame yet");
    assert!(harness.state.keyboard_focus().is_none());
    pump_until(&mut harness, "the lock screen on screen", |state| {
        state.panel_refresh();
        state.lock_ready_now()
    });
    assert!(
        harness.state.panel.host.secure_drawn("HEADLESS-1"),
        "the frame that counted held the lock screen"
    );
    assert!(harness.state.lock_is_shown(), "the sleep lock may answer");

    // The display shows the lock screen: `panel_desktop` without a wallpaper.
    let shown = socket.readback(&mut harness, &dir, "HEADLESS-1");
    assert!(share(&shown, [0x1b, 0x1e, 0x20]) > 0.8, "the lock screen shows");

    // A capture's list is the lock colour's alone: no secure band (L3), no password field.
    let now: Duration = harness.state.clock.now().into();
    let scale = smithay::utils::Scale::from(1.0);
    let sdr = crate::color::OutputColorState::SDR;
    let id = output.user_data().get::<OutputId>().copied().unwrap();
    let state = &mut harness.state;
    let device = state.backend.devices.get_mut(&id.node).unwrap();
    let mut shell = state.panel.scene(now, true);
    assert!(shell.is_some(), "the panel has surfaces");
    if let Some(shell) = shell.as_mut() {
        shell.begin(&output, &mut device.renderer, &mut state.decorations);
    }
    let (captured, clear, _) = crate::backend::render_elements::output_elements_at(
        &output,
        &state.space,
        &mut state.decorations,
        Vec::new(),
        &mut device.renderer,
        &sdr,
        scale,
        shell.as_mut(),
    );
    assert!(captured.is_empty(), "{} elements in a capture", captured.len());
    assert_eq!(clear, Rgba::rgb(0, 0, 0).to_color32f(), "[lock] color");
    // The display's secure band (an overlay the display adds, `overlay.rs`) has them.
    let mut display = state.panel.scene(now, false).expect("the panel has surfaces");
    display.begin(&output, &mut device.renderer, &mut state.decorations);
    let secure = display.band(
        Band::Secure,
        &output,
        &mut device.renderer,
        &mut state.decorations,
        scale,
        &sdr,
        None,
    );
    assert!(secure.len() > 3, "the display's secure band: {} elements", secure.len());

    let generation = harness.state.lock.generation();
    assert!(harness.state.unlock_internal(generation));
    pump_until(&mut harness, "the lock screen gone", |state| {
        state.panel_refresh();
        !state.panel.host.is_open(Band::Secure, None)
    });
}
