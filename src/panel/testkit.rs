//! The panel's in-process test kit (04 §2.4, contract A12): [`FakeHelper`] and [`FakeAuth`], the
//! far ends of the helpers' two links, and [`PanelHarness`], the whole-compositor seat harness
//! ([`Harness`]) with the panel switched on, both fakes attached in the helpers' places
//! (`attach_for_test`), a fake clock, and input by point and chord.
//!
//! # The fakes
//!
//! Each is a [`Peer`] (`skarn_panel_proto::testing`) speaking the link's protocol as the helper
//! would, driven by the test on its own thread in turns with the compositor: what a fake sends
//! waits in the socket until the compositor's next turn reads it, and what the compositor queued
//! reaches the fake at the end of its turn (`panel_refresh` flushes). Every wait is bounded, so a
//! message that never comes fails the test instead of hanging it. [`FakeAuth`] checks every
//! message Skarn sends it: the `Debug` output names the variant only, and a secret the test
//! typed ([`FakeAuth::watch_secret`]) is in no message but the three variants that carry one.
//! [`FakeHelper`] does the same for the helper's three secret-carrying messages
//! ([`FakeHelper::watch_secret`], 05 §4.2): a password typed into the Network popup is in no
//! message but `NetConnectSecret`, `NetConnectHidden` and `PromptSecret`, and none of them prints
//! it.
//!
//! # The fake clock
//!
//! Skarn's own clock (`Skarn::clock`) is the system's monotonic clock and cannot be moved, and
//! the host stamps pointer motion with it. So the harness's clock counts from the last pointer
//! motion: [`PanelHarness::move_to`] anchors it at the instant the host recorded for the widget
//! the pointer came onto, and [`PanelHarness::advance`] moves it on from there, ticking the
//! host's hover timing (delayed hovers, graces, tooltips) at exactly that instant. The panel
//! core's clock ([`crate::panel::core::Clock`]) and a wall clock the test set
//! ([`PanelHarness::set_wall_clock`]) move by the same amounts. Real time the test spends between
//! two calls counts for nothing, except that a timer the compositor armed may fire on its own
//! once that much real time has passed; the tests look at the outcome right after the call that
//! should cause it.
//!
//! The anchor-based helpers ([`PanelHarness::anchors`], [`PanelHarness::click`],
//! [`PanelHarness::hover`]) are CMP.1's (A12): a test names what it clicks by its anchor's key
//! (`launcher`, `pill:2`, `clock`), wherever the layout put it, the way the e2e scenarios do.

// The kit serves every area's in-process tests (A12): not all of it has a user before theirs.
#![allow(dead_code)]

use std::{
    ops::{Deref, DerefMut},
    os::fd::{BorrowedFd, OwnedFd},
    time::{Duration, Instant},
};

use skarn_panel_proto::{
    auth::{FromAuth, PolkitOutcome, PolkitRequest, SkarnAuthHello, ToAuth, UnlockOutcome},
    panel::{
        Answer, Domain, Event, Failure, HelperHello, ImageDef, ImageId, ImageUse, Object, ObjectRef, Req, ReqId,
        Service, ServiceState, SkarnHello, ToHelper, ToSkarn,
    },
    testing::{sealed_memfd, Peer, PeerError, DEFAULT_TIMEOUT},
    wire::{self, WireMessage},
    BUILD_ID,
};
use smithay::{
    backend::input::{ButtonState, KeyState},
    utils::{Logical, Point},
};

use super::{
    host::{Anchor, MouseButton, ShellSource},
    StandIn,
};
use crate::{
    config::{compile_binds, parse_chord, Config},
    input::{seat_tests::Harness, InputSource},
    state::Skarn,
    ui::kit::time::{OverrideBase, WallClockOverride},
};

/// How long [`PanelHarness`] turns the compositor for a condition before failing the test.
const PATIENCE: Duration = Duration::from_secs(10);

/// The Linux input codes of the mouse buttons.
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;

/// Whether `haystack` holds `needle` anywhere (an empty needle is in nothing, so that an unset
/// secret matches no message).
fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|window| window == needle)
}

/*
 * The panel helper's end
 */

/// The far end of the panel helper's link: what skarn-panel-helper would send and what Skarn
/// sent it (04 §2.4).
pub(crate) struct FakeHelper {
    peer: Peer,
    /// The last `Done`'s `seq`.
    seq: u64,
    /// The secrets the test typed, looked for in every message.
    secrets: Vec<Vec<u8>>,
}

impl FakeHelper {
    /// A new link: the fake and the fd Skarn's end takes (`attach_for_test`).
    pub(crate) fn pair() -> (FakeHelper, OwnedFd) {
        let (peer, fd) = Peer::pair().expect("a socket pair");
        (
            FakeHelper {
                peer,
                seq: 0,
                secrets: Vec::new(),
            },
            fd,
        )
    }

    /// The peer itself, for what the methods here do not cover (its timeout, frames).
    pub(crate) fn peer(&mut self) -> &mut Peer {
        &mut self.peer
    }

    /// From now on, `secret` must appear only in the messages that carry a secret, and in none
    /// of those printed.
    pub(crate) fn watch_secret(&mut self, secret: &str) {
        self.secrets.push(secret.as_bytes().to_vec());
    }

    /// Sends `message` with no fds.
    pub(crate) fn send(&self, message: &ToSkarn) {
        self.peer
            .send(message, Vec::new())
            .unwrap_or_else(|err| panic!("the fake helper cannot send {message:?}: {err}"));
    }

    /// Skarn's `Hello`, which it writes as soon as the link opens.
    pub(crate) fn expect_hello(&mut self) -> SkarnHello {
        match self.next_request() {
            ToHelper::Hello(hello) => {
                assert_eq!(hello.build, BUILD_ID);
                assert_eq!(hello.skarn_pid, std::process::id());
                hello
            }
            other => panic!("{other:?} before Skarn's hello"),
        }
    }

