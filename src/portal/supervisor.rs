//! Starting xdg-desktop-portal-skarn and keeping it running, the session environment it exports,
//! and the gate that holds `[general] startup` back until it is ready.
//!
//! # Starting the portal
//!
//! Skarn starts the portal itself, on the main thread like every process it starts, and hands
//! it its Wayland connection rather than a socket to find: one end of a `UnixStream::pair()` is
//! inserted as a client with the role [`ClientRole::Portal`], the other end is inherited by the
//! process and named in `WAYLAND_SOCKET`. That socket pair is the privilege. Nothing else can
//! connect as the portal, and whoever runs the binary by hand gets an ordinary connection at
//! best. The binary is looked for in three fixed places ([`portal_binary`]), never in `PATH`.
//!
//! # Keeping it running
//!
//! The process part is every helper's ([`crate::helpers`]): the portal's [`Supervisor`] holds a
//! [`HelperSupervisor`] for it. A pidfd in the event loop reports the process's exit, a ping in
//! its client state the end of its Wayland connection. A portal whose connection is gone but
//! which lingers (Skarn killed the client for a protocol error, and the D-Bus side still holds
//! the bus name) gets SIGTERM, and SIGKILL 2 s later. Every exit goes through the helpers'
//! restart policy: the portal is restarted with a growing delay unless it said it cannot run in
//! this session (exit codes 2 and 3, [`PORTAL`]) or keeps dying, and the supervisor is then
//! `Failed`. `[general] portal = false` stops it (`Disabled`).
//!
//! The supervisor starts `Idle`. The configuration is applied before the portal is started, and
//! a `[general] portal` applied then is only recorded: acting on it would start the portal a
//! second time, and the second instance would find its bus name taken and exit 3 while the
//! supervisor watched the wrong process.
//!
//! # The session environment
//!
//! D-Bus-activated services (xdg-desktop-portal and its backends, notification daemons, ...) are
//! started by the bus or by systemd with their activation environment, not Skarn's, and only find
//! the display if somebody exports it there. Skarn decides what ([`ExportedEnv`]):
//! `WAYLAND_DISPLAY`, the desktop variables, the configured cursor and Chromium's extra flags
//! every child gets ([`Skarn::child_env`]) and `DISPLAY`. The portal applies it, since it has a
//! bus connection anyway: the whole map on every bind of its manager, then each change as a
//! batch to every bound manager ([`Supervisor::manager_bound`]; what one config reload changes
//! goes in one batch, [`apply_env_config`]), the first batch before it claims its bus name.
//! While the portal is `Disabled` or `Failed` Skarn runs
//! `dbus-update-activation-environment --systemd` itself ([`EnvFallback`]), for the whole map
//! and then for every change (a new `DISPLAY` after XWayland restarted must not be lost), except
//! after exit code 3: the name then belongs to the portal of another Skarn session of the same
//! user, whose services the export would point at this session. That holds until a portal of
//! this session is ready (and so owns the name), even once the portal is switched off.
//!
//! Both environments are shared by every graphical session of the user and outlive Skarn, so
//! Skarn leaves them as it found them ([`shared_env`]): before it first exports a variable,
//! through the portal or the fallback, it records what the systemd user manager holds for it
//! ([`SharedEnv`]), and when it exits it puts back what still holds its own values and has
//! systemd restart an xdg-desktop-portal still running for it
//! ([`Supervisor::restore_environment`]). A crash cannot.
//!
//! # The startup gate
//!
//! Programs started at login often use the portal straight away (a browser restoring its
//! windows, a screenshot tool binding its shortcut), or the names the panel's helpers own (a
//! notification sent before `org.freedesktop.Notifications` has its owner would have the bus
//! activate another daemon). `[general] startup` therefore runs once every waiter of the
//! [`StartupGate`] has reported ([`GateWaiter`]: the portal ready, the panel helper's names
//! claimed, the polkit agent registered), a waiter that is disabled or has failed counting as
//! reported, and 2 s after startup at the latest; once per compositor lifetime.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    ops::{Deref, DerefMut},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use skarn_protocols::portal::v1::server::skarn_portal_manager_v1::SkarnPortalManagerV1;
use smithay::reexports::{
    calloop::{
        ping::{make_ping, PingSource},
        timer::{TimeoutAction, Timer},
        RegistrationToken,
    },
    wayland_server::{
        backend::{ClientId, DisconnectReason, ObjectId},
        Resource,
    },
};
use tracing::{debug, error, info, warn};

// What the tests below take from here, from before the process part moved to `crate::helpers`.
#[cfg(test)]
use {
    crate::helpers::process::resolve_override,
    rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal},
    smithay::reexports::calloop::{generic::Generic, Interest, Mode, PostAction},
    std::{
        ffi::OsStr,
        os::unix::{fs::PermissionsExt, process::ExitStatusExt},
        process::ExitStatus,
    },
};

#[cfg(test)]
use super::shared_env::FakeSession;
use super::{
    protocol,
    shared_env::{self, SessionTools, SharedEnv},
};
use crate::{
    client::{ClientRole, ClientState},
    config::{self, GeneralConfig},
    helpers::{self, AfterExit, Failure, HelperExit, HelperProcess, HelperSpec, HelperSupervisor, ProcState},
    state::Skarn,
};

/// The portal's executable name, in every place it is looked for; also the program its client
/// is logged as.
pub const PORTAL_BINARY: &str = "xdg-desktop-portal-skarn";

/// The variable overriding where the portal is (development).
pub const PORTAL_ENV: &str = "SKARN_PORTAL";

/// The directory of Skarn's private helpers ([`helpers::LIBEXECDIR`]), named here too for the
/// code that has always found it here.
pub use crate::helpers::LIBEXECDIR;

/// The portal as a helper: exit codes 2 (no session bus) and 3 (another session owns the bus
/// name) say that it cannot run in this session.
pub const PORTAL: HelperSpec = HelperSpec {
    binary: PORTAL_BINARY,
    env_override: PORTAL_ENV,
    fatal_codes: &[2, 3],
    what: "the portal",
};

/// How long `[general] startup` waits for its waiters at most.
const STARTUP_GATE_TIMEOUT: Duration = Duration::from_secs(2);

/// What exports the session environment while the portal cannot, and puts it back at exit; the
/// `NAME=value` pairs follow.
pub(super) const FALLBACK_COMMAND: [&str; 2] = ["dbus-update-activation-environment", "--systemd"];

/// How long the exit waits for the fallback's exports still running: one finishing after the
/// restore would undo it.
const FALLBACK_WAIT: Duration = Duration::from_millis(150);

// ---------------------------------------------------------------------------------------------
// Restart policy
// ---------------------------------------------------------------------------------------------

/// How a portal process ended, or that it never started: 0 after a normal shutdown (end of its
/// Wayland connection, SIGTERM, the loss of its bus name), 1 on a fatal error, 2 without a
/// session bus, 3 when a live instance owns its bus name, 101 after a panic.
pub type PortalExit = HelperExit;

/// Why the supervisor gave up on the portal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailReason {
    /// There is no portal binary in any of the places it is looked for.
    NotInstalled,
    /// Exit code 2: no session bus, or the bus refused the name for another reason than an
    /// owner. Restarting cannot help.
    NoSessionBus,
    /// Exit code 3: a live instance owns the bus name, which means another Skarn session of this
    /// user. Restarting cannot help either.
    NameTaken,
    /// It ended [`helpers::RestartPolicy::MAX_RESTARTS`] times within
    /// [`helpers::RestartPolicy::WINDOW`] after being restarted.
    TooManyRestarts,
}

impl FailReason {
    /// Whether Skarn exports the session environment itself while failed for this reason: not
    /// when the bus name belongs to another session, whose activated services the export would
    /// point at this one.
    pub fn exports_env(self) -> bool {
        self != FailReason::NameTaken
    }
}

impl From<Failure> for FailReason {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::NotInstalled => FailReason::NotInstalled,
            Failure::FatalExit(3) => FailReason::NameTaken,
            // The portal's only other fatal code is 2 ([`PORTAL`]).
            Failure::FatalExit(_) => FailReason::NoSessionBus,
            Failure::TooManyRestarts => FailReason::TooManyRestarts,
        }
    }
}

impl From<FailReason> for Failure {
    fn from(reason: FailReason) -> Self {
        match reason {
            FailReason::NotInstalled => Failure::NotInstalled,
            FailReason::NoSessionBus => Failure::FatalExit(2),
            FailReason::NameTaken => Failure::FatalExit(3),
            FailReason::TooManyRestarts => Failure::TooManyRestarts,
        }
    }
}

/// What the supervisor does after the portal ended, in the portal's terms.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Start it again after this delay.
    Restart(Duration),
    /// Give up.
    Fail(FailReason),
}

/// The helpers' [`helpers::RestartPolicy`] with the portal's fatal codes and its verdict in the
/// portal's terms, as the tests below have driven the portal's policy since before it was every
/// helper's. The supervisor goes through [`HelperSupervisor::after_exit`], with the same codes
/// ([`PORTAL`]) and the same mapping ([`FailReason::from`]).
#[cfg(test)]
#[derive(Debug, Default)]
pub struct RestartPolicy(helpers::RestartPolicy);

#[cfg(test)]
impl RestartPolicy {
    pub const MAX_RESTARTS: usize = helpers::RestartPolicy::MAX_RESTARTS;

    pub fn after_exit(&mut self, exit: PortalExit, now: Instant) -> Verdict {
        match self.0.after_exit(exit, now, PORTAL.fatal_codes) {
            helpers::policy::Verdict::Restart(delay) => Verdict::Restart(delay),
            helpers::policy::Verdict::Fail(failure) => Verdict::Fail(failure.into()),
        }
    }

    pub fn delay(recent: usize) -> Duration {
        helpers::RestartPolicy::delay(recent)
    }

    pub fn reset(&mut self) {
        self.0.reset();
    }
}

// ---------------------------------------------------------------------------------------------
// Binary lookup
// ---------------------------------------------------------------------------------------------

/// The portal to start: `$SKARN_PORTAL`, `xdg-desktop-portal-skarn` next to Skarn's own
/// executable (a dev tree's `target/<profile>/`, where `cargo build --workspace` puts both), or
/// the one in [`LIBEXECDIR`], whichever is an executable file first ([`helpers::find_binary`],
/// never `PATH`). `None` when there is none.
pub fn portal_binary() -> Option<PathBuf> {
    helpers::find_binary(PORTAL_BINARY, PORTAL_ENV)
}

/// The first executable of `override_path`, `exe_dir/xdg-desktop-portal-skarn` and
/// `libexecdir/xdg-desktop-portal-skarn`.
#[cfg(test)]
fn find_portal_binary(override_path: Option<PathBuf>, exe_dir: Option<&Path>, libexecdir: &Path) -> Option<PathBuf> {
    helpers::process::search(PORTAL_BINARY, override_path, exe_dir, libexecdir)
}

/// Starts `binary` as the portal with `socket` as its Wayland connection: Skarn's environment
/// without `DISPLAY`, then `env` (what every child gets) and `WAYLAND_SOCKET` naming the socket;
/// stdin and stdout are `/dev/null`, stderr is Skarn's own (a panic lands in Skarn's log), and it
/// gets a process group of its own like every child. `WAYLAND_DISPLAY` stays set: the portal
/// takes `WAYLAND_SOCKET` first and hands the display to the helpers it starts itself.
///
/// The socket is created close-on-exec, and this copy is made inheritable only right before the
/// spawn: no `pre_exec` hook is needed, so `std` keeps spawning through `posix_spawn` and reports
/// a failed `exec` as an error. Every spawn happens on the main thread, so no other child can
/// inherit it in between. Skarn's copy is closed on return, leaving the portal the only holder.
fn spawn_portal_process(binary: &Path, socket: UnixStream, env: &[(&str, String)]) -> io::Result<Child> {
    let _spawning = crate::helpers::process::about_to_spawn();
    rustix::io::fcntl_setfd(&socket, rustix::io::FdFlags::empty())?;
    std::process::Command::new(binary)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .env_remove("DISPLAY")
        .envs(env.iter().map(|(name, value)| (*name, value.as_str())))
        .env("WAYLAND_SOCKET", socket.as_raw_fd().to_string())
        .process_group(0)
        .spawn()
}

