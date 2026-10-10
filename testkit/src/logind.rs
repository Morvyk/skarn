//! `FakeLogind`: `org.freedesktop.login1` on a private system bus (04 §2.6.1).
//!
//! The manager answers the `Can*` questions (configurable), records the power verbs instead of
//! acting on them, hands out inhibitors as the write end of a pipe whose read end it watches (so a
//! test sees when the helper closes its sleep inhibitor), resolves every pid to one session, and
//! emits `PrepareForSleep` when the test says. The session `c1` records `SetLockedHint` and emits
//! `Lock` and `Unlock`. No power verb ever reaches the machine: the fake refuses to start on the
//! real system bus.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::interface;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedFd, OwnedObjectPath};

use crate::bus::{RealSystemBus, refuse_real_system_bus};
use crate::service::Service;
use crate::{Calls, PATIENCE};

/// The bus name.
pub const NAME: &str = "org.freedesktop.login1";
/// The manager's object.
pub const MANAGER_PATH: &str = "/org/freedesktop/login1";
/// The one session every pid belongs to.
pub const SESSION_PATH: &str = "/org/freedesktop/login1/session/c1";
/// Its id.
pub const SESSION_ID: &str = "c1";

/// An inhibitor the fake handed out.
#[derive(Clone, Debug)]
pub struct Inhibitor {
    pub what: String,
    pub who: String,
    pub why: String,
    pub mode: String,
    pub opened: Instant,
    /// When every copy of its fd was closed.
    pub closed: Option<Instant>,
}

#[derive(Default)]
struct State {
    calls: Calls,
    answers: Mutex<HashMap<String, String>>,
    inhibitors: Mutex<Vec<Inhibitor>>,
    locked_hint: Mutex<bool>,
}

/// A fake logind. Stopped, with its name, when dropped.
pub struct FakeLogind {
    service: Service,
    state: Arc<State>,
}

impl FakeLogind {
    /// Serves logind on the private system bus at `address`. Panics on the real system bus.
    pub fn start(address: &str) -> FakeLogind {
        FakeLogind::try_start(address).unwrap_or_else(|err| panic!("{err}"))
    }

    /// Serves logind on the private system bus at `address`, or refuses when the address leads to
    /// the real system bus (checked before anything connects).
    pub fn try_start(address: &str) -> Result<FakeLogind, RealSystemBus> {
        refuse_real_system_bus(Some(address))?;
        let state = Arc::new(State::default());
        let manager = Manager { state: state.clone() };
        let session = Session { state: state.clone() };
        let mut service = Service::start(address, "the fake logind", move |builder| {
            builder
                .name(NAME)?
                .serve_at(MANAGER_PATH, manager)?
                .serve_at(SESSION_PATH, session)
        });
        service.owns(NAME);
        Ok(FakeLogind { service, state })
    }

    /// The calls so far: `CanSuspend`, `Suspend false`, `Inhibit sleep|skarn|…|delay`,
    /// `GetSessionByPID 123`, `SetLockedHint true`, …
    pub fn calls(&self) -> Vec<String> {
        self.state.calls.all()
    }

    /// Waits for a call that starts with `prefix`.
    pub fn wait_call(&self, prefix: &str) -> String {
        self.state.calls.wait(prefix, PATIENCE)
    }

    /// What `method` (`CanSuspend`, `CanHibernate`, `CanReboot`, `CanPowerOff`) answers from now
    /// on: `"yes"`, `"no"`, `"challenge"`, `"na"`.
    pub fn set_answer(&self, method: &str, answer: &str) {
        self.state
            .answers
            .lock()
            .unwrap()
            .insert(method.to_owned(), answer.to_owned());
    }

    /// Every inhibitor handed out, in order, with its open and close times.
    pub fn inhibitors(&self) -> Vec<Inhibitor> {
        self.state.inhibitors.lock().unwrap().clone()
    }

    /// Waits until inhibitor `index` (in order of taking) is closed and returns it.
    pub fn wait_inhibitor_closed(&self, index: usize, timeout: Duration) -> Inhibitor {
        crate::wait_until(&format!("inhibitor {index} to close"), timeout, || {
            self.inhibitors()
                .get(index)
                .filter(|inhibitor| inhibitor.closed.is_some())
                .cloned()
        })
    }

    /// Emits the manager's `PrepareForSleep(start)`.
    pub fn emit_prepare_for_sleep(&self, start: bool) {
        let connection = self.service.connection().clone();
        self.service
            .run(async move {
                let emitter = SignalEmitter::new(&connection, MANAGER_PATH)?;
                Manager::prepare_for_sleep(&emitter, start).await
            })
            .expect("cannot emit PrepareForSleep");
    }

    /// Emits the session's `Lock` (what `loginctl lock-session` makes logind do).
    pub fn emit_lock(&self) {
        let connection = self.service.connection().clone();
        self.service
            .run(async move {
                let emitter = SignalEmitter::new(&connection, SESSION_PATH)?;
                Session::lock_signal(&emitter).await
            })
            .expect("cannot emit Lock");
    }