    /// The helper's `Hello`, with `services` compiled in.
    pub(crate) fn hello(&self, services: &[Service]) {
        self.send(&ToSkarn::Hello(HelperHello {
            build: BUILD_ID,
            pid: 4242,
            version: "0.1.0 (fake)".into(),
            services: services.to_vec(),
        }));
    }

    /// `service` is in `state` now.
    pub(crate) fn status(&self, service: Service, state: ServiceState) {
        self.send(&ToSkarn::Status { service, state });
    }

    /// Each service's state, then a `Done`, as the helper's first flush says them (L10): returns
    /// the `Done`'s `seq`.
    pub(crate) fn ready(&mut self, services: &[(Service, ServiceState)]) -> u64 {
        for (service, state) in services {
            self.status(*service, state.clone());
        }
        self.done()
    }

    /// Opens a replacement of `domain` with `objects` in it; it applies at the next [`done`].
    ///
    /// [`done`]: FakeHelper::done
    pub(crate) fn snapshot(&self, domain: Domain, objects: impl IntoIterator<Item = Object>) {
        self.send(&ToSkarn::Snapshot { domain });
        for object in objects {
            self.upsert(object);
        }
    }

    pub(crate) fn upsert(&self, object: Object) {
        self.send(&ToSkarn::Upsert(object));
    }

    /// Removes an object (its reference names its domain).
    pub(crate) fn remove(&self, object: ObjectRef) {
        self.send(&ToSkarn::Remove(object));
    }

    /// Everything sent since the last `Done` applies: returns this one's `seq`.
    pub(crate) fn done(&mut self) -> u64 {
        self.seq += 1;
        self.send(&ToSkarn::Done { seq: self.seq });
        self.seq
    }

    /// An image of `width` × `height` premultiplied RGBA pixels (`rgba`, rows packed) in a
    /// sealed memfd, as the helper hands one over (01 §5.6).
    pub(crate) fn image(&self, id: ImageId, usage: ImageUse, width: u32, height: u32, rgba: &[u8]) {
        let def = ImageDef {
            id,
            usage,
            width,
            height,
            stride: width * 4,
        };
        let fd = sealed_memfd(rgba).expect("a sealed memfd");
        self.peer
            .send(&ToSkarn::Image(def), vec![fd])
            .expect("the fake helper sends an image");
    }

    /// The answer to request `req`.
    pub(crate) fn reply(&self, req: ReqId, result: Result<Answer, Failure>) {
        self.send(&ToSkarn::Reply { req, result });
    }

    /// Something that is not state; it applies at the next `Done`.
    pub(crate) fn event(&self, event: Event) {
        self.send(&ToSkarn::Event(event));
    }

    /// The next message Skarn sent, waiting at most the peer's timeout; its fds are dropped.
    pub(crate) fn next_request(&mut self) -> ToHelper {
        self.next_with_fds().0
    }

    /// The next message Skarn sent and its fds.
    pub(crate) fn next_with_fds(&mut self) -> (ToHelper, Vec<OwnedFd>) {
        let message = self
            .peer
            .recv_message()
            .unwrap_or_else(|err| panic!("the fake helper heard nothing from Skarn: {err}"));
        self.checked(message)
    }

    /// The next message if one is there already, without waiting.
    pub(crate) fn try_next(&mut self) -> Option<(ToHelper, Vec<OwnedFd>)> {
        self.peer.set_timeout(Duration::ZERO);
        let message = self.peer.recv_message();
        self.peer.set_timeout(DEFAULT_TIMEOUT);
        match message {
            Ok(message) => Some(self.checked(message)),
            Err(PeerError::Timeout) => None,
            Err(err) => panic!("the fake helper's link failed: {err}"),
        }
    }

    fn checked(&self, message: wire::Message) -> (ToHelper, Vec<OwnedFd>) {
        let bytes = message.bytes.to_vec();
        let (decoded, fds) = wire::decode_message::<ToHelper>(message).expect("Skarn sends valid messages");
        assert_helper_redacted(&decoded, &bytes, &self.secrets);
        (decoded, fds)
    }

    /// Nothing arrives within `wait`.
    pub(crate) fn nothing_for(&mut self, wait: Duration) {
        self.peer.set_timeout(wait);
        let got = self.peer.recv::<ToHelper>();
        self.peer.set_timeout(DEFAULT_TIMEOUT);
        match got {
            Err(PeerError::Timeout) => {}
            other => panic!("the fake helper expected nothing, got {other:?}"),
        }
    }

    /// Sends `packet` verbatim as one packet with `fds`: malformed input, which must make Skarn
    /// drop the link (and restart the helper), never panic.
    pub(crate) fn send_raw(&self, packet: &[u8], fds: &[BorrowedFd<'_>]) {
        self.peer
            .send_raw(packet, fds)
            .expect("the fake helper sends a raw packet");
    }

    /// Whether Skarn closed the link within the peer's timeout (what it sent before is dropped).
    pub(crate) fn wait_closed(&mut self) -> bool {
        self.peer.wait_closed().is_ok()
    }

    /// Closes this end: the helper crashed, from Skarn's view.
    pub(crate) fn close(self) {}
}

/*
 * skarn-auth's end
 */

/// The far end of skarn-auth's link (04 §2.4). Every message it reads from Skarn is checked for
/// secrets (see the module documentation): a leak fails the test where it happens.
pub(crate) struct FakeAuth {
    peer: Peer,
    /// The secrets the test typed, looked for in every message.
    secrets: Vec<Vec<u8>>,
    /// The unlock attempt Skarn last started (`UnlockTry`).
    attempt: Option<u64>,
}

impl FakeAuth {
    /// A new link: the fake and the fd Skarn's end takes (`attach_for_test`).
    pub(crate) fn pair() -> (FakeAuth, OwnedFd) {
        let (peer, fd) = Peer::pair().expect("a socket pair");
        let auth = FakeAuth {
            peer,
            secrets: Vec::new(),
            attempt: None,
        };
        (auth, fd)
    }

