//! Idle: the throttle and the inhibition rule (pure), then on a whole compositor (the seat
//! harness, [`crate::input::seat_tests`]) as an idle daemon sees it: a notification idles after
//! its timeout and resumes on a person's input, not on the IPC's; an inhibitor on a shown window
//! keeps `get_idle_notification` notifications from idling until its workspace is hidden; the
//! IPC's holders. The compositor tests need a DRM render node to name; without one they print
//! why and pass.

use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

use skarn_ipc::{model::Peer, Action};
use smithay::{backend::input::KeyState, wayland::seat::WaylandFocus};
use wayland_client::{
    delegate_noop,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_compositor::WlCompositor,
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface as ClientSurface,
    },
    Connection, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::{
    ext::idle_notify::v1::client::{
        ext_idle_notification_v1::{self, ExtIdleNotificationV1},
        ext_idle_notifier_v1::ExtIdleNotifierV1,
    },
    wp::idle_inhibit::zv1::client::{
        zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
    },
    xdg::shell::client::{
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::XdgToplevel,
        xdg_wm_base::{self, XdgWmBase},
    },
};

use super::*;
use crate::{
    client::ClientRole,
    input::{seat_tests::Harness, InputSource},
    ipc::actions::{ActionContext, ActionStart},
};

/*
 * The throttle and the rule
 */

#[test]
fn activity_reaches_the_notifier_at_most_every_16_ms_and_none_is_lost() {
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let mut throttle = Throttle::default();
    assert_eq!(
        throttle.activity(at(0)),
        Pass::Notify,
        "the first activity goes at once"
    );
    // Inside the interval: deferred to its end, once.
    assert_eq!(throttle.activity(at(1)), Pass::Defer(at(16)));
    assert_eq!(throttle.activity(at(5)), Pass::Deferred);
    assert_eq!(throttle.activity(at(15)), Pass::Deferred);
    // The timer hands it on.
    assert!(throttle.flush(at(16)));
    assert!(!throttle.flush(at(17)), "a flush with nothing deferred tells nobody");
    // The interval counts from the flush.
    assert_eq!(throttle.activity(at(20)), Pass::Defer(at(32)));
    assert!(throttle.flush(at(32)));
    // Once the interval is over, activity goes at once again.
    assert_eq!(throttle.activity(at(48)), Pass::Notify);
    assert_eq!(throttle.activity(at(100)), Pass::Notify);
}

#[test]
fn the_inhibition_rule() {
    use Shown::*;
    // Nothing holds it.
    assert!(!inhibits(false, 0, []));
    // A visible inhibitor (on a lit output), or an IPC holder.
    assert!(inhibits(false, 0, [Lit]));
    assert!(inhibits(false, 1, []));
    assert!(inhibits(false, 2, [Nowhere]));
    // Hidden (a hidden workspace, minimized, unmapped) or only on outputs that are off: no.
    assert!(!inhibits(false, 0, [Nowhere]));
    assert!(!inhibits(false, 0, [Dark]));
    assert!(!inhibits(false, 0, [Nowhere, Dark]));
    // One visible among several is enough.
    assert!(inhibits(false, 0, [Nowhere, Dark, Lit]));
    // The lock overrides everything: the lock screen's own idle timers must run.
    assert!(!inhibits(true, 0, [Lit]));
    assert!(!inhibits(true, 3, [Lit, Lit]));
}

/*
 * The compositor
 */

/// What the client received.
#[derive(Default)]
struct Seen {
    globals: Vec<(u32, String, u32)>,
    syncs: usize,
    /// `idled` and `resumed`, by notification (its user data), in order.
    events: Vec<(&'static str, &'static str)>,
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

impl wayland_client::Dispatch<ExtIdleNotificationV1, &'static str> for Seen {
    fn event(
        seen: &mut Self,
        _notification: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        name: &&'static str,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => seen.events.push((name, "idled")),
            ext_idle_notification_v1::Event::Resumed => seen.events.push((name, "resumed")),
            _ => {}
        }
    }
}