// ---------------------------------------------------------------------------------------------
// The session environment
// ---------------------------------------------------------------------------------------------

/// The session environment Skarn exports, and how much of it has been handed on.
///
/// Variables are added and changed but never forgotten: one that goes away is set to `""`,
/// which unsets it. A map built afresh that lacks a variable for a moment (`DISPLAY` while
/// XWayland restarts) therefore keeps its last value instead of unsetting it.
#[derive(Debug, Default)]
pub struct ExportedEnv {
    /// Every variable with its current value.
    vars: BTreeMap<String, String>,
    /// The values last handed to the portal or the fallback.
    exported: BTreeMap<String, String>,
}

impl ExportedEnv {
    /// Sets `name` to `value` (`""` unsets it); whether its value changed.
    pub fn set(&mut self, name: &str, value: &str) -> bool {
        if self.vars.get(name).is_some_and(|old| old == value) {
            return false;
        }
        self.vars.insert(name.to_owned(), value.to_owned());
        true
    }

    /// The value of `name` (`""`: unset), `None` when the map has never had it.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// Merges `vars`, the environment as built from scratch.
    pub fn update<'a>(&mut self, vars: impl IntoIterator<Item = (&'a str, &'a str)>) {
        for (name, value) in vars {
            self.set(name, value);
        }
    }

    /// Every variable, in name order. They all count as exported from now on.
    pub fn take_all(&mut self) -> Vec<(String, String)> {
        self.exported = self.vars.clone();
        self.vars
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    }

    /// The variables whose value changed since the last export, in name order. They count as
    /// exported from now on.
    pub fn take_changes(&mut self) -> Vec<(String, String)> {
        let changes = env_diff(&self.exported, &self.vars);
        self.exported = self.vars.clone();
        changes
    }
}

/// The variables of `new` whose value differs from (or is missing in) `old`, in name order.
/// `new` always has every variable `old` has (the map never forgets one), so this is the whole
/// batch that turns `old` into `new`.
fn env_diff(old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) -> Vec<(String, String)> {
    new.iter()
        .filter(|(name, value)| old.get(*name) != Some(*value))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// The command line exporting `vars` with `command`: the command, then one `NAME=value` per
/// variable.
fn fallback_command_line(command: &[String], vars: &[(String, String)]) -> Vec<String> {
    command
        .iter()
        .cloned()
        .chain(vars.iter().map(|(name, value)| format!("{name}={value}")))
        .collect()
}

/// Exports the session environment while the portal cannot: `dbus-update-activation-environment
/// --systemd NAME=value ...`, which updates the D-Bus activation environment and the systemd
/// user manager's. It cannot unset a variable, so an unset one is exported empty.
#[derive(Debug)]
pub struct EnvFallback {
    /// The program and its leading arguments.
    command: Vec<String>,
    /// Runs that have not been reaped yet.
    running: Vec<Child>,
}

impl EnvFallback {
    /// Exports `vars` through `tools` (in unit tests a stand-in that touches no real session).
    /// The command runs detached like every child and is reaped later; a missing tool is
    /// logged, nothing more.
    fn run(&mut self, tools: &mut dyn SessionTools, vars: &[(String, String)]) {
        if vars.is_empty() {
            return;
        }
        self.reap();
        let Some(program) = self.command.first() else {
            return;
        };
        let names: Vec<&str> = vars.iter().map(|(name, _)| name.as_str()).collect();
        let argv = fallback_command_line(&self.command, vars);
        match tools.spawn(&argv) {
            Ok(Some(child)) => {
                info!(
                    pid = child.id(),
                    variables = names.join(" "),
                    "exporting the session environment with {program}"
                );
                self.running.push(child);
            }
            Ok(None) => {}
            Err(err) => error!(
                variables = names.join(" "),
                "cannot export the session environment with {program}: {err}"
            ),
        }
    }

    /// Reaps the runs that have finished.
    fn reap(&mut self) {
        config::reap_children(&mut self.running);
    }

    /// Compositor exit: waits for the runs still going until `deadline` and kills those that
    /// are still there then, so that none lands after the environment was put back.
    fn finish(&mut self, deadline: Instant) {
        self.reap();
        while !self.running.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
            self.reap();
        }
        for mut child in self.running.drain(..) {
            warn!(
                pid = child.id(),
                "an export of the session environment did not finish; killing it"
            );
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Default for EnvFallback {
    fn default() -> Self {
        EnvFallback {
            command: FALLBACK_COMMAND.map(String::from).to_vec(),
            running: Vec::new(),
        }
    }
}

/// The session environment ([`Skarn::session_env`]) of the Wayland socket `socket_name`:
/// `WAYLAND_DISPLAY`, what every child gets (`child_env`, [`config::child_env`]: the desktop
/// variables, the configured cursor, Chromium's extra flags, `DISPLAY` once XWayland is ready),
/// and, when XWayland is disabled or gone for good (not `xwayland`), an empty `DISPLAY`, which
/// unsets whatever an earlier session left there. While XWayland is starting or restarting
/// `DISPLAY` is left out, keeping the exported value until the new one is known.
pub fn session_env(
    socket_name: &str,
    child_env: Vec<(&'static str, String)>,
    xwayland: bool,
) -> Vec<(&'static str, String)> {
    let mut env = vec![("WAYLAND_DISPLAY", socket_name.to_owned())];
    env.extend(child_env);
    if !xwayland {
        env.push(("DISPLAY", String::new()));
    }
    env
}

// ---------------------------------------------------------------------------------------------
// The startup gate
// ---------------------------------------------------------------------------------------------

/// What the startup gate waits for (00 A16). Each reports once, through
/// [`Skarn::startup_gate_ready`]: when it is ready, and also when it is disabled, has failed or
/// is missing, since a waiter that will never be ready must not hold the gate for 2 s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum GateWaiter {
    /// The portal is ready: it owns its bus name and has applied the session environment.
    Portal,
    /// The panel helper has claimed `org.freedesktop.Notifications` and
    /// `org.kde.StatusNotifierWatcher` or found them taken (its final `Status` for both).
    #[cfg_attr(not(test), allow(dead_code))] // Registered and reported by the panel core (CORE.2).
    PanelNames,
    /// skarn-auth has registered its polkit agent or given up on it (its final `Status` of
    /// `Polkit`).
    #[cfg_attr(not(test), allow(dead_code))] // Registered and reported by the auth link (CORE.5).
    AuthAgent,
}

/// `[general] startup`, held back until every waiter has reported.
///
/// The portal is a waiter from the start: Skarn always either starts it or reports it disabled
/// or failed. The panel's waiters are registered when their helper is started, before the gate
/// is armed ([`StartupGate::wait_for`]). The gate opens once and stays open: the commands run
/// once per compositor lifetime, whatever opened the gate, and waiters registered or reporting
/// after that are ignored. Arming a gate whose waiters have all reported already (the portal
/// failed at once), or that was opened already, lets the commands through as they arrive.
#[derive(Debug)]
pub struct StartupGate {
    /// The commands behind the gate once it is armed.
    waiting: Option<Vec<String>>,
    /// The timer that opens the gate at the latest.
    timer: Option<RegistrationToken>,
    /// Whether the gate has opened.
    open: bool,
    /// The waiters that have not reported yet.
    pending: BTreeSet<GateWaiter>,
}

impl Default for StartupGate {
    fn default() -> Self {
        StartupGate {
            waiting: None,
            timer: None,
            open: false,
            pending: BTreeSet::from([GateWaiter::Portal]),
        }
    }
}

impl StartupGate {
    /// Puts `commands` behind the gate; they come straight back when it is open already, or when
    /// no waiter is left to wait for (the gate is then open).
    pub fn arm(&mut self, commands: Vec<String>) -> Option<Vec<String>> {
        if self.open {
            return Some(commands);
        }
        if self.pending.is_empty() {
            self.open = true;
            return Some(commands);
        }
        self.waiting = Some(commands);
        None
    }

    /// Makes the gate wait for `waiter` too, unless it is open already.
    #[cfg_attr(not(test), allow(dead_code))] // The panel core (CORE.2) and the auth link (CORE.5).
    pub fn wait_for(&mut self, waiter: GateWaiter) {
        if !self.open {
            self.pending.insert(waiter);
        }
    }

    /// `waiter` reported: whether that was the last one the gate waited for, so that an armed
    /// gate opens now. Never true for an open gate, nor for a waiter it was not waiting for.
    pub fn ready(&mut self, waiter: GateWaiter) -> bool {
        !self.open && self.pending.remove(&waiter) && self.pending.is_empty()
    }

    /// Whether the commands are behind the gate, waiting.
    pub fn is_armed(&self) -> bool {
        self.waiting.is_some()
    }

    /// The waiters that have not reported yet.
    pub fn pending(&self) -> impl Iterator<Item = GateWaiter> + '_ {
        self.pending.iter().copied()
    }

    /// Opens the gate: the commands to run now, empty when the gate was open already or has
    /// not been armed yet.
    pub fn open(&mut self) -> Vec<String> {
        self.open = true;
        self.pending.clear();
        self.waiting.take().unwrap_or_default()
    }

    /// Whether the gate has opened.
    pub fn is_open(&self) -> bool {
        self.open
    }
}

// ---------------------------------------------------------------------------------------------
// The supervisor
// ---------------------------------------------------------------------------------------------

/// What Skarn keeps for a running portal besides its process: its Wayland client and the source
/// waiting for the client's disconnect ping.
#[derive(Debug)]
pub struct PortalLink {
    client: ClientId,
    ping: RegistrationToken,
}

/// A portal process Skarn started and has not reaped yet.
type PortalProcess = HelperProcess<PortalLink>;

/// Starts the portal, watches it, restarts it and keeps the session environment it exports
/// (see the [module documentation](self)).
///
/// The process part is a [`HelperSupervisor`] (its `state`, `enabled` being `[general] portal`,
/// the restart policy, the processes told to stop by `[general] portal = false` and not reaped
/// yet), which the supervisor dereferences to.
#[derive(Debug)]
pub struct Supervisor {
    process: HelperSupervisor<PortalLink>,
    env: ExportedEnv,
    fallback: EnvFallback,
    /// The bound `skarn_portal_manager_v1`s: the portal's, and with the development switch
    /// those of other clients. The environment goes to each of them.
    managers: Vec<SkarnPortalManagerV1>,
    /// Exit code 3 left the session environment to another session's portal: Skarn exports
    /// nothing itself until a portal of this session is ready, not even once the portal is
    /// switched off.
    env_elsewhere: bool,
    /// The variables whose snapshot was taken for a batch that only went to a portal not yet
    /// ready. Such a portal holds the batch back while another process owns the bus name, so
    /// when it then exits with code 3 the snapshot holds the other Skarn session's values, not
    /// what the user's other sessions had: the exit would put a dead session's `WAYLAND_DISPLAY`
    /// back. Exit code 3 forgets their snapshot, and an export after it takes a new one.
    withheld: BTreeSet<String>,
    /// `[general] export_environment`: when off, nothing is exported, neither by the fallback
    /// nor by the portal, whose batches are empty (so it restarts no frontend either).
    export: bool,
    /// What the shared environment held before Skarn exported each variable, and what it
    /// exported, for the exit to put back.
    shared: SharedEnv,
    /// What reads and restores the shared environment and runs the fallback: the system's
    /// tools, a stand-in in unit tests.
    tools: Box<dyn SessionTools>,
    /// Unit tests' handle on the stand-in in `tools`.
    #[cfg(test)]
    session: FakeSession,
}

impl Supervisor {
    /// An `Idle` supervisor for `config`.
    pub fn new(config: &GeneralConfig) -> Self {
        // A test must never touch the environment or the services of the session it runs in.
        #[cfg(test)]
        let session = FakeSession::default();
        Supervisor {
            process: HelperSupervisor::new(PORTAL, config.portal),
            env: ExportedEnv::default(),
            fallback: EnvFallback::default(),
            managers: Vec::new(),
            env_elsewhere: false,
            withheld: BTreeSet::new(),
            export: config.export_environment,
            shared: SharedEnv::default(),
            #[cfg(not(test))]
            tools: Box::new(shared_env::SystemTools),
            #[cfg(test)]
            tools: Box::new(session.clone()),
            #[cfg(test)]
            session,
        }
    }

    /// The stand-in session the supervisor's tools act on in unit tests.
    #[cfg(test)]
    pub fn session(&self) -> &FakeSession {
        &self.session
    }

    /// The value of `name` in the exported environment (`""`: unset), `None` when Skarn has not
    /// made it part of the environment in this run.
    pub fn env_value(&self, name: &str) -> Option<&str> {
        self.env.get(name)
    }

    /// Sets one variable of the exported environment (`""` unsets it) and hands the change on
    /// at once ([`Supervisor::send_env_changes`]): `DISPLAY` when XWayland comes up or is gone for
    /// good. The whole map is built afresh whenever the portal starts or binds its manager
    /// ([`Skarn::refresh_portal_env`]), so this only carries later changes; those of a config
    /// reload go through [`apply_env_config`].
    pub fn set_env(&mut self, name: &str, value: &str) {
        if self.env.set(name, value) {
            self.send_env_changes();
        }
    }

    /// Hands on the variables that changed since the last batch, whatever recorded them
    /// ([`Supervisor::set_env`], [`Supervisor::update_env`]): to every bound manager as one batch,
    /// and while the portal is disabled or failed through the fallback too. Otherwise (the portal
    /// is starting, or waits for a restart) they wait for the next bind, which sends the whole
    /// map. Nothing goes out while the export is off, nor when nothing changed.
    pub fn send_env_changes(&mut self) {
        if !self.export {
            return;
        }
        let fallback = self.exports_env();
        if !fallback && self.managers.is_empty() {
            return;
        }
        let changes = self.take_env_changes();
        if changes.is_empty() {
            return;
        }
        self.before_export(&changes, fallback || self.portal_applies());
        for manager in &self.managers {
            protocol::send_env(manager, &changes);
        }
        if fallback {
            self.fallback.run(&mut *self.tools, &changes);
        }
    }

    /// `manager` was bound: it gets the whole environment as its first batch. Changes that the
    /// managers bound before it have not had yet (the map was rebuilt for this bind) go to them
    /// first.
    pub fn manager_bound(&mut self, manager: SkarnPortalManagerV1) {
        if !self.export {
            // The portal still waits for a first batch before it says it is ready.
            protocol::send_env(&manager, &[]);
            self.managers.push(manager);
            return;
        }
        let changes = self.take_env_changes();
        let vars = self.take_env();
        // The whole map holds every change.
        self.before_export(&vars, self.portal_applies());
        if !changes.is_empty() {
            for bound in &self.managers {
                protocol::send_env(bound, &changes);
            }
        }
        protocol::send_env(&manager, &vars);
        self.managers.push(manager);
    }

    /// `[general] export_environment` changed. Switching it on exports the whole environment,
    /// to the bound managers and through the fallback when Skarn exports it itself; switching
    /// it off only stops later exports. What was exported stays until Skarn exits and puts back
    /// what it found ([`Supervisor::restore_environment`]).
    pub fn set_export(&mut self, export: bool) {
        if self.export == export {
            return;
        }
        self.export = export;
        if !export {
            return;
        }
        let vars = self.take_env();
        let fallback = self.exports_env();
        if fallback || !self.managers.is_empty() {
            self.before_export(&vars, fallback || self.portal_applies());
        }
        for manager in &self.managers {
            protocol::send_env(manager, &vars);
        }
        if fallback {
            self.fallback.run(&mut *self.tools, &vars);
        }
    }

    /// Records what the shared environment holds for the variables of `vars` Skarn has not
    /// exported before, and `vars` as Skarn's values ([`SharedEnv::before_export`]): called
    /// right before a batch goes to the portal or the fallback. `applied` says whether the batch
    /// is exported now (by the fallback or a ready portal), not held back by a portal that may
    /// find its bus name taken (`withheld`).
    fn before_export(&mut self, vars: &[(String, String)], applied: bool) {
        if vars.is_empty() {
            return;
        }
        let snapshot = self.shared.before_export(&mut *self.tools, vars);
        if applied {
            for (name, _) in vars {
                self.withheld.remove(name);
            }
        } else {
            self.withheld.extend(snapshot);
        }
    }

    /// Whether a bound portal said it is ready: it owns the bus name and applies each batch as it
    /// comes.
    fn portal_applies(&self) -> bool {
        self.managers.iter().any(|manager| {
            manager
                .data::<protocol::ManagerData>()
                .is_some_and(|data| data.is_ready())
        })
    }

    /// Compositor exit, once the portal was told to stop: leaves the environment every session
    /// of the user shares as Skarn found it ([`shared_env::restore`]), waiting for the
    /// fallback's exports still running first. With `restart_frontend`, an xdg-desktop-portal
    /// or xdg-desktop-portal-gtk still running with Skarn's environment is restarted.
    ///
    /// Nothing happens when Skarn exported nothing, or when the environment belongs to another
    /// Skarn session's portal (exit code 3, and no portal of this session ready since): its
    /// values are that session's. Takes [`shared_env::EXIT_BUDGET`] at most.
    pub fn restore_environment(&mut self, restart_frontend: bool) {
        if self.shared.is_empty() {
            return;
        }
        if self.env_elsewhere {
            info!("leaving the session environment to the skarn session whose portal owns the bus name");
            return;
        }
        let deadline = Instant::now() + shared_env::EXIT_BUDGET;
        self.fallback.finish(Instant::now() + FALLBACK_WAIT);
        shared_env::restore(&self.shared, &mut *self.tools, deadline, restart_frontend);
    }

    /// The manager `id` was destroyed (by its client, or with its client).
    pub fn manager_gone(&mut self, id: &ObjectId) {
        self.managers.retain(|manager| manager.id() != *id);
    }

    /// The bound managers.
    pub fn managers(&self) -> &[SkarnPortalManagerV1] {
        &self.managers
    }

    /// A portal said it is ready: it owns the bus name, so the session environment is this
    /// session's to export again, by the fallback too, whatever an earlier exit code 3 said.
    pub fn portal_ready(&mut self) {
        self.env_elsewhere = false;
        // It applied its first batch once it owned the name.
        self.withheld.clear();
    }

    /// The whole exported environment, which counts as exported from now on: the portal's first
    /// batch after a bind, and the fallback's first run.
    pub fn take_env(&mut self) -> Vec<(String, String)> {
        self.env.take_all()
    }

    /// The exported variables that changed since the last batch, which count as exported from
    /// now on.
    pub fn take_env_changes(&mut self) -> Vec<(String, String)> {
        self.env.take_changes()
    }

    /// Merges the environment as built from scratch ([`Skarn::refresh_portal_env`]). Nothing is
    /// sent: whoever rebuilds it hands it on.
    pub fn update_env<'a>(&mut self, vars: impl IntoIterator<Item = (&'a str, &'a str)>) {
        self.env.update(vars);
    }

    /// Whether Skarn exports the environment itself: while the portal is disabled or failed, but
    /// not while another session's portal owns the bus name.
    fn exports_env(&self) -> bool {
        let exports = match self.state {
            ProcState::Disabled => true,
            ProcState::Failed(failure) => FailReason::from(failure).exports_env(),
            ProcState::Idle | ProcState::Running(_) | ProcState::Backoff { .. } => false,
        };
        exports && !self.env_elsewhere && self.export
    }

    /// Enters `Disabled` and exports the whole environment through the fallback, unless it is
    /// another session's.
    fn disable(&mut self) {
        self.state = ProcState::Disabled;
        if self.exports_env() {
            self.export_all();
        }
    }

    /// Enters `Failed`, exporting the whole environment through the fallback unless `reason`
    /// (or an earlier one) says that it is another session's.
    fn fail(&mut self, reason: FailReason) {
        self.state = ProcState::Failed(reason.into());
        if !reason.exports_env() {
            self.env_elsewhere = true;
            // The portal held its batch back: what the snapshot for it read was the other
            // session's export.
            let withheld = std::mem::take(&mut self.withheld);
            if !withheld.is_empty() {
                debug!(
                    variables = withheld.iter().map(String::as_str).collect::<Vec<_>>().join(" "),
                    "forgetting the snapshot taken over another skarn session's environment"
                );
            }
            self.shared.forget(&withheld);
        }
        if self.exports_env() {
            self.export_all();
        }
    }

    /// Runs the fallback for the whole map.
    fn export_all(&mut self) {
        let vars = self.take_env();
        self.before_export(&vars, true);
        self.fallback.run(&mut *self.tools, &vars);
    }

    /// Reaps the fallback's finished runs (once per main-loop turn, with the other children).
    pub fn reap(&mut self) {
        self.fallback.reap();
    }
}

impl Deref for Supervisor {
    type Target = HelperSupervisor<PortalLink>;

    fn deref(&self) -> &Self::Target {
        &self.process
    }
}

impl DerefMut for Supervisor {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.process
    }
}