    pub(crate) fn peer(&mut self) -> &mut Peer {
        &mut self.peer
    }

    /// From now on, `secret` must appear only in the messages that carry a secret.
    pub(crate) fn watch_secret(&mut self, secret: &str) {
        self.secrets.push(secret.as_bytes().to_vec());
    }

    /// The unlock attempt Skarn last started, which the `pam_*` answers name.
    pub(crate) fn attempt(&self) -> Option<u64> {
        self.attempt
    }

    pub(crate) fn send(&self, message: &FromAuth) {
        self.peer
            .send(message, Vec::new())
            .unwrap_or_else(|err| panic!("the fake skarn-auth cannot send {message:?}: {err}"));
    }

    /// Skarn's `Hello` on the auth link.
    pub(crate) fn expect_hello(&mut self) -> SkarnAuthHello {
        match self.next_request() {
            ToAuth::Hello(hello) => {
                assert_eq!(hello.build, BUILD_ID);
                assert_eq!(hello.skarn_pid, std::process::id());
                hello
            }
            other => panic!("{other:?} before Skarn's hello"),
        }
    }

    /// skarn-auth's `Hello`, with `services` compiled in (`Pam`, `Polkit`).
    pub(crate) fn hello(&self, services: &[Service]) {
        self.send(&FromAuth::Hello(HelperHello {
            build: BUILD_ID,
            pid: 4343,
            version: "0.1.0 (fake)".into(),
            services: services.to_vec(),
        }));
    }

    pub(crate) fn status(&self, service: Service, state: ServiceState) {
        self.send(&FromAuth::Status { service, state });
    }

    /// PAM and the polkit agent are ready.
    pub(crate) fn ready(&self) {
        self.status(Service::Pam, ServiceState::Ready);
        self.status(Service::Polkit, ServiceState::Ready);
    }

    /// The next message Skarn sent, checked for secrets.
    pub(crate) fn next_request(&mut self) -> ToAuth {
        let message = self
            .peer
            .recv_message()
            .unwrap_or_else(|err| panic!("the fake skarn-auth heard nothing from Skarn: {err}"));
        self.checked(message)
    }

    /// The next message if one is there already, checked for secrets.
    pub(crate) fn try_next(&mut self) -> Option<ToAuth> {
        self.peer.set_timeout(Duration::ZERO);
        let message = self.peer.recv_message();
        self.peer.set_timeout(DEFAULT_TIMEOUT);
        match message {
            Ok(message) => Some(self.checked(message)),
            Err(PeerError::Timeout) => None,
            Err(err) => panic!("the fake skarn-auth's link failed: {err}"),
        }
    }

    fn checked(&mut self, message: wire::Message) -> ToAuth {
        let bytes = message.bytes.to_vec();
        let (decoded, _fds) = wire::decode_message::<ToAuth>(message).expect("Skarn sends valid messages");
        assert_redacted(&decoded, &bytes, &self.secrets);
        if let ToAuth::UnlockTry { attempt, .. } = decoded {
            self.attempt = Some(attempt);
        }
        decoded
    }

    /// Nothing arrives within `wait`.
    pub(crate) fn nothing_for(&mut self, wait: Duration) {
        self.peer.set_timeout(wait);
        let got = self.peer.recv_message();
        self.peer.set_timeout(DEFAULT_TIMEOUT);
        match got {
            Err(PeerError::Timeout) => {}
            Ok(message) => panic!("the fake skarn-auth expected nothing, got {:?}", self.checked(message)),
            Err(err) => panic!("the fake skarn-auth expected nothing: {err}"),
        }
    }

    fn current_attempt(&self) -> u64 {
        self.attempt.expect("no unlock attempt was started")
    }

    /// PAM asks something for the current attempt; `echo_off`: a password (not shown as typed).
    pub(crate) fn pam_prompt(&self, echo_off: bool, text: &str) {
        self.send(&FromAuth::UnlockPrompt {
            attempt: self.current_attempt(),
            echo: !echo_off,
            text: text.into(),
        });
    }

    /// PAM says something for the current attempt.
    pub(crate) fn pam_info(&self, error: bool, text: &str) {
        self.send(&FromAuth::UnlockInfo {
            attempt: self.current_attempt(),
            error,
            text: text.into(),
        });
    }

    /// The current attempt ends: unlocked, or a wrong password.
    pub(crate) fn pam_result(&self, ok: bool) {
        let outcome = if ok {
            UnlockOutcome::Unlocked
        } else {
            UnlockOutcome::Wrong
        };
        self.pam_outcome(outcome);
    }

    pub(crate) fn pam_outcome(&self, outcome: UnlockOutcome) {
        self.send(&FromAuth::UnlockResult {
            attempt: self.current_attempt(),
            outcome,
        });
    }

    /// polkit asks the agent for an authentication.
    pub(crate) fn polkit_begin(&self, request: PolkitRequest) {
        self.send(&FromAuth::PolkitBegin(request));
    }

    pub(crate) fn polkit_prompt(&self, req: u64, echo_off: bool, text: &str) {
        self.send(&FromAuth::PolkitPrompt {
            req,
            echo: !echo_off,
            text: text.into(),
        });
    }

    pub(crate) fn polkit_result(&self, req: u64, outcome: PolkitOutcome) {
        self.send(&FromAuth::PolkitResult { req, outcome });
    }