impl wayland_client::Dispatch<XdgWmBase, ()> for Seen {
    fn event(
        _seen: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl wayland_client::Dispatch<XdgSurface, ()> for Seen {
    fn event(
        _seen: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
        }
    }
}

delegate_noop!(Seen: WlCompositor);
delegate_noop!(Seen: ignore ClientSurface);
delegate_noop!(Seen: ignore WlSeat);
delegate_noop!(Seen: ignore WlShm);
delegate_noop!(Seen: WlShmPool);
delegate_noop!(Seen: ignore WlBuffer);
delegate_noop!(Seen: ignore XdgToplevel);
delegate_noop!(Seen: ExtIdleNotifierV1);
delegate_noop!(Seen: ZwpIdleInhibitManagerV1);
delegate_noop!(Seen: ZwpIdleInhibitorV1);

/// An idle daemon and a video player in one client.
struct Daemon {
    conn: Connection,
    queue: EventQueue<Seen>,
    qh: QueueHandle<Seen>,
    registry: WlRegistry,
    seen: Seen,
}

impl Daemon {
    fn connect(harness: &mut Harness) -> Daemon {
        let (server, client) = UnixStream::pair().expect("a socket pair");
        harness.state.accept_client(server, ClientRole::Regular);
        let conn = Connection::from_socket(client).expect("client connection");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut daemon = Daemon {
            conn,
            queue,
            qh,
            registry,
            seen: Seen::default(),
        };
        daemon.sync(harness);
        daemon
    }

    fn bind<I: Proxy + 'static>(&self, interface: &str, version: u32) -> I
    where
        Seen: wayland_client::Dispatch<I, ()>,
    {
        let &(name, _, offered) = self
            .seen
            .globals
            .iter()
            .find(|(_, other, _)| other == interface)
            .unwrap_or_else(|| panic!("{interface} is not listed"));
        assert!(offered >= version, "{interface} v{offered} < v{version}");
        self.registry.bind(name, version, &self.qh, ())
    }

    /// Sends what is queued, turns the compositor once and dispatches what it answered.
    fn sync(&mut self, harness: &mut Harness) {
        let syncs = self.seen.syncs;
        let _callback = self.conn.display().sync(&self.qh, ());
        for _ in 0..16 {
            self.conn.flush().expect("the connection lasts");
            turn(harness);
            self.queue.blocking_dispatch(&mut self.seen).expect("client dispatch");
            if self.seen.syncs > syncs {
                return;
            }
        }
        panic!("the compositor never answered wl_display.sync");
    }

    /// A notification named `name` after `timeout_ms`; `input` for one that ignores inhibitors.
    fn notification(&mut self, harness: &mut Harness, name: &'static str, timeout_ms: u32, input: bool) {
        let notifier: ExtIdleNotifierV1 = self.bind("ext_idle_notifier_v1", 2);
        let seat: WlSeat = self.bind("wl_seat", 5);
        if input {
            notifier.get_input_idle_notification(timeout_ms, &seat, &self.qh, name);
        } else {
            notifier.get_idle_notification(timeout_ms, &seat, &self.qh, name);
        }
        self.sync(harness);
    }

    /// A 300 × 200 toplevel, configured and drawn, so that the compositor maps it.
    fn window(&mut self, harness: &mut Harness) -> (ClientSurface, XdgSurface, XdgToplevel) {
        let compositor: WlCompositor = self.bind("wl_compositor", 4);
        let wm_base: XdgWmBase = self.bind("xdg_wm_base", 1);
        let shm: WlShm = self.bind("wl_shm", 1);
        let surface = compositor.create_surface(&self.qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg_surface.get_toplevel(&self.qh, ());
        surface.commit();
        self.sync(harness);
        let (width, height) = (300, 200);
        let fd = rustix::fs::memfd_create("skarn-idle-test", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let size = width * height * 4;
        rustix::fs::ftruncate(&fd, size as u64).unwrap();
        let pool = shm.create_pool(fd.as_fd(), size, &self.qh, ());
        let buffer = pool.create_buffer(0, width, height, width * 4, wl_shm::Format::Argb8888, &self.qh, ());
        pool.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, width, height);
        surface.commit();
        self.sync(harness);
        self.sync(harness);
        (surface, xdg_surface, toplevel)
    }

    /// Takes the notification events received so far.
    fn events(&mut self) -> Vec<(&'static str, &'static str)> {
        std::mem::take(&mut self.seen.events)
    }

    /// Turns the compositor and the client until `done` holds of the events received, which it
    /// returns; panics after two seconds.
    fn wait_for(
        &mut self,
        harness: &mut Harness,
        what: &str,
        done: impl Fn(&[(&'static str, &'static str)]) -> bool,
    ) -> Vec<(&'static str, &'static str)> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done(&self.seen.events) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {:?}",
                self.seen.events
            );
            self.sync(harness);
        }
        self.events()
    }

    /// Turns the compositor and the client for `time`: what arrived meanwhile.
    fn pump_for(&mut self, harness: &mut Harness, time: Duration) -> Vec<(&'static str, &'static str)> {
        let until = Instant::now() + time;
        while Instant::now() < until {
            self.sync(harness);
        }
        self.events()
    }
}