/// The portal's process supervisor in the event loop's data, for its timers.
fn portal_process(state: &mut Skarn) -> &mut HelperSupervisor<PortalLink> {
    &mut state.portal.supervisor.process
}

/// Applies the session-environment part of `general` to `supervisor`, with every config
/// ([`Skarn::apply_config`]): Chromium's extra flags ([`config::export_chromium_flags`], made of
/// `inherited_chromium_flags`), the keyring's mark for Chromium and Electron
/// ([`config::export_keyring_mark`]) and the cursor ([`config::export_cursor`], falling back on
/// `inherited_cursor`), then `export_environment` ([`Supervisor::set_export`]). In that order,
/// since switching the export on hands on the whole environment at once: the flags and the cursor
/// in it must already be those of `general`, not the `--qt-version=6` or the theme of the config
/// before, taken back only afterwards. `session_env` is the environment as it is now, for
/// `general` ([`Skarn::session_env`]); with the export on, it is taken in first, so that it is
/// current.
///
/// Everything is only recorded until the end, where what changed goes out as one batch
/// ([`Supervisor::send_env_changes`]): a reload that changes the cursor and the flags hands on
/// each changed variable once, together, and one that switches the export on sends the whole map
/// and nothing more.
pub fn apply_env_config(
    supervisor: &mut Supervisor,
    general: &GeneralConfig,
    session_env: &[(&'static str, String)],
    inherited_chromium_flags: Option<&str>,
    inherited_cursor: &[(&'static str, String)],
) {
    // `[general] env` first: a CHROME_EXTRA_FLAGS it no longer sets is then Chromium's again.
    config::export_env(supervisor, general, &config::inherited_var);
    config::export_chromium_flags(supervisor, inherited_chromium_flags, general.chromium_prefer_qt6);
    config::export_keyring_mark(supervisor, &config::inherited_var, general.chromium_keyring);
    config::export_cursor(supervisor, general, inherited_cursor);
    if general.export_environment {
        supervisor.update_env(session_env.iter().map(|(name, value)| (*name, value.as_str())));
    }
    supervisor.set_export(general.export_environment);
    supervisor.send_env_changes();
}

impl Skarn {
    /// Starts the portal, unless `[general] portal = false`, and leaves `Idle`: from here on
    /// config changes start and stop it ([`Skarn::set_portal_enabled`]). Called once, by the
    /// backend's startup after the outputs and XWayland.
    pub fn start_portal(&mut self) {
        if !self.portal.supervisor.is_idle() {
            return;
        }
        if self.portal.supervisor.enabled {
            self.spawn_portal();
        } else {
            self.portal_disabled();
        }
    }

    /// Applies `[general] chromium_prefer_qt6`, `chromium_keyring`, the cursor and
    /// `export_environment` to the session environment ([`apply_env_config`]).
    pub fn apply_env_config(&mut self, general: &GeneralConfig) {
        // Headless Skarn never exports its environment, whatever the config says (04 TD4).
        let headless;
        let general = if self.backend.is_headless() && general.export_environment {
            headless = crate::backend::headless::without_export(general);
            &headless
        } else {
            general
        };
        let env = self.session_env();
        apply_env_config(
            &mut self.portal.supervisor,
            general,
            &env,
            config::inherited_chromium_flags(),
            &config::inherited_cursor_env(),
        );
    }

    /// Applies `[general] portal`. Before [`Skarn::start_portal`] it is only recorded; after
    /// it, switching the portal off stops it (SIGTERM, then SIGKILL after 2 s) and switching it
    /// on starts it with a clean restart history.
    pub fn set_portal_enabled(&mut self, enabled: bool) {
        let supervisor = &mut self.portal.supervisor;
        if supervisor.enabled == enabled {
            return;
        }
        supervisor.enabled = enabled;
        if matches!(supervisor.state, ProcState::Idle) {
            return;
        }
        if enabled {
            info!("[general] portal = true: starting the portal");
            supervisor.policy.reset();
            self.spawn_portal();
            return;
        }
        info!("[general] portal = false: stopping the portal");
        supervisor.stop(&self.handle, portal_process);
        self.portal_disabled();
    }

    /// The session environment as it is now ([`session_env`]).
    pub fn session_env(&self) -> Vec<(&'static str, String)> {
        session_env(&self.socket_name, self.child_env(), self.xwayland.is_some())
    }

    /// Builds the exported environment afresh from [`Skarn::session_env`]: whenever the portal
    /// starts or binds its manager, and before Skarn exports the environment itself. Changes
    /// that come in between reach it through [`Supervisor::set_env`] (`DISPLAY`) and
    /// [`apply_env_config`] (config reloads), but the configured cursor and Chromium's extra
    /// flags are only known from the config: it is loaded at startup before anything could report
    /// them.
    pub fn refresh_portal_env(&mut self) {
        let env = self.session_env();
        self.portal
            .supervisor
            .update_env(env.iter().map(|(name, value)| (*name, value.as_str())));
    }

    /// Puts `commands` (`[general] startup`) behind the startup gate: they run once every waiter
    /// has reported ([`Skarn::startup_gate_ready`]), after 2 s at the latest, or at once when
    /// every waiter has reported already (the portal was disabled or has failed, and nothing else
    /// waits). Called once, by the backend's startup, after every waiter was registered.
    pub fn arm_startup_gate(&mut self, commands: Vec<String>) {
        if let Some(commands) = self.portal.gate.arm(commands) {
            debug!("startup gate open: nothing to wait for");
            self.run_startup_commands(commands);
            return;
        }
        match self
            .handle
            .insert_source(Timer::from_duration(STARTUP_GATE_TIMEOUT), |_, _, state| {
                // This timer is the one firing: it goes away on its own.
                state.portal.gate.timer = None;
                let pending: Vec<GateWaiter> = state.portal.gate.pending().collect();
                debug!(?pending, "still waiting for the startup gate's waiters after 2 s");
                state.release_startup_gate("not every waiter was ready within 2 s");
                TimeoutAction::Drop
            }) {
            Ok(timer) => self.portal.gate.timer = Some(timer),
            Err(err) => {
                warn!(
                    "cannot wait for the startup gate's waiters before the startup commands: {}",
                    err.error
                );
                self.release_startup_gate("no timer to wait with");
            }
        }
    }

    /// `waiter` reported: it is ready, disabled, has failed or is missing. The gate opens when it
    /// was the last waiter and the commands are armed; before they are, [`Skarn::arm_startup_gate`]
    /// finds nothing left to wait for and runs them at once. A report after the gate opened is
    /// ignored.
    pub fn startup_gate_ready(&mut self, waiter: GateWaiter) {
        if !self.portal.gate.ready(waiter) {
            return;
        }
        debug!(?waiter, "the startup gate's last waiter reported");
        if self.portal.gate.is_armed() {
            self.release_startup_gate("every waiter reported");
        }
    }

    /// Opens the startup gate, running `[general] startup` once per compositor lifetime:
    /// when every waiter has reported, and 2 s after startup. `why` says which, for the log.
    pub fn release_startup_gate(&mut self, why: &str) {
        if self.portal.gate.is_open() {
            return;
        }
        if let Some(timer) = self.portal.gate.timer.take() {
            self.handle.remove(timer);
        }
        debug!(why, "startup gate open");
        let commands = self.portal.gate.open();
        self.run_startup_commands(commands);
    }

    /// Spawns the startup commands, each through `sh -c`, and then the XDG autostart entries
    /// when this session runs them ([`crate::autostart`]).
    fn run_startup_commands(&mut self, commands: Vec<String>) {
        for command in commands {
            self.spawn(&config::Command::Shell(command));
        }
        self.run_autostart();
    }

    /// Compositor exit: SIGTERM to every portal process, without waiting. Its Wayland connection
    /// closes with the display anyway.
    pub fn stop_portal(&self) {
        self.portal.supervisor.terminate_all();
    }

    /// Compositor exit, after [`Skarn::stop_portal`]: puts back the session environment Skarn
    /// found, and has systemd restart an xdg-desktop-portal still running for Skarn unless
    /// `SKARN_PORTAL_NO_XDP_RESTART` turns that off, as it does for the portal
    /// ([`Supervisor::restore_environment`]). Half a second at most.
    ///
    /// Only a graceful exit comes here: after a crash the environment stays Skarn's.
    pub fn restore_session_env(&mut self) {
        let value = std::env::var(shared_env::NO_RESTART_ENV).ok();
        let restart_frontend = !shared_env::no_restart(value.as_deref());
        self.portal.supervisor.restore_environment(restart_frontend);
    }

    /// Looks the binary up and starts the portal; a failure goes through the restart policy
    /// like an exit.
    fn spawn_portal(&mut self) {
        let Some(binary) = portal_binary() else {
            warn!(
                "{PORTAL_BINARY} was found neither through {PORTAL_ENV}, next to skarn nor in {LIBEXECDIR}: \
                 no screen sharing, global shortcuts or file dialogs through the portal (from a source tree, \
                 start Skarn with `cargo run`, or build it with `cargo build --workspace`)"
            );
            self.portal_failed(FailReason::NotInstalled);
            return;
        };
        self.refresh_portal_env();
        let serial = self.portal.supervisor.next_serial();
        match self.launch_portal(&binary, serial) {
            Ok(process) => {
                info!(pid = process.child.id(), binary = %binary.display(), "portal started");
                self.portal.supervisor.state = ProcState::Running(process);
            }
            Err(err) => {
                warn!(binary = %binary.display(), "cannot start the portal: {err}");
                self.portal_ended(PortalExit::NotStarted);
            }
        }
    }

    /// Starts `binary` over a fresh socket pair whose server end is inserted as the portal's
    /// client, and watches the process and its connection. Everything created is undone on
    /// failure; a process left without its pidfd could not be supervised and is killed.
    fn launch_portal(&mut self, binary: &Path, serial: u64) -> io::Result<PortalProcess> {
        let (server, socket) = UnixStream::pair()?;
        let (ping, ping_source) = make_ping()?;
        let data = Arc::new(ClientState {
            role: ClientRole::Portal,
            disconnect: Some(ping),
            program: Some(PORTAL_BINARY.into()),
            ..Default::default()
        });
        let client = self.display_handle.insert_client(server, data.clone())?.id();
        let env = self.child_env();
        let mut child = match spawn_portal_process(binary, socket, &env) {
            Ok(child) => child,
            Err(err) => {
                self.kill_portal_client(&client);
                return Err(err);
            }
        };
        match self.watch_portal(serial, &child, ping_source) {
            Ok((pidfd, ping)) => {
                info!(
                    ?client,
                    pid = child.id(),
                    program = data.program.as_deref(),
                    role = %data.role,
                    "wayland client connected"
                );
                Ok(HelperProcess::new(
                    &PORTAL,
                    serial,
                    child,
                    pidfd,
                    PortalLink { client, ping },
                ))
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                self.kill_portal_client(&client);
                Err(err)
            }
        }
    }

    /// Watches `child` through its pidfd for its exit and `ping` for the end of its connection.
    fn watch_portal(
        &mut self,
        serial: u64,
        child: &Child,
        ping: PingSource,
    ) -> io::Result<(Arc<OwnedFd>, RegistrationToken)> {
        let ping = self
            .handle
            .insert_source(ping, move |(), _, state| state.portal_disconnected(serial))
            .map_err(|err| io::Error::other(err.error))?;
        match helpers::watch_exit(&self.handle, child, move |state: &mut Skarn| {
            state.portal_exited(serial)
        }) {
            Ok(pidfd) => Ok((pidfd, ping)),
            Err(err) => {
                self.handle.remove(ping);
                Err(err)
            }
        }
    }

    /// Closes the portal's client, if it is still connected.
    fn kill_portal_client(&self, client: &ClientId) {
        self.display_handle
            .backend_handle()
            .kill_client(client.clone(), DisconnectReason::ConnectionClosed);
    }

    /// The pidfd reports that the process with `serial` exited.
    fn portal_exited(&mut self, serial: u64) {
        let supervisor = &mut self.portal.supervisor;
        if let Some(process) = supervisor.take_stopping(serial) {
            let exit = self.reap_portal(process);
            info!(%exit, "portal stopped");
            return;
        }
        let Some(process) = supervisor.take_running(serial) else {
            return;
        };
        let uptime = process.started.elapsed();
        let pid = process.child.id();
        let exit = self.reap_portal(process);
        warn!(pid, %exit, ?uptime, "the portal exited");
        self.portal_ended(exit);
    }

    /// Stops watching `process` and reaps it (its pidfd is readable, so it has exited).
    fn reap_portal(&mut self, process: PortalProcess) -> PortalExit {
        let (exit, link) = process.reap(&self.handle);
        self.handle.remove(link.ping);
        // The connection normally closed with the process; a copy of the socket it passed on
        // must not keep the privileged client alive.
        self.kill_portal_client(&link.client);
        exit
    }

    /// The portal ended (or never started): restart it after the policy's delay, or give up.
    fn portal_ended(&mut self, exit: PortalExit) {
        let after = self
            .portal
            .supervisor
            .after_exit(&self.handle, exit, |state: &mut Skarn| state.portal_backoff_over());
        match after {
            AfterExit::Backoff(delay) => info!("restarting the portal in {delay:?}"),
            // The policy still bounds the restarts.
            AfterExit::RestartNow => self.spawn_portal(),
            AfterExit::Failed(failure) => self.portal_failed(failure.into()),
        }
    }

    /// The restart delay is over.
    fn portal_backoff_over(&mut self) {
        // The timer firing is the one in the state; it goes away on its own.
        if self.portal.supervisor.is_backing_off() {
            self.spawn_portal();
        }
    }

    /// The Wayland connection of the process with `serial` closed. An exit closes it too, and
    /// the pidfd reports that; a process that is still there is told to stop, so that its
    /// D-Bus side does not keep the bus name from its successor.
    fn portal_disconnected(&mut self, serial: u64) {
        let ProcState::Running(process) = &mut self.portal.supervisor.state else {
            return;
        };
        if process.serial != serial || process.kill_timer.is_some() {
            return;
        }
        if matches!(process.child.try_wait(), Ok(Some(_))) {
            return;
        }
        info!(
            pid = process.child.id(),
            "the portal's wayland connection closed; stopping it"
        );
        process.terminate(&self.handle, portal_process);
    }

    /// `[general] portal = false`: Skarn exports the environment itself from now on, and the
    /// startup commands need not wait for the portal.
    fn portal_disabled(&mut self) {
        info!("the portal is disabled");
        self.refresh_portal_env();
        self.portal.supervisor.disable();
        self.startup_gate_ready(GateWaiter::Portal);
    }

    /// Gives up on the portal for `reason`.
    fn portal_failed(&mut self, reason: FailReason) {
        match reason {
            FailReason::NotInstalled => {}
            FailReason::NoSessionBus => warn!("the portal has no D-Bus session bus (exit code 2); not restarting it"),
            FailReason::NameTaken => warn!(
                "another instance owns the portal's bus name (exit code 3), most likely another skarn session's; \
                 not restarting it, and leaving the activation environment to that session"
            ),
            FailReason::TooManyRestarts => error!(
                "the portal ended again after {} restarts within {} s; giving up on it until [general] portal \
                 is switched off and on",
                helpers::RestartPolicy::MAX_RESTARTS,
                helpers::RestartPolicy::WINDOW.as_secs()
            ),
        }
        self.refresh_portal_env();
        self.portal.supervisor.fail(reason);
        self.startup_gate_ready(GateWaiter::Portal);
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use smithay::reexports::{calloop::EventLoop, wayland_server::Display};

    use super::*;

    // --- Restart policy -----------------------------------------------------------------------

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn every_end_but_codes_2_and_3_is_restarted_with_a_growing_delay() {
        let start = Instant::now();
        let mut policy = RestartPolicy::default();
        // 0 (Wayland connection gone, bus name lost), 1 (fatal), a signal, a panic, a failed
        // spawn: all restarted, 1 s, 2 s, 4 s, 8 s, 16 s after one another.
        let exits = [
            PortalExit::Code(0),
            PortalExit::Code(1),
            PortalExit::Signal(9),
            PortalExit::Code(101),
            PortalExit::NotStarted,
        ];
        for (n, exit) in exits.into_iter().enumerate() {
            assert_eq!(
                policy.after_exit(exit, start + secs(n as u64)),
                Verdict::Restart(secs(1 << n)),
                "{exit}"
            );
        }
    }

    #[test]
    fn codes_2_and_3_fail_at_once_and_do_not_count() {
        let now = Instant::now();
        let mut policy = RestartPolicy::default();
        assert_eq!(
            policy.after_exit(PortalExit::Code(2), now),
            Verdict::Fail(FailReason::NoSessionBus)
        );
        assert_eq!(
            policy.after_exit(PortalExit::Code(3), now),
            Verdict::Fail(FailReason::NameTaken)
        );
        // Even with a full history the reason is the exit code, not the count.
        for n in 0..RestartPolicy::MAX_RESTARTS {
            policy.after_exit(PortalExit::Code(1), now + secs(n as u64));
        }
        assert_eq!(
            policy.after_exit(PortalExit::Code(3), now + secs(10)),
            Verdict::Fail(FailReason::NameTaken)
        );
        // And they left no trace: a fresh policy's first restart is 1 s.
        let mut policy = RestartPolicy::default();
        policy.after_exit(PortalExit::Code(2), now);
        policy.after_exit(PortalExit::Code(3), now);
        assert_eq!(policy.after_exit(PortalExit::Code(1), now), Verdict::Restart(secs(1)));
        assert!(FailReason::NoSessionBus.exports_env());
        assert!(!FailReason::NameTaken.exports_env(), "another session's environment");
        assert!(FailReason::NotInstalled.exports_env());
        assert!(FailReason::TooManyRestarts.exports_env());
    }

    #[test]
    fn the_sixth_end_within_60_s_gives_up() {
        let start = Instant::now();
        let mut policy = RestartPolicy::default();
        for n in 0..5 {
            assert!(matches!(
                policy.after_exit(PortalExit::Code(1), start + secs(n * 10)),
                Verdict::Restart(_)
            ));
        }
        assert_eq!(
            policy.after_exit(PortalExit::Signal(11), start + secs(59)),
            Verdict::Fail(FailReason::TooManyRestarts)
        );
    }

    #[test]
    fn restarts_older_than_60_s_are_forgotten() {
        let start = Instant::now();
        let mut policy = RestartPolicy::default();
        for n in 0..5 {
            policy.after_exit(PortalExit::Code(0), start + secs(n));
        }
        // 60 s after the first restart it no longer counts: one slot, and the delay follows the
        // four restarts left (at 1..=4 s).
        assert_eq!(
            policy.after_exit(PortalExit::Code(0), start + secs(60)),
            Verdict::Restart(secs(16))
        );
        // A portal that crashes once in a long while comes back after 1 s every time.
        let mut policy = RestartPolicy::default();
        for n in 0..10 {
            assert_eq!(
                policy.after_exit(PortalExit::Code(1), start + secs(n * 120)),
                Verdict::Restart(secs(1))
            );
        }
    }

    #[test]
    fn the_delay_doubles_up_to_30_s_and_a_reset_forgets_the_history() {
        let delays: Vec<Duration> = (0..8).map(RestartPolicy::delay).collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 30, 30, 30].map(secs), "1 s · 2ⁿ, at most 30 s");
        assert_eq!(RestartPolicy::delay(usize::MAX), secs(30));

        let now = Instant::now();
        let mut policy = RestartPolicy::default();
        for _ in 0..RestartPolicy::MAX_RESTARTS {
            policy.after_exit(PortalExit::Code(1), now);
        }
        policy.reset();
        assert_eq!(policy.after_exit(PortalExit::Code(1), now), Verdict::Restart(secs(1)));
    }

    #[test]
    fn exit_statuses_become_codes_and_signals() {
        // Wait statuses as the kernel reports them: the code in the second byte, or the signal.
        assert_eq!(PortalExit::from(ExitStatus::from_raw(3 << 8)), PortalExit::Code(3));
        assert_eq!(PortalExit::from(ExitStatus::from_raw(0)), PortalExit::Code(0));
        assert_eq!(PortalExit::from(ExitStatus::from_raw(101 << 8)), PortalExit::Code(101));
        assert_eq!(
            PortalExit::from(ExitStatus::from_raw(libc::SIGKILL)),
            PortalExit::Signal(9)
        );
        assert_eq!(PortalExit::Code(2).to_string(), "exit code 2");
        assert_eq!(PortalExit::Signal(15).to_string(), "signal 15");
    }

    // --- Binary lookup ------------------------------------------------------------------------

    /// A directory of its own under the system's temporary directory.
    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("skarn-test-portal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Creates `dir/name` (and `dir`) as a shell script with the permission bits `mode`.
    fn script(dir: &Path, name: &str, mode: u32, body: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn the_portal_is_looked_for_in_three_places_never_in_path() {
        let root = temp_dir("lookup");
        let exe_dir = root.join("target/debug");
        let libexec = root.join("lib/skarn");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&exe_dir).unwrap();
        std::fs::create_dir_all(&libexec).unwrap();
        let lookup = |override_path: Option<&str>| {
            let override_path = resolve_override(override_path.map(OsStr::new), Some(&root));
            find_portal_binary(override_path, Some(&exe_dir), &libexec)
        };

        assert_eq!(lookup(None), None, "nothing installed");
        // A bare name is never searched in PATH (where `sh` would be found).
        assert_eq!(lookup(Some("sh")), None);

        let installed = script(&libexec, PORTAL_BINARY, 0o755, "");
        assert_eq!(lookup(None), Some(installed.clone()));

        // The dev tree's sibling wins over the installed one, but only when it can run.
        let sibling = script(&exe_dir, PORTAL_BINARY, 0o644, "");
        assert_eq!(lookup(None), Some(installed.clone()));
        std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(lookup(None), Some(sibling.clone()));

        // $SKARN_PORTAL wins when it is an executable, relative to where Skarn was started or
        // absolute; empty means unset, and anything else lets the search go on.
        let custom = script(&elsewhere, "probe", 0o700, "");
        assert_eq!(lookup(Some(custom.to_str().unwrap())), Some(custom.clone()));
        assert_eq!(lookup(Some("elsewhere/probe")), Some(custom.clone()));
        assert_eq!(lookup(Some("")), Some(sibling.clone()));
        assert_eq!(lookup(Some("elsewhere/missing")), Some(sibling.clone()));
        assert_eq!(lookup(Some("elsewhere")), Some(sibling.clone()), "a directory");
        script(&elsewhere, "not-executable", 0o644, "");
        assert_eq!(lookup(Some("elsewhere/not-executable")), Some(sibling.clone()));
        // Without a working directory a relative override cannot be resolved.
        assert_eq!(resolve_override(Some(OsStr::new("elsewhere/probe")), None), None);
        assert_eq!(resolve_override(Some(OsStr::new("")), Some(&root)), None);
        assert_eq!(resolve_override(None, Some(&root)), None);

        // A directory named like the portal does not count.
        std::fs::remove_file(&sibling).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        assert_eq!(lookup(None), Some(installed));
        assert!(Path::new(LIBEXECDIR).is_absolute(), "{LIBEXECDIR}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_portal_inherits_its_socket_as_wayland_socket_and_nothing_else_keeps_it() {
        let root = temp_dir("spawn");
        let out = root.join("out");
        // What the portal sees: the socket behind WAYLAND_SOCKET, DISPLAY and the child env.
        let binary = script(
            &root,
            "portal",
            0o755,
            r#"{
    echo "socket=$(readlink /proc/self/fd/$WAYLAND_SOCKET)"
    echo "display=${DISPLAY-unset}"
    echo "desktop=$XDG_CURRENT_DESKTOP"
} > "$SKARN_TEST_OUT"
"#,
        );
        let env = [
            ("XDG_CURRENT_DESKTOP", "skarn".to_string()),
            ("SKARN_TEST_OUT", out.display().to_string()),
        ];
        // The script was just written: until another test's fork has exec'd, that child may
        // still hold the descriptor it was written through, and exec fails with ETXTBSY.
        let mut attempts = 0;
        let (mut server, socket_link, mut child) = loop {
            let (server, socket) = UnixStream::pair().unwrap();
            let socket_link = std::fs::read_link(format!("/proc/self/fd/{}", socket.as_raw_fd())).unwrap();
            match spawn_portal_process(&binary, socket, &env) {
                Ok(child) => break (server, socket_link, child),
                Err(err) if err.raw_os_error() == Some(libc::ETXTBSY) && attempts < 100 => {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("cannot start the stand-in portal: {err}"),
            }
        };
        assert!(child.wait().unwrap().success());

        let seen = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            seen,
            format!("socket={}\ndisplay=unset\ndesktop=skarn\n", socket_link.display())
        );
        // Skarn kept no copy of the portal's end: with the portal gone, the connection is.
        server.set_read_timeout(Some(secs(5))).unwrap();
        let mut buffer = [0u8; 8];
        assert_eq!(server.read(&mut buffer).unwrap(), 0, "end of file");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_pidfd_stops_the_process_and_reports_its_exit_to_the_event_loop() {
        // What `watch_portal` and `terminate_portal` do, around a process that waits for input.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "read line"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pidfd = Arc::new(pidfd_open(Pid::from_child(&child), PidfdFlags::empty()).unwrap());
        let mut event_loop = EventLoop::<bool>::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(
                Generic::new(pidfd.clone(), Interest::READ, Mode::Level),
                |_, _, exited| {
                    *exited = true;
                    Ok(PostAction::Remove)
                },
            )
            .unwrap();

        let mut exited = false;
        event_loop.dispatch(Some(Duration::ZERO), &mut exited).unwrap();
        assert!(!exited, "still running");

        pidfd_send_signal(&*pidfd, Signal::TERM).unwrap();
        let deadline = Instant::now() + secs(10);
        while !exited && Instant::now() < deadline {
            event_loop
                .dispatch(Some(Duration::from_millis(100)), &mut exited)
                .unwrap();
        }
        assert!(exited, "the pidfd became readable");
        assert_eq!(
            PortalExit::from(child.wait().unwrap()),
            PortalExit::Signal(libc::SIGTERM)
        );
    }

    #[test]
    fn a_closed_portal_connection_pings_the_supervisor() {
        let mut display = Display::<()>::new().unwrap();
        let (ping, ping_source) = make_ping().unwrap();
        let mut event_loop = EventLoop::<bool>::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(ping_source, |(), _, pinged| *pinged = true)
            .unwrap();
        let state = ClientState {
            role: ClientRole::Portal,
            disconnect: Some(ping),
            program: Some(PORTAL_BINARY.into()),
            ..Default::default()
        };
        let (_client, peer) = crate::client::test_client(&display, state);

        let mut pinged = false;
        display.dispatch_clients(&mut ()).unwrap();
        event_loop.dispatch(Some(Duration::ZERO), &mut pinged).unwrap();
        assert!(!pinged, "connected");

        // The portal's end closes (it exited, or passed the socket on and dropped it). Shut down,
        // not only dropped: a child another test forks holds a copy of the socket until it
        // executes its program, and until then a dropped end is still open to the display.
        peer.shutdown(std::net::Shutdown::Both).unwrap();
        drop(peer);
        display.dispatch_clients(&mut ()).unwrap();
        event_loop.dispatch(Some(secs(1)), &mut pinged).unwrap();
        assert!(pinged, "the disconnect pinged");
    }

    // --- The session environment --------------------------------------------------------------

    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn the_exported_environment_hands_on_the_whole_map_then_the_changes() {
        let mut env = ExportedEnv::default();
        env.update([("WAYLAND_DISPLAY", "wayland-1"), ("XDG_CURRENT_DESKTOP", "skarn")]);
        assert!(env.set("DISPLAY", ":0"));
        assert!(!env.set("DISPLAY", ":0"), "unchanged");
        assert_eq!(
            env.take_all(),
            pairs(&[
                ("DISPLAY", ":0"),
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("XDG_CURRENT_DESKTOP", "skarn")
            ])
        );
        assert!(env.take_changes().is_empty(), "everything was just exported");

        // A change, a new variable, an unset one ("" unsets); setting a value back and forth
        // between two exports is no change.
        env.set("DISPLAY", ":1");
        env.set("XCURSOR_THEME", "Adwaita");
        env.set("XDG_CURRENT_DESKTOP", "other");
        env.set("XDG_CURRENT_DESKTOP", "skarn");
        env.set("WAYLAND_DISPLAY", "");
        assert_eq!(
            env.take_changes(),
            pairs(&[("DISPLAY", ":1"), ("WAYLAND_DISPLAY", ""), ("XCURSOR_THEME", "Adwaita")])
        );
        assert!(env.take_changes().is_empty());

        // A map built afresh without a variable keeps its last value (DISPLAY while XWayland
        // restarts), and only its differences are changes.
        env.update([("WAYLAND_DISPLAY", "wayland-1"), ("XDG_CURRENT_DESKTOP", "skarn")]);
        assert_eq!(env.take_changes(), pairs(&[("WAYLAND_DISPLAY", "wayland-1")]));
        assert_eq!(
            env.take_all(),
            pairs(&[
                ("DISPLAY", ":1"),
                ("WAYLAND_DISPLAY", "wayland-1"),
                ("XCURSOR_THEME", "Adwaita"),
                ("XDG_CURRENT_DESKTOP", "skarn")
            ])
        );
    }

    #[test]
    fn env_diff_lists_new_and_changed_variables_in_name_order() {
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect()
        };
        let old = map(&[("A", "1"), ("B", "2"), ("C", "3")]);
        let new = map(&[("A", "1"), ("B", "two"), ("C", "3"), ("D", ""), ("0", "x")]);
        assert_eq!(env_diff(&old, &new), pairs(&[("0", "x"), ("B", "two"), ("D", "")]));
        assert!(env_diff(&new, &new).is_empty());
        assert_eq!(
            env_diff(&BTreeMap::new(), &old),
            pairs(&[("A", "1"), ("B", "2"), ("C", "3")])
        );
    }

    /// What the fallback would have exported, one list of `NAME=value` per run, since the last
    /// call (unit tests run it on a stand-in session). Forgets the other commands run.
    fn exports(supervisor: &mut Supervisor) -> Vec<Vec<String>> {
        supervisor
            .session
            .take_log()
            .into_iter()
            .filter_map(|line| {
                let vars = line.strip_prefix(&FALLBACK_COMMAND.join(" "))?;
                Some(vars.split_whitespace().map(String::from).collect())
            })
            .collect()
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    /// A registration token, for states that hold a timer.
    fn token() -> RegistrationToken {
        let event_loop = EventLoop::<()>::try_new().unwrap();
        event_loop
            .handle()
            .insert_source(Timer::immediate(), |_, _, _| TimeoutAction::Drop)
            .unwrap()
    }

    #[test]
    fn skarn_exports_the_environment_itself_while_the_portal_is_disabled() {
        let mut supervisor = Supervisor::new(&GeneralConfig::default());
        supervisor.update_env([("WAYLAND_DISPLAY", "wayland-1"), ("XDG_CURRENT_DESKTOP", "skarn")]);
        // Idle: recorded for later.
        supervisor.set_env("DISPLAY", ":0");
        assert!(exports(&mut supervisor).is_empty());

        // Disabled: the whole map, then each change.
        supervisor.disable();
        supervisor.set_env("DISPLAY", ":0");
        supervisor.set_env("DISPLAY", "");
        supervisor.set_env("XCURSOR_SIZE", "32");
        assert_eq!(
            exports(&mut supervisor),
            [
                vec!["DISPLAY=:0", "WAYLAND_DISPLAY=wayland-1", "XDG_CURRENT_DESKTOP=skarn"],
                vec!["DISPLAY="],
                vec!["XCURSOR_SIZE=32"],
            ]
        );
    }

    #[test]
    fn skarn_exports_the_environment_itself_after_failures_but_not_after_exit_3() {
        for reason in [
            FailReason::NotInstalled,
            FailReason::NoSessionBus,
            FailReason::TooManyRestarts,
        ] {
            let mut supervisor = Supervisor::new(&GeneralConfig::default());
            supervisor.update_env([("WAYLAND_DISPLAY", "wayland-1")]);
            supervisor.fail(reason);
            supervisor.set_env("DISPLAY", ":1");
            assert_eq!(
                exports(&mut supervisor),
                [vec!["WAYLAND_DISPLAY=wayland-1"], vec!["DISPLAY=:1"]],
                "{reason:?}"
            );
        }

        // The bus name belongs to another session: its environment is left alone.
        let mut supervisor = Supervisor::new(&GeneralConfig::default());
        supervisor.update_env([("WAYLAND_DISPLAY", "wayland-1")]);
        supervisor.fail(FailReason::NameTaken);
        supervisor.set_env("DISPLAY", ":1");
        assert!(exports(&mut supervisor).is_empty());
        // Switching the portal off does not change whose name it is.
        supervisor.disable();
        supervisor.set_env("XCURSOR_SIZE", "32");
        assert!(exports(&mut supervisor).is_empty());
        // Nor does a portal that fails in another way afterwards.
        supervisor.fail(FailReason::TooManyRestarts);
        assert!(exports(&mut supervisor).is_empty());

        // Once a portal of this session was ready it owned the name: switching the portal off
        // then hands the environment back to Skarn.
        supervisor.portal_ready();
        supervisor.disable();
        assert_eq!(
            exports(&mut supervisor),
            [vec!["DISPLAY=:1", "WAYLAND_DISPLAY=wayland-1", "XCURSOR_SIZE=32"]]
        );
        supervisor.set_env("XCURSOR_SIZE", "24");
        assert_eq!(exports(&mut supervisor), [vec!["XCURSOR_SIZE=24"]]);
    }

    #[test]
    fn nothing_is_exported_while_export_environment_is_off() {
        let config = GeneralConfig {
            export_environment: false,
            ..GeneralConfig::default()
        };
        let mut supervisor = Supervisor::new(&config);
        supervisor.update_env([("WAYLAND_DISPLAY", "wayland-1"), ("XDG_CURRENT_DESKTOP", "skarn")]);
        supervisor.disable();
        supervisor.set_env("DISPLAY", ":0");
        supervisor.fail(FailReason::NotInstalled);
        assert!(exports(&mut supervisor).is_empty(), "another session's environment is left alone");

        // Switched on: the whole map at once, then each change.
        supervisor.set_export(true);
        supervisor.set_env("XCURSOR_SIZE", "32");
        assert_eq!(
            exports(&mut supervisor),
            [
                vec!["DISPLAY=:0", "WAYLAND_DISPLAY=wayland-1", "XDG_CURRENT_DESKTOP=skarn"],
                vec!["XCURSOR_SIZE=32"],
            ]
        );
        // Switched off again: later changes stay here.
        supervisor.set_export(false);
        supervisor.set_env("XCURSOR_SIZE", "24");
        assert!(exports(&mut supervisor).is_empty());
    }

    #[test]
    fn changes_wait_for_the_portal_while_it_restarts() {
        let mut supervisor = Supervisor::new(&GeneralConfig::default());
        assert!(!supervisor.exports_env(), "idle");
        supervisor.update_env([("WAYLAND_DISPLAY", "wayland-1")]);
        supervisor.state = ProcState::Backoff { timer: token() };
        assert!(!supervisor.exports_env());
        supervisor.set_env("DISPLAY", ":1");
        assert!(exports(&mut supervisor).is_empty());
        // The restarted portal gets them with the whole map when it binds.
        assert_eq!(
            supervisor.take_env(),
            pairs(&[("DISPLAY", ":1"), ("WAYLAND_DISPLAY", "wayland-1")])
        );
    }

    #[test]
    fn the_fallback_is_dbus_update_activation_environment() {
        let fallback = EnvFallback::default();
        assert_eq!(fallback.command, ["dbus-update-activation-environment", "--systemd"]);
        assert_eq!(
            fallback_command_line(
                &fallback.command,
                &pairs(&[("DISPLAY", ""), ("WAYLAND_DISPLAY", "wayland-1")])
            ),
            [
                "dbus-update-activation-environment",
                "--systemd",
                "DISPLAY=",
                "WAYLAND_DISPLAY=wayland-1"
            ]
        );
        // Unit tests only run it on a stand-in: nothing ran.
        let mut supervisor = Supervisor::new(&GeneralConfig::default());
        supervisor.update_env([("WAYLAND_DISPLAY", "wayland-1")]);
        supervisor.disable();
        assert!(supervisor.fallback.running.is_empty());
        assert_eq!(exports(&mut supervisor), [vec!["WAYLAND_DISPLAY=wayland-1"]]);
    }

    // --- Leaving the shared environment as Skarn found it -------------------------------------

    /// What a Plasma session on another VT left in the service manager.
    const PLASMA: [(&str, &str); 5] = [
        ("DISPLAY", ":0"),
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("XDG_CURRENT_DESKTOP", "KDE"),
        ("XDG_SESSION_DESKTOP", "KDE"),
        ("XDG_SESSION_TYPE", "wayland"),
    ];

    #[test]
    fn skarn_puts_back_the_environment_it_found_when_it_exits() {
        let mut supervisor = Supervisor::new(&GeneralConfig::default());
        let session = supervisor.session.clone();
        session.get().systemd = map(&PLASMA);
        supervisor.update_env([
            ("WAYLAND_DISPLAY", "wayland-1"),
            ("XDG_CURRENT_DESKTOP", "skarn"),
            ("XDG_SESSION_DESKTOP", "skarn"),
            ("XDG_SESSION_TYPE", "wayland"),
        ]);
        // Skarn exports the environment itself, having looked at it first; DISPLAY, known once
        // XWayland is up, is looked at before its own first export.
        supervisor.disable();
        supervisor.set_env("DISPLAY", ":1");
        assert_eq!(
            session.take_log(),
            [
                "systemctl --user show-environment",
                "dbus-update-activation-environment --systemd WAYLAND_DISPLAY=wayland-1 XDG_CURRENT_DESKTOP=skarn \
                 XDG_SESSION_DESKTOP=skarn XDG_SESSION_TYPE=wayland",
                "systemctl --user show-environment",
                "dbus-update-activation-environment --systemd DISPLAY=:1",
            ]
        );
        assert_eq!(session.get().systemd["XDG_CURRENT_DESKTOP"], "skarn");
        // Meanwhile xdg-desktop-portal was started with Skarn's environment. Switching the
        // export off keeps what was exported until the exit.
        session.get().units = BTreeMap::from([("xdg-desktop-portal.service".to_string(), 42)]);
        session.get().environs =
            BTreeMap::from([(42, b"XDG_CURRENT_DESKTOP=skarn\0WAYLAND_DISPLAY=wayland-1\0".to_vec())]);
        supervisor.set_export(false);

        supervisor.restore_environment(true);
        assert_eq!(session.get().systemd, map(&PLASMA));
        assert_eq!(
            session.take_log(),
            [
                "systemctl --user show-environment",
                "dbus-update-activation-environment --systemd DISPLAY=:0 WAYLAND_DISPLAY=wayland-0 \
                 XDG_CURRENT_DESKTOP=KDE XDG_SESSION_DESKTOP=KDE",
                "systemctl --user show --property=Id --property=MainPID xdg-desktop-portal.service \
                 xdg-desktop-portal-gtk.service",
                "systemctl --user --no-block try-restart xdg-desktop-portal.service",
            ]
        );
    }

    #[test]
    fn nothing_is_put_back_when_skarn_exported_nothing_or_the_environment_is_another_sessions() {
        // export_environment = false: never looked at, never touched.
        let mut supervisor = Supervisor::new(&GeneralConfig {
            export_environment: false,
            ..GeneralConfig::default()
        });
        supervisor.update_env([("WAYLAND_DISPLAY", "wayland-1")]);
        supervisor.disable();
        supervisor.set_env("DISPLAY", ":0");
        supervisor.restore_environment(true);
        assert!(supervisor.session.take_log().is_empty());

        // The portal found its name held by another Skarn session's before anything was
        // exported (exit code 3).
        let mut supervisor = Supervisor::new(&GeneralConfig::default());
        supervisor.update_env([("WAYLAND_DISPLAY", "wayland-1")]);
        supervisor.fail(FailReason::NameTaken);
        supervisor.restore_environment(true);
        assert!(supervisor.session.take_log().is_empty());

        // Skarn exported while the portal was off, then the portal was switched on and found the
        // name held by another Skarn session's: the environment is that session's now.
        let mut supervisor = Supervisor::new(&GeneralConfig::default());
        supervisor.update_env([("WAYLAND_DISPLAY", "wayland-1")]);
        supervisor.disable();
        assert_eq!(exports(&mut supervisor).len(), 1);
        supervisor.fail(FailReason::NameTaken);
        supervisor.restore_environment(true);
        assert!(supervisor.session.take_log().is_empty());
        // Once a portal of this session was ready, it is Skarn's again to put back.
        supervisor.portal_ready();
        supervisor.restore_environment(true);
        assert_eq!(
            supervisor.session.take_log()[..2],
            [
                "systemctl --user show-environment",
                "dbus-update-activation-environment --systemd WAYLAND_DISPLAY="
            ]
        );
        assert!(supervisor.session.get().systemd.is_empty());
    }

    /// Another Skarn session on `wayland-1` owns the portal's name and has exported its
    /// environment over Plasma's when this one starts. This session's portal reads the
    /// environment for its first batch, holds it back while the name is taken and exits with
    /// code 3. The other session exits and puts Plasma's back; later this session's portal is
    /// switched off and on and gets the name. Its exit must put back Plasma's environment, not
    /// the dead session's `WAYLAND_DISPLAY=wayland-1`, which the first snapshot read.
    #[test]
    fn a_snapshot_of_another_skarn_sessions_environment_is_never_put_back() {
        let mut supervisor = Supervisor::new(&GeneralConfig::default());
        let session = supervisor.session.clone();
        let other = [("WAYLAND_DISPLAY", "wayland-1"), ("XDG_CURRENT_DESKTOP", "skarn")];
        let mut held = map(&PLASMA);
        held.extend(map(&other));
        session.get().systemd = held.clone();
        supervisor.update_env([("WAYLAND_DISPLAY", "wayland-2"), ("XDG_CURRENT_DESKTOP", "skarn")]);

        // The portal binds its manager (`manager_bound`): the whole map, read before it goes out.
        let vars = supervisor.take_env();
        supervisor.before_export(&vars, supervisor.portal_applies());
        assert_eq!(session.take_log(), ["systemctl --user show-environment"]);
        supervisor.fail(FailReason::NameTaken);
        // Exiting now leaves the environment to the other session.
        supervisor.restore_environment(true);
        assert!(session.take_log().is_empty());
        assert_eq!(session.get().systemd, held);

        // The other session exits and puts Plasma's environment back.
        session.get().systemd = map(&PLASMA);
        // This session's portal starts again, binds, gets the name, applies its batch and is
        // ready.
        let vars = supervisor.take_env();
        supervisor.before_export(&vars, supervisor.portal_applies());
        assert_eq!(
            session.take_log(),
            ["systemctl --user show-environment"],
            "a new snapshot"
        );
        session.get().systemd.extend(map(&[
            ("WAYLAND_DISPLAY", "wayland-2"),
            ("XDG_CURRENT_DESKTOP", "skarn"),
        ]));
        supervisor.portal_ready();
        // A later change goes to the ready portal, which applies it: never forgotten.
        supervisor.before_export(&pairs(&[("DISPLAY", ":2")]), true);
        session.get().systemd.insert("DISPLAY".into(), ":2".into());
        supervisor.fail(FailReason::NameTaken);
        supervisor.portal_ready();

        supervisor.restore_environment(false);
        assert_eq!(session.get().systemd, map(&PLASMA));
    }

    // --- Chromium's extra flags ---------------------------------------------------------------

    /// The session environment of a Skarn on `wayland-1` with XWayland on `:1`, for `general`
    /// and `inherited` as the `CHROME_EXTRA_FLAGS` it inherited ([`Skarn::session_env`]).
    fn session_env_for(general: &GeneralConfig, inherited: Option<&str>) -> Vec<(&'static str, String)> {
        session_env("wayland-1", config::child_env(general, None, inherited, Some(1)), true)
    }

    /// What Skarn's startup does to the session environment with `general` when the portal is
    /// switched off: it applies the config ([`Skarn::apply_config`]), then finds the portal
    /// disabled, builds the map afresh ([`Skarn::refresh_portal_env`]) and exports it itself.
    fn start_without_portal(supervisor: &mut Supervisor, general: &GeneralConfig, inherited: Option<&str>) {
        let env = session_env_for(general, inherited);
        apply_env_config(supervisor, general, &env, inherited, &[]);
        supervisor.update_env(env.iter().map(|(name, value)| (*name, value.as_str())));
        supervisor.disable();
    }

    /// The `CHROME_EXTRA_FLAGS` of `env`.
    fn chromium_flags_in(env: &[(&str, String)]) -> Vec<String> {
        env.iter()
            .filter(|(name, _)| *name == "CHROME_EXTRA_FLAGS")
            .map(|(_, value)| value.clone())
            .collect()
    }

    #[test]
    fn the_session_environment_has_chromiums_flags_unless_switched_off() {
        let on = GeneralConfig::default();
        let off = GeneralConfig {
            chromium_prefer_qt6: false,
            ..GeneralConfig::default()
        };
        assert_eq!(chromium_flags_in(&session_env_for(&on, None)), ["--qt-version=6"]);
        assert_eq!(
            chromium_flags_in(&session_env_for(&on, Some("--foo"))),
            ["--foo --qt-version=6"]
        );
        assert!(chromium_flags_in(&session_env_for(&off, None)).is_empty());
        assert!(chromium_flags_in(&session_env_for(&off, Some("--foo"))).is_empty());
        // Around what every child gets: WAYLAND_DISPLAY, and DISPLAY emptied once XWayland is
        // gone, or left out while it starts.
        let env = session_env("wayland-1", config::child_env(&on, None, None, None), false);
        assert_eq!(env[0], ("WAYLAND_DISPLAY", "wayland-1".to_string()));
        assert_eq!(env[1..env.len() - 1], config::child_env(&on, None, None, None));
        assert_eq!(env.last(), Some(&("DISPLAY", String::new())));
        let env = session_env("wayland-1", config::child_env(&on, None, None, None), true);
        assert!(env.iter().all(|(name, _)| *name != "DISPLAY"));

        // Exported with the rest.
        let mut supervisor = Supervisor::new(&on);
        start_without_portal(&mut supervisor, &on, None);
        let exported = exports(&mut supervisor);
        assert_eq!(exported.len(), 1);
        assert!(exported[0].contains(&"CHROME_EXTRA_FLAGS=--qt-version=6".to_string()));
        assert_eq!(supervisor.session.get().systemd["CHROME_EXTRA_FLAGS"], "--qt-version=6");
        // Not at all when switched off.
        let mut supervisor = Supervisor::new(&off);
        start_without_portal(&mut supervisor, &off, None);
        let exported = exports(&mut supervisor);
        assert_eq!(exported.len(), 1);
        assert!(exported[0]
            .iter()
            .all(|assignment| !assignment.starts_with("CHROME_EXTRA_FLAGS=")));
    }

    #[test]
    fn a_reload_switching_chromiums_flags_off_and_the_export_on_hands_on_no_qt_version() {
        let unexported = GeneralConfig {
            export_environment: false,
            ..GeneralConfig::default()
        };
        let reloaded = GeneralConfig {
            chromium_prefer_qt6: false,
            ..GeneralConfig::default()
        };
        for inherited in [None, Some("--foo")] {
            let mut supervisor = Supervisor::new(&unexported);
            let session = supervisor.session.clone();
            session.get().systemd = map(&PLASMA);
            start_without_portal(&mut supervisor, &unexported, inherited);
            assert!(session.take_log().is_empty(), "nothing exported yet");
            assert_eq!(
                supervisor.env_value("CHROME_EXTRA_FLAGS"),
                config::chromium_flags(inherited, true).as_deref()
            );

            // The whole environment goes out at once, with what Skarn inherited in place of its
            // flags (none: the fallback can only set the variable empty), never with them.
            apply_env_config(
                &mut supervisor,
                &reloaded,
                &session_env_for(&reloaded, inherited),
                inherited,
                &[],
            );
            let log = session.take_log();
            assert!(log.iter().all(|line| !line.contains("--qt-version")), "{log:?}");
            let systemd = session.get().systemd.clone();
            assert_eq!(systemd["CHROME_EXTRA_FLAGS"], inherited.unwrap_or_default(), "{log:?}");
            assert_eq!(systemd["WAYLAND_DISPLAY"], "wayland-1");
            assert_eq!(systemd["DISPLAY"], ":1");
        }
    }

    #[test]
    fn chromium_flags_skarn_exported_are_unset_again_when_it_exits() {
        let on = GeneralConfig::default();
        let off = GeneralConfig {
            chromium_prefer_qt6: false,
            ..GeneralConfig::default()
        };
        let reload = |supervisor: &mut Supervisor, general: &GeneralConfig| {
            apply_env_config(supervisor, general, &session_env_for(general, None), None, &[]);
        };
        let flags = |exports: Vec<Vec<String>>| -> Vec<String> {
            exports
                .into_iter()
                .flatten()
                .filter(|assignment| assignment.starts_with("CHROME_EXTRA_FLAGS="))
                .collect()
        };

        // The service manager has no CHROME_EXTRA_FLAGS: Skarn exports its own, here through the
        // fallback, which can only set a variable empty to unset it.
        let mut supervisor = Supervisor::new(&on);
        let session = supervisor.session.clone();
        session.get().systemd = map(&PLASMA);
        start_without_portal(&mut supervisor, &on, None);
        assert_eq!(flags(exports(&mut supervisor)), ["CHROME_EXTRA_FLAGS=--qt-version=6"]);
        // Switched off and on again by reloads.
        reload(&mut supervisor, &off);
        reload(&mut supervisor, &off);
        reload(&mut supervisor, &on);
        assert_eq!(
            exports(&mut supervisor),
            [vec!["CHROME_EXTRA_FLAGS="], vec!["CHROME_EXTRA_FLAGS=--qt-version=6"]]
        );
        // The exit unsets it, as it was before Skarn.
        supervisor.restore_environment(false);
        assert_eq!(session.get().systemd, map(&PLASMA));

        // A crashed run left its flags behind. The next run exports the same value, which is
        // then the one it found, so its exit leaves the flags there too.
        let mut crashed = map(&PLASMA);
        crashed.insert("CHROME_EXTRA_FLAGS".into(), "--qt-version=6".into());
        let mut supervisor = Supervisor::new(&on);
        supervisor.session.get().systemd = crashed.clone();
        start_without_portal(&mut supervisor, &on, None);
        supervisor.restore_environment(false);
        assert_eq!(supervisor.session.get().systemd, crashed);

        // Switched off from the start, Skarn exports nothing for it and touches nobody's value.
        let mut supervisor = Supervisor::new(&off);
        supervisor.session.get().systemd = crashed.clone();
        start_without_portal(&mut supervisor, &off, None);
        assert!(flags(exports(&mut supervisor)).is_empty());
        supervisor.restore_environment(false);
        assert_eq!(supervisor.session.get().systemd, crashed);
    }

    // --- Config reloads ------------------------------------------------------------------------

    /// What a config reload does to the session environment with `general`, with `inherited` as
    /// the cursor variables Skarn inherited: [`Skarn::apply_config`] applies it (Skarn on
    /// `wayland-1`, XWayland on `:1`), and nothing else a reload runs touches it.
    fn reload_with(supervisor: &mut Supervisor, general: &GeneralConfig, inherited: &[(&'static str, String)]) {
        apply_env_config(supervisor, general, &session_env_for(general, None), None, inherited);
    }

    #[test]
    fn a_reload_hands_on_what_it_changed_once() {
        let plain = GeneralConfig::default();
        let cursor = GeneralConfig {
            cursor_theme: Some("Adwaita".into()),
            cursor_size: Some(32),
            ..GeneralConfig::default()
        };
        let mut supervisor = Supervisor::new(&plain);
        start_without_portal(&mut supervisor, &plain, None);
        assert_eq!(exports(&mut supervisor).len(), 1, "the whole map");

        // With the export on, a new cursor goes out at once, in one batch.
        reload_with(&mut supervisor, &cursor, &[]);
        assert_eq!(
            exports(&mut supervisor),
            [vec!["XCURSOR_SIZE=32", "XCURSOR_THEME=Adwaita"]]
        );
        // The same config again changes nothing.
        reload_with(&mut supervisor, &cursor, &[]);
        assert!(exports(&mut supervisor).is_empty());

        // The cursor and Chromium's flags together: one batch with both.
        let both = GeneralConfig {
            cursor_size: Some(48),
            chromium_prefer_qt6: false,
            ..cursor.clone()
        };
        reload_with(&mut supervisor, &both, &[]);
        assert_eq!(
            exports(&mut supervisor),
            [vec!["CHROME_EXTRA_FLAGS=", "XCURSOR_SIZE=48"]]
        );

        // A cursor no longer configured goes back to what a child gets: the inherited value, or
        // none.
        let inherited = [("XCURSOR_THEME", "breeze".to_string())];
        reload_with(&mut supervisor, &plain, &inherited);
        assert_eq!(
            exports(&mut supervisor),
            [vec![
                "CHROME_EXTRA_FLAGS=--qt-version=6",
                "XCURSOR_SIZE=",
                "XCURSOR_THEME=breeze"
            ]]
        );

        // Switched off, the export takes nothing out; switched on again, the whole map goes out
        // once, with the cursor of the config that switched it on.
        let unexported = GeneralConfig {
            export_environment: false,
            ..cursor.clone()
        };
        reload_with(&mut supervisor, &unexported, &inherited);
        assert!(exports(&mut supervisor).is_empty());
        reload_with(&mut supervisor, &cursor, &inherited);
        let exported = exports(&mut supervisor);
        assert_eq!(exported.len(), 1, "{exported:?}");
        assert!(
            exported[0].contains(&"XCURSOR_THEME=Adwaita".to_string()),
            "{exported:?}"
        );
        assert!(exported[0].contains(&"XCURSOR_SIZE=32".to_string()), "{exported:?}");
        assert!(
            exported[0].contains(&"WAYLAND_DISPLAY=wayland-1".to_string()),
            "{exported:?}"
        );
    }

    #[test]
    fn a_cursor_never_configured_is_left_alone() {
        let plain = GeneralConfig::default();
        let mut supervisor = Supervisor::new(&plain);
        start_without_portal(&mut supervisor, &plain, None);
        exports(&mut supervisor);
        // Only the size is configured: the theme stays whatever the shared environment holds.
        let size = GeneralConfig {
            cursor_size: Some(32),
            ..GeneralConfig::default()
        };
        reload_with(&mut supervisor, &size, &[("XCURSOR_THEME", "breeze".to_string())]);
        assert_eq!(exports(&mut supervisor), [vec!["XCURSOR_SIZE=32"]]);
        assert_eq!(supervisor.env_value("XCURSOR_THEME"), None);
    }

    // --- The startup gate ---------------------------------------------------------------------

    #[test]
    fn startup_commands_pass_the_gate_once() {
        let mut gate = StartupGate::default();
        assert_eq!(gate.arm(vec!["waybar".into()]), None, "held back");
        assert!(!gate.is_open());
        assert_eq!(gate.open(), ["waybar"]);
        assert!(gate.is_open());
        assert!(gate.open().is_empty(), "once per compositor lifetime");

        // Opened before it was armed (the portal failed at once): the commands go straight
        // through.
        let mut gate = StartupGate::default();
        assert!(gate.open().is_empty());
        assert_eq!(gate.arm(vec!["kitty".into()]), Some(vec!["kitty".into()]));
    }

    #[test]
    fn the_supervisor_starts_idle_with_the_configured_switch() {
        let supervisor = Supervisor::new(&GeneralConfig::default());
        assert!(supervisor.enabled, "[general] portal defaults to true");
        assert!(matches!(supervisor.state, ProcState::Idle));
        let disabled = Supervisor::new(&GeneralConfig {
            portal: false,
            ..GeneralConfig::default()
        });
        assert!(!disabled.enabled);
        assert!(matches!(disabled.state, ProcState::Idle), "recorded, not acted on");
    }

    // --- The startup gate's waiters (00 A16) ----------------------------------------------------

    #[test]
    fn the_gate_waits_for_every_registered_waiter_and_ignores_them_once_open() {
        // The portal is a waiter from the start; the panel core registers its names.
        let mut gate = StartupGate::default();
        gate.wait_for(GateWaiter::PanelNames);
        assert_eq!(gate.arm(vec!["waybar".into()]), None, "held back");
        assert!(!gate.ready(GateWaiter::AuthAgent), "not waited for");
        assert!(!gate.ready(GateWaiter::Portal), "the panel's names are still pending");
        assert!(!gate.ready(GateWaiter::Portal), "a second report changes nothing");
        assert_eq!(gate.pending().collect::<Vec<_>>(), [GateWaiter::PanelNames]);
        assert!(gate.ready(GateWaiter::PanelNames), "the last waiter");
        assert!(!gate.is_open(), "Skarn opens it, which runs the commands");
        assert_eq!(gate.open(), ["waybar"]);

        // Once open, waiters are ignored and the commands do not come back.
        gate.wait_for(GateWaiter::AuthAgent);
        assert_eq!(gate.pending().count(), 0);
        assert!(!gate.ready(GateWaiter::AuthAgent));
        assert!(gate.open().is_empty(), "once per compositor lifetime");

        // Every waiter reported before the commands were armed (the portal failed at once, the
        // helper was missing): they go straight through.
        let mut gate = StartupGate::default();
        gate.wait_for(GateWaiter::PanelNames);
        gate.wait_for(GateWaiter::AuthAgent);
        assert!(!gate.ready(GateWaiter::Portal));
        assert!(!gate.ready(GateWaiter::AuthAgent));
        assert!(gate.ready(GateWaiter::PanelNames));
        assert_eq!(gate.arm(vec!["kitty".into()]), Some(vec!["kitty".into()]));
        assert!(gate.is_open());
    }

    /// A compositor without devices (the seat harness), or `None` when the machine has no DRM
    /// node for it, and a file for startup commands to append to.
    fn gate_harness(name: &str) -> Option<(crate::input::seat_tests::Harness, PathBuf)> {
        let harness = crate::input::seat_tests::Harness::new()?;
        let dir = temp_dir(name);
        Some((harness, dir.join("ran")))
    }

    /// A startup command appending `line` to `out`.
    fn append(out: &Path, line: &str) -> String {
        format!("echo {line} >> '{}'", out.display())
    }

    /// What the startup commands wrote to `out`, once `lines` are there or after `within`.
    fn ran(out: &Path, lines: usize, within: Duration) -> Vec<String> {
        let deadline = Instant::now() + within;
        loop {
            let seen: Vec<String> = std::fs::read_to_string(out)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect();
            if seen.len() >= lines || Instant::now() >= deadline {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_disabled_portal_and_a_failed_helper_count_as_reported_and_the_commands_run_once() {
        let Some((mut harness, out)) = gate_harness("gate-reported") else {
            return;
        };
        let state = &mut harness.state;
        state.portal.gate.wait_for(GateWaiter::PanelNames);
        // `[general] portal = false`: the portal reports at once, before the gate is armed.
        state.portal.supervisor.enabled = false;
        state.start_portal();
        assert!(matches!(state.portal.supervisor.state, ProcState::Disabled));
        state.arm_startup_gate(vec![append(&out, "startup")]);
        assert!(!state.portal.gate.is_open(), "the panel's names are pending");

        // The panel helper failed (or was missing): the last waiter reported.
        state.startup_gate_ready(GateWaiter::PanelNames);
        assert!(state.portal.gate.is_open());
        assert_eq!(ran(&out, 1, secs(10)), ["startup"]);

        // Reports after the gate opened change nothing, and the 2 s timer is gone.
        state.startup_gate_ready(GateWaiter::PanelNames);
        state.startup_gate_ready(GateWaiter::Portal);
        state.release_startup_gate("again");
        harness
            .event_loop
            .dispatch(
                Some(STARTUP_GATE_TIMEOUT + Duration::from_millis(300)),
                &mut harness.state,
            )
            .unwrap();
        assert_eq!(
            ran(&out, 2, Duration::from_millis(500)),
            ["startup"],
            "once per compositor lifetime"
        );
        let _ = std::fs::remove_dir_all(out.parent().unwrap());
    }

    #[test]
    fn the_gate_opens_after_2_s_whatever_is_still_pending() {
        let Some((mut harness, out)) = gate_harness("gate-timeout") else {
            return;
        };
        let state = &mut harness.state;
        state.portal.gate.wait_for(GateWaiter::PanelNames);
        state.portal.gate.wait_for(GateWaiter::AuthAgent);
        // The portal is ready; the panel's helpers never report.
        state.startup_gate_ready(GateWaiter::Portal);
        let armed = Instant::now();
        state.arm_startup_gate(vec![append(&out, "startup")]);
        assert!(!state.portal.gate.is_open());

        let deadline = armed + secs(10);
        while !harness.state.portal.gate.is_open() && Instant::now() < deadline {
            harness
                .event_loop
                .dispatch(Some(Duration::from_millis(100)), &mut harness.state)
                .unwrap();
        }
        assert!(harness.state.portal.gate.is_open(), "the timer opened it");
        assert!(armed.elapsed() >= STARTUP_GATE_TIMEOUT, "not before 2 s");
        assert_eq!(ran(&out, 1, secs(10)), ["startup"]);

        // A waiter reporting late runs nothing more.
        harness.state.startup_gate_ready(GateWaiter::PanelNames);
        harness.state.startup_gate_ready(GateWaiter::AuthAgent);
        assert_eq!(ran(&out, 2, Duration::from_millis(500)), ["startup"]);
        let _ = std::fs::remove_dir_all(out.parent().unwrap());
    }
}