    /// Whether Skarn closed the link within the peer's timeout.
    pub(crate) fn wait_closed(&mut self) -> bool {
        self.peer.wait_closed().is_ok()
    }

    /// Closes this end: skarn-auth crashed, from Skarn's view.
    pub(crate) fn close(self) {}
}

/// The rule [`FakeHelper`] checks each message against: none of `secrets` is in what any message
/// prints, nor in its bytes (`bytes`, as they came over the link) unless it is one of the three
/// variants that carry a secret, whose `Secret` prints redacted.
fn assert_helper_redacted(message: &ToHelper, bytes: &[u8], secrets: &[Vec<u8>]) {
    let debug = format!("{message:?}");
    let carries = matches!(
        message,
        ToHelper::NetConnectSecret { .. } | ToHelper::NetConnectHidden { .. } | ToHelper::PromptSecret { .. }
    );
    for watched in secrets {
        assert!(
            !contains(debug.as_bytes(), watched),
            "a secret the test typed is in what {} prints",
            message.kind()
        );
        assert!(
            carries || !contains(bytes, watched),
            "a secret the test typed went out in {}, which carries none",
            message.kind()
        );
    }
}

/// The rule FakeAuth checks each message against: its `Debug` output is the variant's name and
/// nothing else, and none of `secrets` is in its bytes (`bytes`, as they came over the link)
/// unless it is one of the three variants that carry a secret, whose `Secret` prints redacted.
fn assert_redacted(message: &ToAuth, bytes: &[u8], secrets: &[Vec<u8>]) {
    let debug = format!("{message:?}");
    assert_eq!(
        debug,
        format!("ToAuth::{}", message.name()),
        "ToAuth's Debug prints the variant's name only"
    );
    let secret = match message {
        ToAuth::UnlockTry { secret, .. }
        | ToAuth::UnlockRespond { secret, .. }
        | ToAuth::PolkitRespond { secret, .. } => Some(secret),
        _ => None,
    };
    match secret {
        Some(secret) => assert_eq!(format!("{secret:?}"), "Secret(<redacted>)"),
        None => {
            for watched in secrets {
                assert!(
                    !contains(bytes, watched),
                    "a secret the test typed went out in {}, which carries none",
                    message.name()
                );
            }
        }
    }
}

/*
 * The harness
 */

/// An output of a [`PanelHarness`]: its name, its size in logical pixels and its scale. The
/// outputs are placed side by side, left to right.
#[derive(Clone, Debug)]
pub(crate) struct TestOutput {
    pub name: String,
    pub size: (i32, i32),
    pub scale: f64,
}

impl TestOutput {
    pub(crate) fn new(name: &str, size: (i32, i32), scale: f64) -> TestOutput {
        TestOutput {
            name: name.into(),
            size,
            scale,
        }
    }
}

/// What a [`PanelHarness`] starts with.
pub(crate) struct Options {
    /// The outputs, left to right.
    pub outputs: Vec<TestOutput>,
    /// The config (`[general] panel` is switched on whatever it says).
    pub config: Config,
    /// A source standing in for the components (the host's test source, a test's own).
    pub stand_in: Option<Box<dyn ShellSource>>,
    /// The services the fake helper has, each reported ready.
    pub services: Vec<Service>,
}

/// The first output of [`Options::default`].
pub(crate) const OUT: &str = "OUT-1";

impl Default for Options {
    /// One 1280 × 720 output at scale 1, the default config, no stand-in, and every service of
    /// skarn-panel-helper ready.
    fn default() -> Self {
        Options {
            outputs: vec![TestOutput::new(OUT, (1280, 720), 1.0)],
            config: Config::without_panel(),
            stand_in: None,
            services: vec![
                Service::SessionBus,
                Service::SystemBus,
                Service::Apps,
                Service::Tray,
                Service::TrayWatcher,
                Service::Notifications,
                Service::Mpris,
                Service::Audio,
                Service::Stats,
                Service::Weather,
                Service::Calc,
                Service::Clipboard,
                Service::Wallpapers,
                Service::Power,
                Service::SleepLock,
            ],
        }
    }
}

/// The whole compositor with the panel on and both helpers faked (contract A12): the seat
/// harness's [`Harness`] (reached through `Deref`), [`FakeHelper`] and [`FakeAuth`] past their
/// handshakes, a fake clock (see the module documentation), and input by point and chord.
pub(crate) struct PanelHarness {
    harness: Harness,
    pub(crate) helper: FakeHelper,
    pub(crate) auth: FakeAuth,
    /// The services the fake helper reports, for a new one after a crash.
    services: Vec<Service>,
    /// The fake clock: the instant (Skarn's clock) it counts from, and how far it went since.
    anchor: Duration,
    rested: Duration,
    /// The wall clock the test set (Unix ms, UTC offset), which moves with the fake clock.
    wall: Option<(i64, i32)>,
    /// The input events' timestamps (ms).
    time: u32,
}

impl Deref for PanelHarness {
    type Target = Harness;

    fn deref(&self) -> &Harness {
        &self.harness
    }
}

impl DerefMut for PanelHarness {
    fn deref_mut(&mut self) -> &mut Harness {
        &mut self.harness
    }
}

/// One main-loop turn as the backend runs it: the sources, then the panel's step.
fn turn(harness: &mut Harness) {
    harness.dispatch();
    harness.state.panel_refresh();
}

/// Turns until `done` holds, for at most [`PATIENCE`].
fn turn_until(harness: &mut Harness, what: &str, done: impl Fn(&Skarn) -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done(&harness.state) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        harness
            .event_loop
            .dispatch(Some(Duration::from_millis(2)), &mut harness.state)
            .expect("the event loop dispatches");
        harness.state.panel_refresh();
    }
}