/// One turn of the main loop (the parts idle takes part in), timers included.
fn turn(harness: &mut Harness) {
    harness
        .event_loop
        .dispatch(Some(Duration::from_millis(2)), &mut harness.state)
        .expect("the event loop dispatches");
    harness.state.space.refresh();
    harness.state.idle_refresh();
    harness
        .state
        .display_handle
        .flush_clients()
        .expect("the clients are flushed");
}

fn one_output() -> Option<Harness> {
    let mut harness = Harness::new()?;
    harness.add_output("A", (1920, 1080), (0, 0));
    Some(harness)
}

/// The xkb code of the A key.
const KEY_A: u32 = 38;

/// A key goes down and up from `source`.
fn tap(harness: &mut Harness, source: InputSource) {
    harness.key(KEY_A, KeyState::Pressed, source, false);
    harness.key(KEY_A, KeyState::Released, source, false);
}

#[test]
fn a_notification_idles_after_its_timeout_and_resumes_on_input() {
    let Some(mut harness) = one_output() else {
        return;
    };
    let mut daemon = Daemon::connect(&mut harness);
    assert_eq!(harness.state.last_activity_ms(), None, "no input yet");
    let asked = Instant::now();
    daemon.notification(&mut harness, "n", 100, false);
    let events = daemon.wait_for(&mut harness, "idled", |events| !events.is_empty());
    assert!(asked.elapsed() >= Duration::from_millis(100), "idled early");
    assert_eq!(events, [("n", "idled")]);

    // A key through the test socket (physical input on a headless seat) is someone there.
    tap(&mut harness, InputSource::Physical);
    let first = harness.state.last_activity_ms().expect("the activity is recorded");
    let events = daemon.wait_for(&mut harness, "resumed", |events| !events.is_empty());
    assert_eq!(events, [("n", "resumed")]);
    // And the timer runs again from there.
    let events = daemon.wait_for(&mut harness, "idled again", |events| !events.is_empty());
    assert_eq!(events, [("n", "idled")]);

    // The IPC's `key` (synthetic input) is not: nothing resumes, the clock stays.
    tap(&mut harness, InputSource::Synthetic(1));
    assert!(daemon.pump_for(&mut harness, Duration::from_millis(60)).is_empty());
    assert_eq!(harness.state.last_activity_ms(), Some(first));

    std::thread::sleep(Duration::from_millis(5));
    tap(&mut harness, InputSource::Physical);
    assert!(harness.state.last_activity_ms().unwrap() > first, "the clock moved");
    let events = daemon.wait_for(&mut harness, "resumed", |events| !events.is_empty());
    assert_eq!(events, [("n", "resumed")]);
}

#[test]
fn activity_inside_the_interval_still_resets_the_timers() {
    let Some(mut harness) = one_output() else {
        return;
    };
    let mut daemon = Daemon::connect(&mut harness);
    daemon.notification(&mut harness, "n", 150, false);
    // A burst: the first key reaches the notifier, the rest only through the trailing flush.
    for _ in 0..4 {
        tap(&mut harness, InputSource::Physical);
    }
    let last = Instant::now();
    daemon.wait_for(&mut harness, "idled", |events| !events.is_empty());
    assert!(
        last.elapsed() >= Duration::from_millis(150),
        "idled early: the burst was lost"
    );
}