    /// Emits the session's `Unlock`.
    pub fn emit_unlock(&self) {
        let connection = self.service.connection().clone();
        self.service
            .run(async move {
                let emitter = SignalEmitter::new(&connection, SESSION_PATH)?;
                Session::unlock_signal(&emitter).await
            })
            .expect("cannot emit Unlock");
    }

    /// The session's `LockedHint`, as last set.
    pub fn locked_hint(&self) -> bool {
        *self.state.locked_hint.lock().unwrap()
    }
}

struct Manager {
    state: Arc<State>,
}

impl Manager {
    fn can(&self, method: &str, default: &str) -> String {
        self.state.calls.push(method);
        let answers = self.state.answers.lock().unwrap();
        answers.get(method).cloned().unwrap_or_else(|| default.to_owned())
    }

    fn power(&self, method: &str, interactive: bool) {
        self.state.calls.push(format!("{method} {interactive}"));
    }
}

#[interface(name = "org.freedesktop.login1.Manager")]
impl Manager {
    fn can_suspend(&self) -> String {
        self.can("CanSuspend", "yes")
    }

    fn can_hibernate(&self) -> String {
        self.can("CanHibernate", "na")
    }

    fn can_reboot(&self) -> String {
        self.can("CanReboot", "yes")
    }

    fn can_power_off(&self) -> String {
        self.can("CanPowerOff", "yes")
    }

    fn suspend(&self, interactive: bool) {
        self.power("Suspend", interactive);
    }

    fn hibernate(&self, interactive: bool) {
        self.power("Hibernate", interactive);
    }

    fn reboot(&self, interactive: bool) {
        self.power("Reboot", interactive);
    }

    fn power_off(&self, interactive: bool) {
        self.power("PowerOff", interactive);
    }

    /// The write end of a pipe; the fake keeps the read end and notes when it reads end of file,
    /// which is when the last copy of the write end closed.
    fn inhibit(&self, what: String, who: String, why: String, mode: String) -> zbus::fdo::Result<OwnedFd> {
        self.state.calls.push(format!("Inhibit {what}|{who}|{why}|{mode}"));
        let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)
            .map_err(|err| zbus::fdo::Error::Failed(format!("pipe: {err}")))?;
        let index = {
            let mut inhibitors = self.state.inhibitors.lock().unwrap();
            inhibitors.push(Inhibitor {
                what,
                who,
                why,
                mode,
                opened: Instant::now(),
                closed: None,
            });
            inhibitors.len() - 1
        };
        let state = self.state.clone();
        std::thread::Builder::new()
            .name("fake-inhibitor".into())
            .spawn(move || {
                let mut read = std::fs::File::from(read);
                let mut buffer = [0u8; 64];
                while matches!(read.read(&mut buffer), Ok(n) if n > 0) {}
                state.inhibitors.lock().unwrap()[index].closed = Some(Instant::now());
            })
            .map_err(|err| zbus::fdo::Error::Failed(format!("thread: {err}")))?;
        Ok(OwnedFd::from(write))
    }

    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, pid: u32) -> OwnedObjectPath {
        self.state.calls.push(format!("GetSessionByPID {pid}"));
        OwnedObjectPath::try_from(SESSION_PATH).unwrap()
    }

    fn get_session(&self, id: String) -> zbus::fdo::Result<OwnedObjectPath> {
        self.state.calls.push(format!("GetSession {id}"));
        if id == SESSION_ID || id == "auto" {
            Ok(OwnedObjectPath::try_from(SESSION_PATH).unwrap())
        } else {
            Err(zbus::fdo::Error::Failed(format!("No session '{id}' known")))
        }
    }

    #[zbus(signal)]
    async fn prepare_for_sleep(emitter: &SignalEmitter<'_>, start: bool) -> zbus::Result<()>;
}

struct Session {
    state: Arc<State>,
}

#[interface(name = "org.freedesktop.login1.Session")]
impl Session {
    #[zbus(property)]
    fn id(&self) -> String {
        SESSION_ID.to_owned()
    }

    #[zbus(property)]
    fn active(&self) -> bool {
        true
    }

    #[zbus(property, name = "Type")]
    fn session_type(&self) -> String {
        "wayland".to_owned()
    }

    #[zbus(property)]
    fn locked_hint(&self) -> bool {
        *self.state.locked_hint.lock().unwrap()
    }

    async fn set_locked_hint(&self, locked: bool, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.state.calls.push(format!("SetLockedHint {locked}"));
        *self.state.locked_hint.lock().unwrap() = locked;
        let _ = self.locked_hint_changed(&emitter).await;
    }

    /// What the backlight is set to; the fake has no device, so it only records the call.
    fn set_brightness(&self, subsystem: String, name: String, brightness: u32) {
        self.state
            .calls
            .push(format!("SetBrightness {subsystem} {name} {brightness}"));
    }

    /// `loginctl lock-session`: logind emits `Lock` on the session.
    async fn lock(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.state.calls.push("Lock");
        let _ = Session::lock_signal(&emitter).await;
    }

    async fn unlock(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.state.calls.push("Unlock");
        let _ = Session::unlock_signal(&emitter).await;
    }

    #[zbus(signal, name = "Lock")]
    async fn lock_signal(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal, name = "Unlock")]
    async fn unlock_signal(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}