/// The helper's handshake on a new link (`fake` is its far end): Skarn's `Hello` read, the
/// helper's sent with `services`, each of them ready.
fn helper_handshake(harness: &mut Harness, helper: &mut FakeHelper, services: &[Service]) {
    helper.expect_hello();
    helper.hello(services);
    let ready: Vec<_> = services.iter().map(|service| (*service, ServiceState::Ready)).collect();
    helper.ready(&ready);
    turn_until(harness, "the panel helper's handshake", |state| {
        let core = &state.panel.core;
        core.connected()
            && services
                .iter()
                .all(|service| core.services.get(service) == Some(&ServiceState::Ready))
    });
}

impl PanelHarness {
    /// [`PanelHarness::with`] the default [`Options`], or `None` (and why, printed) when the
    /// machine has no DRM node for the backend to name.
    pub(crate) fn new() -> Option<PanelHarness> {
        PanelHarness::with(Options::default())
    }

    /// A compositor with `options`' outputs and config, the panel switched on as a reload does,
    /// the stand-in in place, and both fakes attached and past their handshakes (the helper's
    /// services and skarn-auth's `Pam` and `Polkit` ready). What the UI would have heard so far
    /// is taken.
    pub(crate) fn with(options: Options) -> Option<PanelHarness> {
        let mut harness = Harness::new()?;
        let mut x = 0;
        for output in &options.outputs {
            let mode = (
                (f64::from(output.size.0) * output.scale).round() as i32,
                (f64::from(output.size.1) * output.scale).round() as i32,
            );
            harness.add_output_scaled(&output.name, mode, (x, 0), output.scale);
            x += output.size.0;
        }
        let mut config = options.config;
        config.general.panel = true;
        harness.state.binds = compile_binds(&config);
        harness.state.config = config.clone();
        harness.state.panel.stand_in = options.stand_in.map(StandIn);
        harness.state.apply_panel_config(&Config::without_panel(), &config);
        harness.dispatch();

        let (mut helper, helper_fd) = FakeHelper::pair();
        let (mut auth, auth_fd) = FakeAuth::pair();
        harness.state.attach_for_test(helper_fd, Some(auth_fd));
        auth.expect_hello();
        auth.hello(&[Service::Pam, Service::Polkit]);
        auth.ready();
        helper_handshake(&mut harness, &mut helper, &options.services);
        turn_until(&mut harness, "skarn-auth's handshake", |state| {
            let auth = &state.panel.core.auth;
            auth.connected() && auth.services.len() == 2
        });
        harness.state.panel_take_heard();
        harness.state.panel.host.take_events();
        let anchor = harness.state.clock.now().into();
        Some(PanelHarness {
            harness,
            helper,
            auth,
            services: options.services,
            anchor,
            rested: Duration::ZERO,
            wall: None,
            time: 0,
        })
    }

    /// One main-loop turn: the event sources, then the panel's step.
    pub(crate) fn turn(&mut self) {
        turn(&mut self.harness);
    }

    /// Turns until `done` holds; fails the test after 10 s.
    pub(crate) fn turn_until(&mut self, what: &str, done: impl Fn(&Skarn) -> bool) {
        turn_until(&mut self.harness, what, done);
    }

    /// A new fake helper in the old one's place, past its handshake: the restart after a crash
    /// or a broken rule (the core counts it in `test.spawns` and waits for this).
    pub(crate) fn reconnect_helper(&mut self) {
        let (mut helper, fd) = FakeHelper::pair();
        self.harness.state.attach_for_test(fd, None);
        let services = self.services.clone();
        helper_handshake(&mut self.harness, &mut helper, &services);
        self.helper = helper;
    }