#[test]
fn a_shown_windows_inhibitor_holds_off_idle_until_its_workspace_is_hidden() {
    let Some(mut harness) = one_output() else {
        return;
    };
    let mut daemon = Daemon::connect(&mut harness);
    let (surface, _xdg, _toplevel) = daemon.window(&mut harness);
    let window = harness
        .state
        .managed_windows()
        .find(|window| {
            window
                .wl_surface()
                .is_some_and(|server| server.id().protocol_id() == surface.id().protocol_id())
        })
        .cloned()
        .expect("the window is managed");
    harness.state.capture_refresh();
    let manager: ZwpIdleInhibitManagerV1 = daemon.bind("zwp_idle_inhibit_manager_v1", 1);
    let _inhibitor = manager.create_inhibitor(&surface, &daemon.qh, ());
    daemon.sync(&mut harness);
    assert!(harness.state.idle_inhibited());
    assert!(win::inhibits_idle(&window), "the IPC's idle_inhibiting");
    let id = harness.state.ipc_window_id(&window).expect("the window is listed");
    assert_eq!(
        harness.state.idle_inhibitors(),
        [IdleInhibitorInfo::Surface {
            window: Some(id.as_str().into())
        }]
    );

    // `respectInhibitors` (get_idle_notification) waits; an input notification does not.
    daemon.notification(&mut harness, "respects", 80, false);
    daemon.notification(&mut harness, "input", 80, true);
    let events = daemon.pump_for(&mut harness, Duration::from_millis(300));
    assert_eq!(events, [("input", "idled")]);

    // Its workspace is hidden: it keeps nothing awake.
    let action: Action = r#"{"focus-workspace":2}"#.parse().unwrap();
    let ActionStart::Done(Ok(_)) = harness.state.run_action(&action, &ActionContext::bind()) else {
        panic!("focus-workspace failed");
    };
    daemon.sync(&mut harness);
    assert!(!harness.state.space.elements().any(|shown| *shown == window));
    assert!(!harness.state.idle_inhibited());
    assert!(!win::inhibits_idle(&window));
    assert!(harness.state.idle_inhibitors().is_empty());
    let events = daemon.wait_for(&mut harness, "idled", |events| !events.is_empty());
    assert_eq!(events, [("respects", "idled")]);

    // Shown again: inhibited again, and the idle notification resumes.
    let action: Action = r#"{"focus-workspace":1}"#.parse().unwrap();
    let ActionStart::Done(Ok(_)) = harness.state.run_action(&action, &ActionContext::bind()) else {
        panic!("focus-workspace failed");
    };
    let events = daemon.wait_for(&mut harness, "resumed", |events| !events.is_empty());
    assert_eq!(events, [("respects", "resumed")]);
    assert!(harness.state.idle_inhibited());
    assert!(win::inhibits_idle(&window));
}

#[test]
fn ipc_holders_inhibit_until_released_or_their_connection_closes() {
    let Some(mut harness) = one_output() else {
        return;
    };
    let mut daemon = Daemon::connect(&mut harness);
    let state = &mut harness.state;
    assert!(!state.idle_inhibited());

    // A binding toggles the bindings' shared inhibitor.
    let bind = ActionOrigin::Bind;
    state.inhibit_idle_action(Toggle::Toggle, None, &bind).unwrap();
    assert!(state.idle_inhibited());
    assert_eq!(
        state.idle_inhibitors(),
        [IdleInhibitorInfo::Ipc {
            owner: IdleInhibitOwner(0),
            reason: "key binding".into()
        }]
    );

    // A connection holds its own, with its reason.
    let conn = ActionOrigin::Ipc {
        conn: ConnId(7),
        peer: Peer::default(),
    };
    state
        .inhibit_idle_action(Toggle::On, Some("presentation"), &conn)
        .unwrap();
    state.inhibit_idle_action(Toggle::Toggle, None, &bind).unwrap();
    assert!(state.idle_inhibited(), "the connection still holds it");
    assert_eq!(
        state.idle_inhibitors(),
        [IdleInhibitorInfo::Ipc {
            owner: IdleInhibitOwner(7),
            reason: "presentation".into()
        }]
    );
    // `on` again is no second inhibitor.
    state.inhibit_idle_action(Toggle::On, Some("again"), &conn).unwrap();
    assert_eq!(state.idle_inhibitors().len(), 1);

    // Held: a notification that respects inhibitors does not idle.
    daemon.notification(&mut harness, "n", 60, false);
    assert!(daemon.pump_for(&mut harness, Duration::from_millis(200)).is_empty());

    // The connection closes: its inhibitor goes with it.
    harness.state.on_ipc_connection_closed(ConnId(7));
    assert!(!harness.state.idle_inhibited());
    assert!(harness.state.idle_inhibitors().is_empty());
    let events = daemon.wait_for(&mut harness, "idled", |events| !events.is_empty());
    assert_eq!(events, [("n", "idled")]);

    // Off without holding is nothing; a release of another connection is nothing.
    harness
        .state
        .inhibit_idle_action(Toggle::Off, None, &ActionOrigin::SyntheticBind { conn: ConnId(3) })
        .unwrap();
    harness.state.on_ipc_connection_closed(ConnId(9));
    assert!(!harness.state.idle_inhibited());

    // Through `run_action`, as a binding runs it.
    let action: Action = r#"{"inhibit-idle":"on"}"#.parse().unwrap();
    let ActionStart::Done(Ok(_)) = harness.state.run_action(&action, &ActionContext::bind()) else {
        panic!("inhibit-idle failed");
    };
    assert!(harness.state.idle_inhibited());
}