    /// The next message Skarn sends the helper, turning the compositor until there is one.
    pub(crate) fn helper_next(&mut self) -> ToHelper {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some((message, _fds)) = self.helper.try_next() {
                return message;
            }
            assert!(Instant::now() < deadline, "Skarn sent the helper nothing");
            self.turn();
        }
    }

    /// The next request Skarn sends the helper (other messages are skipped), turning the
    /// compositor until there is one.
    pub(crate) fn helper_request(&mut self) -> (ReqId, Req) {
        loop {
            if let ToHelper::Request { req, body } = self.helper_next() {
                return (req, body);
            }
        }
    }

    /// The next message Skarn sends skarn-auth (checked for secrets), turning the compositor
    /// until there is one.
    pub(crate) fn auth_next(&mut self) -> ToAuth {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(message) = self.auth.try_next() {
                return message;
            }
            assert!(Instant::now() < deadline, "Skarn sent skarn-auth nothing");
            self.turn();
        }
    }

    /*
     * The fake clock
     */

    /// The fake clock's reading, in the terms of Skarn's clock (`Skarn::clock`): the instant the
    /// host's hover timing is ticked at.
    pub(crate) fn now(&self) -> Duration {
        self.anchor + self.rested
    }

    /// Time passes: the host's hover timing is ticked at the new instant (delayed hovers,
    /// graces and tooltips that are due now happen), the core's deadlines are looked at on its
    /// clock moved as far, a wall clock the test set moves too, and the compositor turns.
    pub(crate) fn advance(&mut self, by: Duration) {
        self.rested += by;
        let now = self.now();
        let state = &mut self.harness.state;
        state.panel.core.advance_clock(by);
        if let Some((unix_ms, utc_offset_s)) = self.wall.as_mut() {
            *unix_ms = unix_ms.saturating_add(i64::try_from(by.as_millis()).unwrap_or(i64::MAX));
            let set = frozen_at(*unix_ms, *utc_offset_s);
            state.panel_set_wall_clock(Some(set));
        }
        state.panel.host.hover_tick(now);
        state.panel_arm_hover();
        state.panel_host_flush();
        self.turn();
    }

    /// The panel's wall clock stands at `unix_ms` with `utc_offset_s`, frozen but for
    /// [`PanelHarness::advance`], which moves it.
    pub(crate) fn set_wall_clock(&mut self, unix_ms: i64, utc_offset_s: i32) {
        self.wall = Some((unix_ms, utc_offset_s));
        self.harness
            .state
            .panel_set_wall_clock(Some(frozen_at(unix_ms, utc_offset_s)));
        self.turn();
    }

    /*
     * Input
     */

    /// The next input event's timestamp.
    fn tick(&mut self) -> u32 {
        self.time = self.time.wrapping_add(1);
        self.time
    }

    /// The pointer moves to `point` (global logical coordinates), as a person moves it. The fake
    /// clock starts from this motion when it brought the pointer onto another widget.
    pub(crate) fn move_to(&mut self, point: impl Into<Point<f64, Logical>>) {
        let before = self.harness.state.panel.host.hovered_since();
        let time = self.tick();
        self.harness
            .state
            .pointer_motion_to(point.into(), time, InputSource::Physical);
        let after = self.harness.state.panel.host.hovered_since();
        // The same widget as before: its timing goes on from where it was.
        if after.is_none() || after != before {
            self.anchor = after.unwrap_or_else(|| self.harness.state.clock.now().into());
            self.rested = Duration::ZERO;
        }
        self.turn();
    }

    /// The pointer moves to `point` and rests there for `rest` on the fake clock.
    pub(crate) fn hover_at(&mut self, point: impl Into<Point<f64, Logical>>, rest: Duration) {
        self.move_to(point);
        self.advance(rest);
    }

    /// `button` goes down or up where the pointer is.
    pub(crate) fn button(&mut self, button: MouseButton, pressed: bool) {
        let code = match button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Middle => BTN_MIDDLE,
            MouseButton::Right => BTN_RIGHT,
        };
        let state = if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        let time = self.tick();
        self.harness
            .state
            .pointer_button(code, state, time, InputSource::Physical);
        self.turn();
    }

    /// The pointer moves to `point` and `button` clicks there.
    pub(crate) fn click_at(&mut self, point: impl Into<Point<f64, Logical>>, button: MouseButton) {
        self.move_to(point);
        self.button(button, true);
        self.button(button, false);
    }

    /// `chord` (the config's syntax: `Escape`, `Super+Space`, `Shift+Tab`, `a`) is typed on the
    /// seat's keyboard as a person types it, with binds: its modifiers go down, then its key,
    /// and all come up in reverse order.
    pub(crate) fn key(&mut self, chord: &str) {
        let parsed = parse_chord(chord).unwrap_or_else(|err| panic!("{chord:?}: {err}"));
        let stroke = self
            .harness
            .state
            .with_seat_keymap(|keymap, layout| crate::synthetic::keymap::resolve_chord(keymap, layout, &parsed))
            .expect("the seat has a keyboard")
            .unwrap_or_else(|err| panic!("{chord:?} is not on the keyboard: {err:?}"));
        let keys: Vec<u32> = stroke
            .mods
            .iter()
            .chain(std::iter::once(&stroke.keycode))
            .map(|key| key.raw())
            .collect();
        for key in &keys {
            self.harness.key(*key, KeyState::Pressed, InputSource::Physical, true);
        }
        for key in keys.iter().rev() {
            self.harness.key(*key, KeyState::Released, InputSource::Physical, true);
        }
        self.turn();
    }
}

/*
 * Anchors (CMP.1)
 */

impl PanelHarness {
    /// The anchors of every output, left to right, each with its output's name, as the next
    /// paint shows them (the `panel-layout` verb's data; rectangles output-local).
    pub(crate) fn anchors(&mut self) -> Vec<(String, Anchor)> {
        let outputs: Vec<String> = self.harness.state.space.outputs().map(|output| output.name()).collect();
        outputs
            .into_iter()
            .flat_map(|output| {
                let anchors = self.harness.state.panel_anchors(&output);
                anchors.into_iter().map(move |anchor| (output.clone(), anchor))
            })
            .collect()
    }

    /// The anchor `key` and its output; fails the test when no output shows it.
    pub(crate) fn anchor(&mut self, key: &str) -> (String, Anchor) {
        let anchors = self.anchors();
        let keys: Vec<&str> = anchors.iter().map(|(_, anchor)| anchor.key.as_str()).collect();
        let found = anchors.iter().find(|(_, anchor)| anchor.key == key).cloned();
        found.unwrap_or_else(|| panic!("no anchor {key:?} among {keys:?}"))
    }

    /// The middle of anchor `key`, in global logical coordinates.
    pub(crate) fn anchor_point(&mut self, key: &str) -> Point<f64, Logical> {
        let (output, anchor) = self.anchor(key);
        let state = &self.harness.state;
        let origin = state
            .space
            .outputs()
            .find(|candidate| candidate.name() == output)
            .and_then(|found| state.space.output_geometry(found))
            .map_or(Point::default(), |geometry| geometry.loc);
        let rect = anchor.rect;
        Point::from((
            f64::from(origin.x + rect.loc.x) + f64::from(rect.size.w) / 2.0,
            f64::from(origin.y + rect.loc.y) + f64::from(rect.size.h) / 2.0,
        ))
    }

    /// Left-clicks the middle of anchor `key`.
    pub(crate) fn click(&mut self, key: &str) {
        let point = self.anchor_point(key);
        self.click_at(point, MouseButton::Left);
    }

    /// Moves the pointer onto the middle of anchor `key` and rests there for `rest` on the fake
    /// clock.
    pub(crate) fn hover(&mut self, key: &str, rest: Duration) {
        let point = self.anchor_point(key);
        self.hover_at(point, rest);
    }
}

/// A wall clock override standing at `unix_ms`.
fn frozen_at(unix_ms: i64, utc_offset_s: i32) -> WallClockOverride {
    WallClockOverride {
        base: OverrideBase::Absolute { unix_ms },
        utc_offset_s,
        frozen: true,
    }
}

/*
 * The kit's own tests
 */

mod tests {
    use std::rc::Rc;

    use skarn_panel_proto::{auth::Secret, common::DomainSet};

    use super::*;
    use crate::{
        input::seat_tests::Watchdog,
        panel::{
            core::{
                auth::UnlockEvent,
                model::tests_support::app,
                requests::{ReplyTarget, DEFAULT_DEADLINE},
                PanelEvent,
            },
            host::{
                tests::{bar_button, bar_button_rect, controls_rect, Shared, TestSource, TestSurface, PREVIEW, TIP},
                Band, KeyboardMode, Place, ShellActivation, SurfaceSpec,
            },
            stats::HelperState,
        },
        ui::kit::TOOLTIP_DELAY,
    };

    /// The events the UI hears next, turning until there are some.
    fn events(h: &mut PanelHarness, what: &str) -> Vec<PanelEvent> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let events = h.state.panel_take_heard().1;
            if !events.is_empty() {
                return events;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            h.turn();
        }
    }

    fn app_ids(state: &Skarn) -> Vec<String> {
        state.panel.core.model.apps().map(|app| app.id.0.clone()).collect()
    }

    /// A harness whose surfaces the host's test source fills.
    fn with_test_source() -> Option<(PanelHarness, Rc<TestSource>)> {
        let source = Rc::new(TestSource::default());
        let options = Options {
            stand_in: Some(Box::new(Shared(source.clone()))),
            ..Options::default()
        };
        Some((PanelHarness::with(options)?, source))
    }

    #[test]
    fn a_snapshot_and_its_done_reach_the_model_and_a_request_its_reply() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("a snapshot's round trip");
        assert_eq!(h.state.panel_status().state, HelperState::Running);

        // Staged until the Done.
        h.helper.snapshot(
            Domain::Apps,
            [Object::App(app("firefox", "Firefox")), Object::App(app("foot", "Foot"))],
        );
        h.turn();
        assert!(app_ids(&h.state).is_empty(), "nothing applies before the done");
        h.helper.done();
        h.turn_until("the snapshot", |state| state.panel.core.model.apps().next().is_some());
        assert_eq!(app_ids(&h.state), ["firefox", "foot"]);
        assert!(h.state.panel.core.model.domain(Domain::Apps).synced);
        let (changed, _) = h.state.panel_take_heard();
        assert!(changed.contains(DomainSet::APPS));

        // A removal, in the next batch.
        h.helper.remove(ObjectRef::App(app("foot", "Foot").id));
        h.helper.done();
        h.turn_until("the removal", |state| state.panel.core.model.apps().count() == 1);

        // A request goes out and its reply comes back to its target.
        let sent = h.state.panel_request(Req::WeatherRefresh, ReplyTarget::Power).unwrap();
        let (req, body) = h.helper_request();
        assert_eq!((req, body), (sent, Req::WeatherRefresh));
        h.helper.reply(req, Ok(Answer::Ok));
        assert_eq!(
            events(&mut h, "the reply"),
            [PanelEvent::Reply {
                target: ReplyTarget::Power,
                result: Ok(Answer::Ok)
            }]
        );

        // The fake clock moves the core's deadlines too: an unanswered request times out.
        h.state.panel_request(Req::WeatherRefresh, ReplyTarget::Power).unwrap();
        h.helper_request();
        h.advance(DEFAULT_DEADLINE);
        assert_eq!(
            h.state.panel_take_heard().1,
            [PanelEvent::Reply {
                target: ReplyTarget::Power,
                result: Err(Failure::Timeout)
            }]
        );
    }

    #[test]
    fn a_malformed_packet_closes_the_link_without_a_panic() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("a malformed packet");
        h.helper
            .snapshot(Domain::Apps, [Object::App(app("firefox", "Firefox"))]);
        h.helper.done();
        h.turn_until("the snapshot", |state| state.panel.core.model.apps().count() == 1);

        // Not a frame of the wire format at all.
        h.helper.send_raw(&[0xff; 7], &[]);
        h.turn();
        assert!(h.helper.wait_closed(), "Skarn closed the link");
        assert!(!h.state.panel.core.connected());
        assert!(h.state.panel.core.helper.is_backing_off(), "the helper is restarted");
        assert_eq!(h.state.panel_status().state, HelperState::Restarting);

        // The restart: a new helper, a new snapshot.
        h.reconnect_helper();
        assert!(h.state.panel.core.connected());
        h.helper.snapshot(Domain::Apps, [Object::App(app("foot", "Foot"))]);
        h.helper.done();
        h.turn_until("the new helper's snapshot", |state| {
            state.panel.core.model.apps().any(|app| app.id.0 == "foot")
        });
    }

    #[test]
    fn the_fake_clock_drives_a_hover_delay_and_a_tooltip() {
        let Some((mut h, source)) = with_test_source() else {
            return;
        };
        let _watchdog = Watchdog::new("the hover delay");
        let at = (100, 100);
        let now: Duration = h.state.clock.now().into();
        let spec = SurfaceSpec::new(Band::Popup, OUT, Place::Fixed(at.into()));
        let card = h.state.panel.host.open(spec, now);
        source.set(card, TestSurface::Controls);
        h.turn();
        let centre = |widget| {
            let rect = controls_rect(widget);
            let x = at.0 + rect.loc.x + rect.size.w / 2;
            let y = at.1 + rect.loc.y + rect.size.h / 2;
            (f64::from(x), f64::from(y))
        };
        let entered = |h: &mut PanelHarness, widget| {
            h.state
                .panel
                .host
                .take_events()
                .contains(&(card, widget, ShellActivation::HoverEnter))
        };

        // The preview's hover waits 300 ms on the fake clock, not a moment less.
        h.hover_at(centre(PREVIEW), Duration::from_millis(299));
        assert!(!entered(&mut h, PREVIEW), "299 ms: nothing yet");
        h.advance(Duration::from_millis(1));
        assert!(entered(&mut h, PREVIEW), "300 ms: hovered");

        // A tooltip is due after the pointer rested for 500 ms.
        h.hover_at(centre(TIP), TOOLTIP_DELAY - Duration::from_millis(1));
        assert_eq!(h.state.panel.host.tooltip(), None);
        h.advance(Duration::from_millis(1));
        assert_eq!(h.state.panel.host.tooltip(), Some((card, TIP)));
    }

    #[test]
    fn a_click_reaches_the_bar_and_a_chord_the_surface_with_the_keyboard() {
        let Some((mut h, source)) = with_test_source() else {
            return;
        };
        let _watchdog = Watchdog::new("a click and a chord");
        let bar = h.state.panel.host.bar(OUT).expect("a bar");
        let button = bar_button_rect(1);
        let strip = 720 - h.state.panel.theme.bar_height;
        let point = (
            f64::from(button.loc.x + button.size.w / 2),
            f64::from(strip + button.loc.y + button.size.h / 2),
        );
        h.click_at(point, MouseButton::Left);
        let clicks: Vec<_> = h
            .state
            .panel
            .host
            .take_events()
            .into_iter()
            .filter(|(_, _, event)| matches!(event, ShellActivation::Click { .. }))
            .collect();
        assert_eq!(
            clicks,
            [(
                bar,
                bar_button(1),
                ShellActivation::Click {
                    button: MouseButton::Left,
                    double: false
                }
            )]
        );

        // A popup that takes the keyboard hears Escape, for its owner to close it.
        let now: Duration = h.state.clock.now().into();
        let spec = SurfaceSpec {
            keyboard: KeyboardMode::OnOpen,
            ..SurfaceSpec::new(Band::Popup, OUT, Place::Fixed((400, 100).into()))
        };
        let popup = h.state.panel.host.open(spec, now);
        source.set(popup, TestSurface::Popup);
        h.turn();
        h.key("Escape");
        let keys: Vec<_> = h
            .state
            .panel
            .host
            .take_keys()
            .into_iter()
            .map(|(id, key)| (id, key.modified))
            .collect();
        assert_eq!(keys, [(popup, smithay::input::keyboard::Keysym::Escape)]);
    }

    #[test]
    fn events_the_wall_clock_and_a_crash() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("events, the wall clock and a crash");
        // An event applies at its batch's done. The lock screen takes this one (S2 CMP.14): the
        // session locks, and both helpers hear it.
        h.helper.event(Event::LockRequested);
        h.helper.done();
        assert_eq!(events(&mut h, "the event"), [PanelEvent::LockRequested]);
        assert_eq!(h.state.lock.phase(), crate::lock::PhaseKind::Internal);
        while h.helper_next() != (ToHelper::LockState { locked: true }) {}
        assert_eq!(
            h.auth_next(),
            skarn_panel_proto::auth::ToAuth::LockState { locked: true }
        );

        // The wall clock stands where the test set it, and moves with the fake clock.
        let noon = 1_780_000_000_000;
        h.set_wall_clock(noon, 3600);
        let wall = |h: &PanelHarness| h.state.panel.clock.now(h.state.clock.now().into());
        assert_eq!((wall(&h).unix_ms, wall(&h).utc_offset_s), (noon, 3600));
        h.advance(Duration::from_secs(60));
        assert_eq!(wall(&h).unix_ms, noon + 60_000);

        // The helper crashes: the link is down and a restart is due.
        let helper = std::mem::replace(&mut h.helper, FakeHelper::pair().0);
        helper.close();
        h.turn_until("the link's end", |state| !state.panel.core.connected());
        assert_eq!(h.state.panel_status().state, HelperState::Restarting);
        h.reconnect_helper();
        assert!(h.state.panel.core.connected());
    }

    #[test]
    fn fake_auth_sees_a_secret_only_where_it_belongs() {
        let Some(mut h) = PanelHarness::new() else {
            return;
        };
        let _watchdog = Watchdog::new("the fake skarn-auth");
        let typed = "not-a-real-password-4711";
        h.auth.watch_secret(typed);
        let attempt = h.state.panel_unlock(Secret::from_bytes(typed.as_bytes()).unwrap());
        match h.auth_next() {
            ToAuth::UnlockTry { attempt, secret } => {
                assert_eq!(Some(attempt), h.auth.attempt());
                assert_eq!(secret.expose(), typed.as_bytes());
            }
            other => panic!("{other:?}"),
        }
        h.auth.pam_prompt(true, "Password: ");
        assert_eq!(
            events(&mut h, "the prompt"),
            [PanelEvent::Unlock(UnlockEvent::Prompt {
                attempt,
                echo: false,
                text: "Password: ".into(),
            })]
        );
        h.auth.pam_result(true);
        assert_eq!(
            events(&mut h, "the result"),
            [PanelEvent::Unlock(UnlockEvent::Result {
                attempt,
                outcome: UnlockOutcome::Unlocked
            })]
        );

        // The check itself: a secret in a message that carries none fails the test.
        let secrets = vec![typed.as_bytes().to_vec()];
        let leaked = [b"\x07".as_slice(), typed.as_bytes()].concat();
        let caught = std::panic::catch_unwind(|| assert_redacted(&ToAuth::Shutdown, &leaked, &secrets));
        assert!(caught.is_err(), "a leak is caught");
        assert_redacted(&ToAuth::Shutdown, b"\x07", &secrets);
    }
}
