//! The environment every graphical session of the user shares, and leaving it as Skarn found it.
//!
//! Skarn exports its session environment to the D-Bus activation environment and to the systemd
//! user manager (see [`super::supervisor`]): through the portal, or with
//! `dbus-update-activation-environment` while the portal cannot. Both belong to the user rather
//! than to one session, and outlive Skarn. A Plasma session on another VT that starts
//! xdg-desktop-portal after Skarn has exited starts it with `XDG_CURRENT_DESKTOP=skarn` and
//! Skarn's dead `WAYLAND_DISPLAY`: the frontend then looks for its backends by Skarn's name, finds
//! no ScreenCast, and OBS in Plasma has no PipeWire source. So before Skarn first exports a
//! variable it records what the systemd user manager holds for it ([`SharedEnv`]), and when it
//! exits it puts that back ([`restore`]):
//!
//! * a variable that still holds a value Skarn exported gets its old value back, or is unset if
//!   it had none. One that another session changed since is left alone, and so is one whose old
//!   value could not be read. Ownership goes by value, so a session that exported the same value
//!   as Skarn meanwhile (`XDG_SESSION_TYPE=wayland`) cannot be told from Skarn;
//! * the D-Bus activation environment gets the same values. It cannot unset a variable, so one
//!   that had no value gets an empty one, as the portal does for an unset variable. With
//!   dbus-broker, which starts every service through systemd and keeps no environment of its own,
//!   that leaves the variable unset where it matters; dbus-daemon keeps `NAME=` for the services
//!   it starts itself;
//! * then an xdg-desktop-portal or xdg-desktop-portal-gtk that still runs with Skarn's
//!   environment (its `/proc/<pid>/environ` holds Skarn's `WAYLAND_DISPLAY`, or an
//!   `XDG_CURRENT_DESKTOP` listing `skarn`) is restarted by systemd (`try-restart`), so that it
//!   serves the next application with the restored environment. No other unit is touched, and
//!   `SKARN_PORTAL_NO_XDP_RESTART=1` turns this off as it does the portal's own restart.
//!
//! Nothing is put back when Skarn never exported anything (`[general] export_environment =
//! false`), nor after the portal found its bus name held by another Skarn session's (exit code 3):
//! the shared environment is that session's then. What Skarn read for the batch that portal held
//! back is that session's export too, so the supervisor forgets it ([`SharedEnv::forget`]), and
//! a later export (once a portal of this session owns the name) reads the environment afresh.
//!
//! Skarn has no D-Bus library, so it runs `systemctl --user` and
//! `dbus-update-activation-environment` ([`SessionTools`]), each with a timeout. The snapshot
//! holds up the main loop for as long as `systemctl` takes (milliseconds), and the restore gives
//! up after [`EXIT_BUDGET`] rather than hold up the exit.
//!
//! Only a graceful exit (the exit binding, SIGTERM, SIGINT, SIGHUP) restores anything; SIGHUP
//! because logind sends it right after SIGTERM when it stops the session. After a crash or a
//! SIGKILL the environment stays Skarn's until a session exports its own again; by hand that is
//! `dbus-update-activation-environment --systemd WAYLAND_DISPLAY=… XDG_CURRENT_DESKTOP=…` and
//! `systemctl --user restart xdg-desktop-portal`.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    os::{fd::OwnedFd, unix::process::CommandExt},
    process::{Child, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec},
    io::Errno,
};
use tracing::{debug, info, warn};

use super::supervisor::FALLBACK_COMMAND;
use crate::config;

/// The units restarted when they still run with Skarn's environment: the frontend, and the
/// backend `skarn-portals.conf` sends everything else to. Never any other.
pub const FRONTEND_UNITS: [&str; 2] = ["xdg-desktop-portal.service", "xdg-desktop-portal-gtk.service"];

/// The portal's switch that turns the restart of stale services off. Skarn honours it at exit
/// too, with the portal's reading: set and none of empty, `0`, `false` and `no`.
pub const NO_RESTART_ENV: &str = "SKARN_PORTAL_NO_XDP_RESTART";

/// How long reading the service manager's environment before an export may take. It holds up
/// the main loop, and `systemctl` answers within milliseconds.
const SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(250);

/// How long the whole restore may take at exit.
pub const EXIT_BUDGET: Duration = Duration::from_millis(500);

/// How long one command of the restore may take, so that one that does not answer leaves time
/// for the rest.
const STEP_TIMEOUT: Duration = Duration::from_millis(250);

/// How long after unsetting variables the restore looks whether the bus's own forward of the
/// D-Bus update set them empty again (as the portal's `unset_again` does): dbus-broker's
/// launcher forwards within a few milliseconds.
const UNSET_RECHECK: Duration = Duration::from_millis(100);

/// Whether `value` of [`NO_RESTART_ENV`] turns the restart off.
pub fn no_restart(value: Option<&str>) -> bool {
    value.is_some_and(|value| !matches!(value.trim(), "" | "0" | "false" | "no"))
}

// ---------------------------------------------------------------------------------------------
// The tools
// ---------------------------------------------------------------------------------------------

/// What Skarn needs of the user's service manager and bus, which it reaches through their
/// command-line tools. Unit tests put a stand-in in its place: a test must never touch the
/// environment or the services of the session it runs in.
pub trait SessionTools: fmt::Debug {
    /// Starts `argv` detached like every child (an export of the fallback): the process to
    /// reap, `None` when there is none.
    fn spawn(&mut self, argv: &[String]) -> io::Result<Option<Child>>;

    /// Runs `argv` and waits for it for at most `timeout`: its standard output when it exited
    /// successfully, else what went wrong.
    fn run(&mut self, argv: &[String], timeout: Duration) -> Result<String, String>;

    /// The environment process `pid` was started with, as `/proc/<pid>/environ` holds it.
    fn environ(&mut self, pid: u32) -> io::Result<Vec<u8>>;

    /// Waits for `duration`.
    fn sleep(&mut self, duration: Duration);
}

/// The system's tools, run as child processes.
#[derive(Debug, Default)]
pub struct SystemTools;

impl SessionTools for SystemTools {
    fn spawn(&mut self, argv: &[String]) -> io::Result<Option<Child>> {
        config::spawn_command(&config::Command::Argv(argv.to_vec()), []).map(Some)
    }

    fn run(&mut self, argv: &[String], timeout: Duration) -> Result<String, String> {
        run_bounded(argv, timeout)
    }

    fn environ(&mut self, pid: u32) -> io::Result<Vec<u8>> {
        std::fs::read(format!("/proc/{pid}/environ"))
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Why a command did not finish.
enum WaitError {
    TimedOut,
    Failed(String),
}

/// Runs `argv` with its output in pipes and waits for it for at most `timeout`, killing it
/// then. Its standard output when it exited with 0, else what went wrong: its status and
/// standard error, or the timeout.
///
/// A killed tool is reaped at once: one waiting for an unanswering bus sleeps interruptibly, so
/// SIGKILL ends it without delay, and no zombie is left behind.
fn run_bounded(argv: &[String], timeout: Duration) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let Some((program, args)) = argv.split_first() else {
        return Err("empty command".into());
    };
    let mut child = std::process::Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|err| format!("cannot run {program}: {err}"))?;
    match wait_with_output(&mut child, deadline) {
        Ok((status, stdout, _)) if status.success() => Ok(stdout),
        Ok((status, _, stderr)) => match stderr.trim() {
            "" => Err(format!("{program}: {status}")),
            stderr => Err(format!("{program}: {status}: {stderr}")),
        },
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            match err {
                WaitError::TimedOut => Err(format!("{program}: no answer within {} ms", timeout.as_millis())),
                WaitError::Failed(err) => Err(format!("{program}: {err}")),
            }
        }
    }
}

/// Reads `child`'s standard output and error until both close, then waits for it to exit, all
/// before `deadline`.
fn wait_with_output(child: &mut Child, deadline: Instant) -> Result<(ExitStatus, String, String), WaitError> {
    let failed = |what: &str, err: &dyn fmt::Display| WaitError::Failed(format!("{what}: {err}"));
    let mut pipes = [
        child.stdout.take().map(OwnedFd::from),
        child.stderr.take().map(OwnedFd::from),
    ];
    for pipe in pipes.iter().flatten() {
        rustix::io::ioctl_fionbio(pipe, true).map_err(|err| failed("cannot read its output", &err))?;
    }
    let mut output = [Vec::new(), Vec::new()];
    while pipes.iter().any(Option::is_some) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(WaitError::TimedOut);
        }
        let timeout = Timespec::try_from(left).map_err(|err| failed("cannot wait for its output", &err))?;
        let mut fds: Vec<PollFd<'_>> = pipes
            .iter()
            .flatten()
            .map(|pipe| PollFd::new(pipe, PollFlags::IN))
            .collect();
        match rustix::event::poll(&mut fds, Some(&timeout)) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(err) => return Err(failed("cannot wait for its output", &err)),
        }
        drop(fds);
        for (pipe, output) in pipes.iter_mut().zip(&mut output) {
            let closed = match pipe {
                Some(fd) => drain(fd, output).map_err(|err| failed("cannot read its output", &err))?,
                None => false,
            };
            if closed {
                *pipe = None;
            }
        }
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
            Ok(None) => return Err(WaitError::TimedOut),
            Err(err) => return Err(failed("cannot wait for it", &err)),
        }
    };
    let [stdout, stderr] = output.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
    Ok((status, stdout, stderr))
}

/// Reads what the non-blocking `pipe` holds into `output`; whether it closed.
fn drain(pipe: &OwnedFd, output: &mut Vec<u8>) -> Result<bool, Errno> {
    let mut buffer = [0u8; 4096];
    loop {
        match rustix::io::read(pipe, &mut buffer[..]) {
            Ok(0) => return Ok(true),
            Ok(read) => output.extend_from_slice(&buffer[..read]),
            Err(Errno::AGAIN) => return Ok(false),
            Err(Errno::INTR) => {}
            Err(err) => return Err(err),
        }
    }
}

/// `systemctl --user` with `args`.
fn systemctl<'a>(args: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    ["systemctl", "--user"]
        .into_iter()
        .chain(args)
        .map(String::from)
        .collect()
}

/// Reads the service manager's environment ([`parse_environment`]).
fn read_environment(
    tools: &mut dyn SessionTools,
    timeout: Duration,
) -> Result<BTreeMap<String, Option<String>>, String> {
    tools
        .run(&systemctl(["show-environment"]), timeout)
        .map(|output| parse_environment(&output))
}

// ---------------------------------------------------------------------------------------------
// systemctl's output
// ---------------------------------------------------------------------------------------------

/// The service manager's environment as `systemctl --user show-environment` prints it: one
/// `NAME=value` per line, a value with whitespace or characters special to the shell quoted as
/// `$'…'`. A value that cannot be decoded is `None`: it is set, but to nothing Skarn could have
/// exported or could put back.
pub fn parse_environment(output: &str) -> BTreeMap<String, Option<String>> {
    output
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once('=')?;
            (!name.is_empty()).then(|| (name.to_owned(), unquote(value)))
        })
        .collect()
}

/// Undoes `systemctl show-environment`'s quoting: `$'…'` with the escapes of the shell's ANSI-C
/// quoting (systemd writes `\\`, `\'`, the C letters and octal bytes); anything else is the value
/// itself. `None` when the quoting is broken or the value is not UTF-8.
fn unquote(value: &str) -> Option<String> {
    let Some(quoted) = value.strip_prefix("$'") else {
        return Some(value.to_owned());
    };
    let input = quoted.strip_suffix('\'')?.as_bytes();
    let mut bytes = Vec::with_capacity(input.len());
    let mut i = 0;
    // The value of the up to `max` digits in `radix` at `input[i..]`, and how many there were.
    let digits = |i: usize, radix: u32, max: usize| {
        let count = input[i..]
            .iter()
            .take(max)
            .take_while(|byte| char::from(**byte).is_digit(radix))
            .count();
        let value = input[i..i + count].iter().fold(0u32, |value, byte| {
            value * radix + char::from(*byte).to_digit(radix).unwrap_or(0)
        });
        (value, count)
    };
    while i < input.len() {
        let byte = input[i];
        i += 1;
        match byte {
            // Only an escaped quote may appear inside the quotes.
            b'\'' => return None,
            b'\\' if i < input.len() => {
                let escape = input[i];
                i += 1;
                match escape {
                    b'a' => bytes.push(0x07),
                    b'b' => bytes.push(0x08),
                    b'e' | b'E' => bytes.push(0x1b),
                    b'f' => bytes.push(0x0c),
                    b'n' => bytes.push(b'\n'),
                    b'r' => bytes.push(b'\r'),
                    b't' => bytes.push(b'\t'),
                    b'v' => bytes.push(0x0b),
                    b'\\' | b'\'' | b'"' | b'?' => bytes.push(escape),
                    b'0'..=b'7' => {
                        let (value, count) = digits(i - 1, 8, 3);
                        i += count - 1;
                        // Like the shell, the ninth bit of `\777` is lost.
                        bytes.push(value as u8);
                    }
                    b'x' | b'u' | b'U' => {
                        let max = match escape {
                            b'x' => 2,
                            b'u' => 4,
                            _ => 8,
                        };
                        let (value, count) = digits(i, 16, max);
                        if count == 0 {
                            bytes.extend_from_slice(&[b'\\', escape]);
                            continue;
                        }
                        i += count;
                        if escape == b'x' {
                            bytes.push(value as u8);
                        } else {
                            let mut utf8 = [0u8; 4];
                            bytes.extend_from_slice(char::from_u32(value)?.encode_utf8(&mut utf8).as_bytes());
                        }
                    }
                    b'c' if i < input.len() => {
                        bytes.push(input[i] & 0x1f);
                        i += 1;
                    }
                    // Not an escape: the backslash stays.
                    other => bytes.extend_from_slice(&[b'\\', other]),
                }
            }
            byte => bytes.push(byte),
        }
    }
    String::from_utf8(bytes).ok()
}

/// The main process of each unit in the output of `systemctl show --property=Id
/// --property=MainPID <units>`: one block of `NAME=value` lines per unit, the blocks separated
/// by empty lines. A unit that does not run has 0.
fn main_pids(output: &str) -> Vec<(String, u32)> {
    let mut units = Vec::new();
    let (mut id, mut pid) = (None, None);
    for line in output.lines().chain([""]) {
        if line.is_empty() {
            if let (Some(id), Some(pid)) = (id.take(), pid.take()) {
                units.push((id, pid));
            }
        } else if let Some(value) = line.strip_prefix("Id=") {
            id = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("MainPID=") {
            pid = value.trim().parse().ok();
        }
    }
    units
}

/// Whether a process whose `/proc/<pid>/environ` is `environ` (`NAME=value` entries, each ended
/// by a NUL) was started for Skarn: its `WAYLAND_DISPLAY` is one of `displays`, the ones Skarn
/// exported, or its `XDG_CURRENT_DESKTOP` lists `skarn` in any case. Of two entries with one
/// name the first counts, as for `getenv`.
fn started_for_skarn(environ: &[u8], displays: &BTreeSet<&str>) -> bool {
    let get = |name: &[u8]| {
        environ
            .split(|byte| *byte == 0)
            .find_map(|entry| entry.strip_prefix(name)?.strip_prefix(b"="))
    };
    let display = get(b"WAYLAND_DISPLAY")
        .is_some_and(|display| !display.is_empty() && displays.iter().any(|ours| ours.as_bytes() == display));
    let desktop = get(b"XDG_CURRENT_DESKTOP").is_some_and(|desktop| {
        desktop
            .split(|byte| *byte == b':')
            .any(|entry| entry.eq_ignore_ascii_case(config::DESKTOP_NAME.as_bytes()))
    });
    display || desktop
}

// ---------------------------------------------------------------------------------------------
// What Skarn found and what it exported
// ---------------------------------------------------------------------------------------------

/// What a variable held before Skarn first exported it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Found {
    /// This value (possibly empty).
    Set(String),
    /// Nothing.
    Unset,
    /// It could not be read: the variable is never put back.
    Unknown,
}

/// A variable Skarn exported.
#[derive(Debug)]
struct Record {
    found: Found,
    /// Every value Skarn exported for it; `""` when Skarn unset it.
    ours: BTreeSet<String>,
}

/// The variables Skarn exported to the environment every session of the user shares: what
/// each held before, and what Skarn put there.
#[derive(Debug, Default)]
pub struct SharedEnv {
    vars: BTreeMap<String, Record>,
}

/// What the restore does, given the service manager's environment at exit.
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    /// Variables set back to the value they had.
    set: Vec<(String, String)>,
    /// Variables unset, which had no value.
    unset: Vec<String>,
    /// Variables holding a value Skarn did not export: another session changed them since (or
    /// Skarn's export never landed, its portal gone before it applied the batch).
    changed: Vec<String>,
    /// Variables still Skarn's whose old value is unknown.
    unknown: Vec<String>,
}

impl SharedEnv {
    /// Whether Skarn exported nothing (so far).
    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }

    /// Called with every batch right before it is exported, by the portal or by the fallback:
    /// records what the service manager holds for the variables Skarn has not exported before
    /// (one `systemctl` run, only when there are any), and the values as Skarn's. A variable
    /// first exported later (`DISPLAY` once XWayland is up, a cursor variable the config sets)
    /// gets its snapshot then. Returns the variables it took a snapshot of.
    pub fn before_export(&mut self, tools: &mut dyn SessionTools, vars: &[(String, String)]) -> Vec<String> {
        let new: BTreeSet<&str> = vars
            .iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| !self.vars.contains_key(*name))
            .collect();
        let snapshot: Vec<String> = new.iter().map(|name| name.to_string()).collect();
        if !new.is_empty() {
            let names = new.iter().copied().collect::<Vec<_>>().join(" ");
            let now = read_environment(tools, SNAPSHOT_TIMEOUT);
            match &now {
                Ok(_) => debug!(variables = names, "recorded the session environment before exporting"),
                Err(err) => warn!(
                    "cannot read the systemd user manager's environment ({err}): {names} will not be put back when \
                     skarn exits"
                ),
            }
            for name in new {
                let found = match &now {
                    Ok(env) => match env.get(name) {
                        None => Found::Unset,
                        Some(Some(value)) => Found::Set(value.clone()),
                        Some(None) => Found::Unknown,
                    },
                    Err(_) => Found::Unknown,
                };
                let record = Record {
                    found,
                    ours: BTreeSet::new(),
                };
                self.vars.insert(name.to_owned(), record);
            }
        }
        for (name, value) in vars {
            if let Some(record) = self.vars.get_mut(name) {
                record.ours.insert(value.clone());
            }
        }
        snapshot
    }

    /// Forgets what Skarn recorded for `names`, as if it had never exported them: their snapshot
    /// holds another Skarn session's values (see [`super::supervisor::Supervisor`]'s `withheld`),
    /// which the exit must not put back. An export after this takes a new snapshot.
    pub fn forget<'a>(&mut self, names: impl IntoIterator<Item = &'a String>) {
        for name in names {
            self.vars.remove(name);
        }
    }

    /// What to put back, with the service manager's environment `now`: the variables that
    /// still hold a value of Skarn's and not the one they had.
    fn plan(&self, now: &BTreeMap<String, Option<String>>) -> Plan {
        let mut plan = Plan::default();
        for (name, record) in &self.vars {
            let current = now.get(name);
            let as_found = match (&record.found, current) {
                (Found::Set(value), Some(Some(current))) => value == current,
                (Found::Unset, None) => true,
                _ => false,
            };
            if as_found {
                continue;
            }
            let ours = match current {
                None => record.ours.contains(""),
                Some(Some(value)) => record.ours.contains(value),
                Some(None) => false,
            };
            if !ours {
                plan.changed.push(name.clone());
                continue;
            }
            match &record.found {
                Found::Set(value) => plan.set.push((name.clone(), value.clone())),
                Found::Unset => plan.unset.push(name.clone()),
                Found::Unknown => plan.unknown.push(name.clone()),
            }
        }
        plan
    }

    /// The `WAYLAND_DISPLAY`s Skarn exported.
    fn displays(&self) -> BTreeSet<&str> {
        self.vars
            .get("WAYLAND_DISPLAY")
            .into_iter()
            .flat_map(|record| &record.ours)
            .map(String::as_str)
            .filter(|display| !display.is_empty())
            .collect()
    }
}

// ---------------------------------------------------------------------------------------------
// The restore
// ---------------------------------------------------------------------------------------------

/// The time the restore has left: each command gets [`STEP_TIMEOUT`] of it at most, and none
/// starts once it is used up.
struct Budget {
    deadline: Instant,
}

impl Budget {
    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn run(&self, tools: &mut dyn SessionTools, argv: &[String]) -> Result<String, String> {
        let left = self.left();
        if left.is_zero() {
            return Err("no time left before the exit".into());
        }
        tools.run(argv, left.min(STEP_TIMEOUT))
    }
}

/// Leaves the shared environment as Skarn found it (see the [module documentation](self)), by
/// `deadline`: puts back what `shared` recorded for the variables that still hold Skarn's values,
/// then, when `restart_frontend`, has systemd restart the frontend and xdg-desktop-portal-gtk if
/// they still run with Skarn's environment. Called at exit, once the portal was told to stop and
/// the fallback's exports have finished, and only when Skarn exported the environment itself.
/// Everything that fails is logged; nothing waits beyond `deadline`.
pub fn restore(shared: &SharedEnv, tools: &mut dyn SessionTools, deadline: Instant, restart_frontend: bool) {
    let budget = Budget { deadline };
    let now = match budget.run(tools, &systemctl(["show-environment"])) {
        Ok(output) => parse_environment(&output),
        Err(err) => {
            warn!(
                "cannot read the systemd user manager's environment ({err}): leaving the session environment as \
                 skarn exported it"
            );
            return;
        }
    };
    let plan = shared.plan(&now);
    if !plan.changed.is_empty() {
        info!(
            "leaving {} in the session environment as they are: they no longer hold what skarn exported",
            plan.changed.join(" ")
        );
    }
    if !plan.unknown.is_empty() {
        warn!(
            "not putting back {} in the session environment: what they held before skarn is unknown",
            plan.unknown.join(" ")
        );
    }
    put_back(&plan, tools, &budget);
    if restart_frontend {
        restart_frontends(shared, tools, &budget);
    } else {
        info!("{NO_RESTART_ENV}: not restarting xdg-desktop-portal");
    }
}

/// Sets and unsets the variables of `plan`, in the D-Bus activation environment and in the
/// service manager.
fn put_back(plan: &Plan, tools: &mut dyn SessionTools, budget: &Budget) {
    if plan.set.is_empty() && plan.unset.is_empty() {
        debug!("the session environment holds nothing of skarn's to put back");
        return;
    }
    let assignments: Vec<String> = plan.set.iter().map(|(name, value)| format!("{name}={value}")).collect();
    // The D-Bus activation environment gets every value, the unset ones empty: it cannot unset.
    // `--systemd` sets the same in the service manager.
    let argv: Vec<String> = FALLBACK_COMMAND
        .iter()
        .map(|arg| arg.to_string())
        .chain(assignments.iter().cloned())
        .chain(plan.unset.iter().map(|name| format!("{name}=")))
        .collect();
    let mut restored = true;
    if let Err(err) = budget.run(tools, &argv) {
        warn!("cannot put back the D-Bus activation environment ({err})");
        restored = false;
        // The service manager's is the one the frontend is restarted with: set it directly.
        if !assignments.is_empty() {
            let argv = systemctl(
                ["set-environment"]
                    .into_iter()
                    .chain(assignments.iter().map(String::as_str)),
            );
            if let Err(err) = budget.run(tools, &argv) {
                warn!("cannot put back the systemd user manager's environment ({err})");
            }
        }
    }
    if !plan.unset.is_empty() && !unset(tools, budget, &plan.unset) {
        restored = false;
    }
    let described: Vec<String> = assignments
        .into_iter()
        .chain(plan.unset.iter().map(|name| format!("{name} (unset)")))
        .collect();
    if restored {
        info!("put back the session environment skarn found: {}", described.join(" "));
    } else {
        warn!(
            "put back only part of the session environment skarn found: {}",
            described.join(" ")
        );
    }
}

/// Unsets `names` in the service manager, and once more if they came back empty (`NAME=`):
/// dbus-broker answers the D-Bus update at once and forwards it to systemd afterwards, with the
/// empty values set, and that forward can land after the unset (see the portal's
/// `unset_again`). Only exact `NAME=` entries are unset again; a value set meanwhile stays.
/// Whether the first unset went through.
fn unset(tools: &mut dyn SessionTools, budget: &Budget, names: &[String]) -> bool {
    let argv = systemctl(
        ["unset-environment"]
            .into_iter()
            .chain(names.iter().map(String::as_str)),
    );
    if let Err(err) = budget.run(tools, &argv) {
        warn!("cannot unset {} in the systemd user manager ({err})", names.join(" "));
        return false;
    }
    tools.sleep(UNSET_RECHECK.min(budget.left()));
    let now = match budget.run(tools, &systemctl(["show-environment"])) {
        Ok(output) => parse_environment(&output),
        Err(err) => {
            // The unset went through; only its recheck did not.
            debug!("cannot look at the systemd user manager's environment again: {err}");
            return true;
        }
    };
    let empty: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| now.get(*name).is_some_and(|value| value.as_deref() == Some("")))
        .collect();
    if !empty.is_empty() {
        info!(
            "the bus set {} empty in systemd after they were unset; unsetting them again",
            empty.join(" ")
        );
        if let Err(err) = budget.run(tools, &systemctl(["unset-environment"].into_iter().chain(empty))) {
            warn!("cannot unset variables in the systemd user manager: {err}");
        }
    }
    true
}

/// Has systemd restart the units of [`FRONTEND_UNITS`] whose main process still runs with
/// Skarn's environment, without waiting for the restart (`--no-block`): the restored
/// environment is in place, and they start with it once Skarn is gone.
fn restart_frontends(shared: &SharedEnv, tools: &mut dyn SessionTools, budget: &Budget) {
    let argv = systemctl(
        ["show", "--property=Id", "--property=MainPID"]
            .into_iter()
            .chain(FRONTEND_UNITS),
    );
    let output = match budget.run(tools, &argv) {
        Ok(output) => output,
        Err(err) => {
            warn!("cannot find xdg-desktop-portal's process ({err}); restart it by hand if it was started for skarn");
            return;
        }
    };
    let displays = shared.displays();
    let mut stale = Vec::new();
    for (unit, pid) in main_pids(&output) {
        let Some(unit) = FRONTEND_UNITS.into_iter().find(|known| *known == unit) else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        match tools.environ(pid) {
            Ok(environ) if started_for_skarn(&environ, &displays) => stale.push(unit),
            Ok(_) => debug!(pid, "{unit} was not started for skarn"),
            Err(err) => debug!(pid, "cannot read the environment of {unit}: {err}"),
        }
    }
    if stale.is_empty() {
        return;
    }
    let argv = systemctl(["--no-block", "try-restart"].into_iter().chain(stale.iter().copied()));
    match budget.run(tools, &argv) {
        Ok(_) => info!(
            "restarting {}, started for skarn, with the restored environment",
            stale.join(" and ")
        ),
        Err(err) => warn!("cannot restart {} ({err}): restart it by hand", stale.join(" and ")),
    }
}

// ---------------------------------------------------------------------------------------------
// The stand-in for unit tests
// ---------------------------------------------------------------------------------------------

/// A stand-in for the session's tools in unit tests: a systemd user manager and a D-Bus
/// activation environment in memory, units with their main processes' environments, and a log
/// of every command. Clones share one session, so a test keeps a handle on the one it hands
/// out.
#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub struct FakeSession(std::rc::Rc<std::cell::RefCell<Session>>);

/// What a [`FakeSession`] holds.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct Session {
    /// The service manager's environment.
    pub systemd: BTreeMap<String, String>,
    /// The D-Bus activation environment.
    pub dbus: BTreeMap<String, String>,
    /// The main process of each unit that runs.
    pub units: BTreeMap<String, u32>,
    /// `/proc/<pid>/environ`, by pid.
    pub environs: BTreeMap<u32, Vec<u8>>,
    /// Commands containing one of these do not answer: they time out.
    pub hang: Vec<&'static str>,
    /// Behave like dbus-broker: the bus forwards an update to systemd only after the next
    /// unset.
    pub late_forward: bool,
    /// The update the bus has yet to forward.
    forward: Vec<(String, String)>,
    /// Every command run or spawned, in order, its words joined by spaces.
    pub log: Vec<String>,
    /// How long the restore slept.
    pub slept: Duration,
}

#[cfg(test)]
impl FakeSession {
    /// A session whose service manager holds `vars`.
    pub fn with_systemd(vars: &[(&str, &str)]) -> Self {
        let session = FakeSession::default();
        session.0.borrow_mut().systemd = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        session
    }

    /// The session.
    pub fn get(&self) -> std::cell::RefMut<'_, Session> {
        self.0.borrow_mut()
    }

    /// The commands run since the last call.
    pub fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.0.borrow_mut().log)
    }

    /// Sets `NAME=value` assignments in `env`.
    fn assign(env: &mut BTreeMap<String, String>, assignments: &[String]) {
        for assignment in assignments {
            if let Some((name, value)) = assignment.split_once('=') {
                env.insert(name.to_owned(), value.to_owned());
            }
        }
    }

    /// `value` as `systemctl show-environment` prints it.
    fn quoted(value: &str) -> String {
        if value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:,+@%=".contains(c))
        {
            return value.to_owned();
        }
        let mut quoted = String::from("$'");
        for c in value.chars() {
            match c {
                '\'' => quoted.push_str("\\'"),
                '\\' => quoted.push_str("\\\\"),
                '\n' => quoted.push_str("\\n"),
                c => quoted.push(c),
            }
        }
        quoted.push('\'');
        quoted
    }
}

#[cfg(test)]
impl SessionTools for FakeSession {
    fn spawn(&mut self, argv: &[String]) -> io::Result<Option<Child>> {
        self.run(argv, STEP_TIMEOUT).map_err(io::Error::other)?;
        Ok(None)
    }

    fn run(&mut self, argv: &[String], timeout: Duration) -> Result<String, String> {
        let mut session = self.0.borrow_mut();
        let line = argv.join(" ");
        session.log.push(line.clone());
        if session.hang.iter().any(|hang| line.contains(hang)) {
            return Err(format!("no answer within {} ms", timeout.as_millis()));
        }
        let words: Vec<&str> = argv.iter().map(String::as_str).collect();
        match words.as_slice() {
            ["systemctl", "--user", "show-environment"] => Ok(session
                .systemd
                .iter()
                .map(|(name, value)| format!("{name}={}\n", Self::quoted(value)))
                .collect()),
            ["systemctl", "--user", "set-environment", ..] => {
                Self::assign(&mut session.systemd, &argv[3..]);
                Ok(String::new())
            }
            ["systemctl", "--user", "unset-environment", names @ ..] => {
                for name in names {
                    session.systemd.remove(*name);
                }
                let forward = std::mem::take(&mut session.forward);
                for (name, value) in forward {
                    session.systemd.insert(name, value);
                }
                Ok(String::new())
            }
            ["systemctl", "--user", "show", "--property=Id", "--property=MainPID", units @ ..] => Ok(units
                .iter()
                .map(|unit| {
                    let pid = session.units.get(*unit).copied().unwrap_or(0);
                    format!("MainPID={pid}\nId={unit}\n")
                })
                .collect::<Vec<_>>()
                .join("\n")),
            ["systemctl", "--user", "--no-block", "try-restart", ..] => Ok(String::new()),
            ["dbus-update-activation-environment", rest @ ..] => {
                let (systemd, assignments) = match rest {
                    ["--systemd", assignments @ ..] => (true, assignments),
                    assignments => (false, assignments),
                };
                let assignments: Vec<String> = assignments.iter().map(|word| word.to_string()).collect();
                Self::assign(&mut session.dbus, &assignments);
                if systemd {
                    Self::assign(&mut session.systemd, &assignments);
                }
                // The bus forwards the update to systemd, at once or after the next unset.
                if session.late_forward {
                    session.forward = assignments
                        .iter()
                        .filter_map(|assignment| assignment.split_once('='))
                        .map(|(name, value)| (name.to_owned(), value.to_owned()))
                        .collect();
                } else {
                    Self::assign(&mut session.systemd, &assignments);
                }
                Ok(String::new())
            }
            _ => Err(format!("{line}: not a command of the stand-in session")),
        }
    }

    fn environ(&mut self, pid: u32) -> io::Result<Vec<u8>> {
        self.0
            .borrow()
            .environs
            .get(&pid)
            .cloned()
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    }

    fn sleep(&mut self, duration: Duration) {
        self.0.borrow_mut().slept += duration;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    }

    /// An `environ` file holding `vars`.
    fn environ(vars: &[(&str, &str)]) -> Vec<u8> {
        vars.iter()
            .flat_map(|(name, value)| format!("{name}={value}\0").into_bytes())
            .collect()
    }

    /// A deadline the stand-in never reaches.
    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    /// What a Plasma session on another VT left in the shared environment.
    const PLASMA: [(&str, &str); 5] = [
        ("DISPLAY", ":0"),
        ("WAYLAND_DISPLAY", "wayland-0"),
        ("XDG_CURRENT_DESKTOP", "KDE"),
        ("XDG_SESSION_DESKTOP", "KDE"),
        ("XDG_SESSION_TYPE", "wayland"),
    ];

    /// What Skarn exports.
    const SKARN: [(&str, &str); 5] = [
        ("WAYLAND_DISPLAY", "wayland-1"),
        ("XCURSOR_THEME", "Adwaita"),
        ("XDG_CURRENT_DESKTOP", "skarn"),
        ("XDG_SESSION_DESKTOP", "skarn"),
        ("XDG_SESSION_TYPE", "wayland"),
    ];

    /// Snapshots and exports `vars` as the portal would: the snapshot first, then the batch in
    /// the service manager.
    fn export(shared: &mut SharedEnv, session: &mut FakeSession, vars: &[(&str, &str)]) {
        shared.before_export(session, &pairs(vars));
        let mut session = session.get();
        for (name, value) in vars {
            if value.is_empty() {
                session.systemd.remove(*name);
            } else {
                session.systemd.insert(name.to_string(), value.to_string());
            }
        }
    }

    #[test]
    fn show_environment_is_read_with_its_quoting() {
        let output = "A=1\nEMPTY=\nSPACE=$'a b'\nQUOTES=$'it\\'s \\\"x\\\" \\\\'\nLINES=$'a\\nb\\tc'\n\
                      OCTAL=$'\\303\\251\\001'\nHEX=$'\\x41\\u00e9\\U0001F600'\nPLAIN=x=y\nnot a variable\n=nameless\n\
                      BROKEN=$'a'b'\nUNCLOSED=$'a\nNOTUTF8=$'\\377'\nODD=$'\\q\\x'\n";
        let env = parse_environment(output);
        let get = |name: &str| env.get(name).cloned();
        assert_eq!(get("A"), Some(Some("1".into())));
        assert_eq!(get("EMPTY"), Some(Some(String::new())));
        assert_eq!(get("SPACE"), Some(Some("a b".into())));
        assert_eq!(get("QUOTES"), Some(Some("it's \"x\" \\".into())));
        assert_eq!(get("LINES"), Some(Some("a\nb\tc".into())));
        assert_eq!(get("OCTAL"), Some(Some("é\u{1}".into())));
        assert_eq!(get("HEX"), Some(Some("Aé😀".into())));
        assert_eq!(get("PLAIN"), Some(Some("x=y".into())));
        assert_eq!(get("ODD"), Some(Some("\\q\\x".into())), "not escapes: kept");
        // Set, but to nothing that can be read back.
        assert_eq!(get("BROKEN"), Some(None));
        assert_eq!(get("UNCLOSED"), Some(None));
        assert_eq!(get("NOTUTF8"), Some(None));
        assert_eq!(env.len(), 12, "{env:?}");
        // What the stand-in prints reads back the same.
        let value = "a b'c\\d\ne";
        assert_eq!(unquote(&FakeSession::quoted(value)), Some(value.to_owned()));
    }

    #[test]
    fn a_variable_is_recorded_once_before_its_first_export() {
        let mut session = FakeSession::with_systemd(&PLASMA);
        let mut shared = SharedEnv::default();
        assert!(shared.is_empty());
        shared.before_export(
            &mut session,
            &pairs(&[("WAYLAND_DISPLAY", "wayland-1"), ("XCURSOR_SIZE", "24")]),
        );
        assert_eq!(session.take_log(), ["systemctl --user show-environment"]);
        assert_eq!(shared.vars["WAYLAND_DISPLAY"].found, Found::Set("wayland-0".into()));
        assert_eq!(shared.vars["XCURSOR_SIZE"].found, Found::Unset);
        assert!(!shared.is_empty());

        // Known variables: nothing to read, whatever the service manager holds now.
        session
            .get()
            .systemd
            .insert("WAYLAND_DISPLAY".into(), "wayland-1".into());
        shared.before_export(&mut session, &pairs(&[("WAYLAND_DISPLAY", "wayland-2")]));
        assert!(session.take_log().is_empty());
        assert_eq!(shared.vars["WAYLAND_DISPLAY"].found, Found::Set("wayland-0".into()));
        assert_eq!(
            shared.vars["WAYLAND_DISPLAY"].ours,
            BTreeSet::from(["wayland-1".to_string(), "wayland-2".to_string()])
        );

        // A variable exported for the first time later (DISPLAY once XWayland is up) is read
        // then, alone.
        shared.before_export(&mut session, &pairs(&[("DISPLAY", ":1"), ("XCURSOR_SIZE", "32")]));
        assert_eq!(session.take_log(), ["systemctl --user show-environment"]);
        assert_eq!(shared.vars["DISPLAY"].found, Found::Set(":0".into()));
        assert_eq!(shared.vars["XCURSOR_SIZE"].found, Found::Unset);

        // Without an answer the old value is unknown, and such a variable is never put back.
        session.get().hang.push("show-environment");
        shared.before_export(&mut session, &pairs(&[("XCURSOR_THEME", "Adwaita")]));
        assert_eq!(shared.vars["XCURSOR_THEME"].found, Found::Unknown);
    }

    #[test]
    fn what_skarn_changed_is_put_back_and_what_another_session_changed_is_left() {
        let mut session = FakeSession::with_systemd(&PLASMA);
        let mut shared = SharedEnv::default();
        export(&mut shared, &mut session, &SKARN);
        // XWayland came up, then went away for good: DISPLAY was unset.
        export(&mut shared, &mut session, &[("DISPLAY", ":1")]);
        export(&mut shared, &mut session, &[("DISPLAY", "")]);
        // Another session exported its own desktop meanwhile.
        session
            .get()
            .systemd
            .insert("XDG_SESSION_DESKTOP".into(), "sway".into());
        session.take_log();

        restore(&shared, &mut session, later(), false);
        assert_eq!(
            session.take_log(),
            [
                "systemctl --user show-environment",
                "dbus-update-activation-environment --systemd DISPLAY=:0 WAYLAND_DISPLAY=wayland-0 \
                 XDG_CURRENT_DESKTOP=KDE XCURSOR_THEME=",
                "systemctl --user unset-environment XCURSOR_THEME",
                "systemctl --user show-environment",
            ]
        );
        let session = session.get();
        // Changed ones back, the one that had none unset, the other session's value kept, and
        // the one that never changed (XDG_SESSION_TYPE=wayland) not touched.
        assert_eq!(
            session.systemd,
            map(&[
                ("DISPLAY", ":0"),
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("XDG_CURRENT_DESKTOP", "KDE"),
                ("XDG_SESSION_DESKTOP", "sway"),
                ("XDG_SESSION_TYPE", "wayland"),
            ])
        );
        // D-Bus cannot unset: XCURSOR_THEME is empty there.
        assert_eq!(
            session.dbus,
            map(&[
                ("DISPLAY", ":0"),
                ("WAYLAND_DISPLAY", "wayland-0"),
                ("XCURSOR_THEME", ""),
                ("XDG_CURRENT_DESKTOP", "KDE"),
            ])
        );
        assert_eq!(session.slept, UNSET_RECHECK);
    }

    #[test]
    fn nothing_is_run_when_everything_is_as_skarn_found_it() {
        let mut session = FakeSession::with_systemd(&PLASMA);
        let mut shared = SharedEnv::default();
        export(&mut shared, &mut session, &SKARN);
        // A session exported everything back (by hand, say), and nobody runs with Skarn's.
        *session.get() = Session {
            systemd: map(&PLASMA),
            ..Session::default()
        };
        restore(&shared, &mut session, later(), false);
        assert_eq!(session.take_log(), ["systemctl --user show-environment"]);
        assert_eq!(session.get().systemd, map(&PLASMA));
    }

    #[test]
    fn a_variable_the_bus_sets_empty_after_the_unset_is_unset_again() {
        // With nothing there before, everything Skarn exported is unset at exit; dbus-broker
        // forwards the empty values to systemd after the first unset.
        let mut session = FakeSession::default();
        session.get().late_forward = true;
        let mut shared = SharedEnv::default();
        export(&mut shared, &mut session, &SKARN);
        session.take_log();
        restore(&shared, &mut session, later(), false);
        let log = session.take_log();
        assert_eq!(
            log[3..],
            [
                "systemctl --user show-environment",
                "systemctl --user unset-environment WAYLAND_DISPLAY XCURSOR_THEME XDG_CURRENT_DESKTOP \
                 XDG_SESSION_DESKTOP XDG_SESSION_TYPE",
            ]
        );
        assert!(session.get().systemd.is_empty(), "{:?}", session.get().systemd);

        // A value set meanwhile stays: only exact `NAME=` entries are unset again.
        let mut session = FakeSession::default();
        session.get().late_forward = true;
        let mut shared = SharedEnv::default();
        export(&mut shared, &mut session, &[("WAYLAND_DISPLAY", "wayland-1")]);
        let names = ["WAYLAND_DISPLAY".to_string()];
        let budget = Budget { deadline: later() };
        session
            .get()
            .forward
            .push(("WAYLAND_DISPLAY".into(), "wayland-7".into()));
        assert!(unset(&mut session, &budget, &names));
        assert_eq!(session.get().systemd, map(&[("WAYLAND_DISPLAY", "wayland-7")]));
    }

    #[test]
    fn a_manager_that_does_not_answer_holds_up_nothing() {
        let mut session = FakeSession::with_systemd(&PLASMA);
        let mut shared = SharedEnv::default();
        export(&mut shared, &mut session, &SKARN);
        let skarns = session.get().systemd.clone();
        session.take_log();

        // No answer: nothing to go by, so nothing is changed.
        session.get().hang.push("show-environment");
        restore(&shared, &mut session, later(), true);
        assert_eq!(session.take_log(), ["systemctl --user show-environment"]);
        assert_eq!(session.get().systemd, skarns);

        // No time left: nothing is even asked.
        session.get().hang.clear();
        restore(&shared, &mut session, Instant::now(), true);
        assert!(session.take_log().is_empty());

        // The D-Bus tool does not answer: the service manager, which the frontend starts with,
        // is still put back.
        session.get().hang.push("dbus-update-activation-environment");
        restore(&shared, &mut session, later(), false);
        assert_eq!(
            session.take_log()[1..],
            [
                "dbus-update-activation-environment --systemd WAYLAND_DISPLAY=wayland-0 XDG_CURRENT_DESKTOP=KDE \
                 XDG_SESSION_DESKTOP=KDE XCURSOR_THEME=",
                "systemctl --user set-environment WAYLAND_DISPLAY=wayland-0 XDG_CURRENT_DESKTOP=KDE \
                 XDG_SESSION_DESKTOP=KDE",
                "systemctl --user unset-environment XCURSOR_THEME",
                "systemctl --user show-environment",
            ]
        );
        assert_eq!(session.get().systemd, map(&PLASMA));
    }

    #[test]
    fn a_variable_whose_old_value_is_unknown_stays() {
        let mut session = FakeSession::with_systemd(&PLASMA);
        session.get().hang.push("show-environment");
        let mut shared = SharedEnv::default();
        export(&mut shared, &mut session, &[("WAYLAND_DISPLAY", "wayland-1")]);
        session.get().hang.clear();
        session.take_log();
        restore(&shared, &mut session, later(), false);
        assert_eq!(session.take_log(), ["systemctl --user show-environment"]);
        assert_eq!(session.get().systemd["WAYLAND_DISPLAY"], "wayland-1");
    }

    #[test]
    fn only_a_frontend_started_for_skarn_is_restarted() {
        let frontend = "xdg-desktop-portal.service";
        let gtk = "xdg-desktop-portal-gtk.service";
        let show = "systemctl --user show --property=Id --property=MainPID xdg-desktop-portal.service \
                    xdg-desktop-portal-gtk.service";
        let run = |units: &[(&str, u32)], environs: &[(u32, Vec<u8>)]| {
            let mut session = FakeSession::with_systemd(&PLASMA);
            let mut shared = SharedEnv::default();
            export(&mut shared, &mut session, &SKARN);
            {
                let mut session = session.get();
                session.units = units.iter().map(|(unit, pid)| (unit.to_string(), *pid)).collect();
                session.environs = environs.iter().cloned().collect();
            }
            session.take_log();
            restore(&shared, &mut session, later(), true);
            let log = session.take_log();
            let show_at = log
                .iter()
                .position(|line| line == show)
                .expect("the units were looked up");
            log[show_at + 1..].to_vec()
        };
        let skarns = environ(&[("XDG_CURRENT_DESKTOP", "skarn"), ("WAYLAND_DISPLAY", "wayland-1")]);
        let plasmas = environ(&[("XDG_CURRENT_DESKTOP", "KDE"), ("WAYLAND_DISPLAY", "wayland-0")]);

        // The frontend Skarn's portal restarted for Skarn, a gtk backend Plasma started.
        assert_eq!(
            run(
                &[(frontend, 100), (gtk, 200)],
                &[(100, skarns.clone()), (200, plasmas.clone())]
            ),
            ["systemctl --user --no-block try-restart xdg-desktop-portal.service"]
        );
        // Both Skarn's; either criterion alone is enough.
        let desktop_only = environ(&[("XDG_CURRENT_DESKTOP", "sway:Skarn"), ("WAYLAND_DISPLAY", "wayland-0")]);
        let display_only = environ(&[("XDG_CURRENT_DESKTOP", "KDE"), ("WAYLAND_DISPLAY", "wayland-1")]);
        assert_eq!(
            run(
                &[(frontend, 100), (gtk, 200)],
                &[(100, desktop_only), (200, display_only)]
            ),
            ["systemctl --user --no-block try-restart xdg-desktop-portal.service xdg-desktop-portal-gtk.service"]
        );
        // Plasma's, not running, or a process whose environment cannot be read: left alone.
        assert!(run(
            &[(frontend, 100), (gtk, 200)],
            &[(100, plasmas.clone()), (200, plasmas)]
        )
        .is_empty());
        assert!(run(&[], &[(100, skarns.clone())]).is_empty());
        assert!(run(&[(frontend, 100)], &[]).is_empty());

        // SKARN_PORTAL_NO_XDP_RESTART=1: not even looked up.
        let mut session = FakeSession::with_systemd(&PLASMA);
        let mut shared = SharedEnv::default();
        export(&mut shared, &mut session, &SKARN);
        session.get().units = BTreeMap::from([(frontend.to_string(), 100)]);
        session.get().environs = BTreeMap::from([(100, skarns)]);
        session.take_log();
        restore(&shared, &mut session, later(), false);
        assert!(!session
            .take_log()
            .iter()
            .any(|line| line.contains("xdg-desktop-portal")));
        assert!(no_restart(Some("1")));
        assert!(no_restart(Some("yes")));
        for off in [None, Some(""), Some("0"), Some("false"), Some("no"), Some(" 0 ")] {
            assert!(!no_restart(off), "{off:?}");
        }
    }

    #[test]
    fn units_and_environments_are_read_as_systemd_and_proc_show_them() {
        let output = "MainPID=1234\nId=xdg-desktop-portal.service\n\nId=xdg-desktop-portal-gtk.service\nMainPID=0\n\n\
                      MainPID=7\n\nId=incomplete.service\n";
        assert_eq!(
            main_pids(output),
            [
                ("xdg-desktop-portal.service".to_string(), 1234),
                ("xdg-desktop-portal-gtk.service".to_string(), 0),
            ]
        );
        assert!(main_pids("").is_empty());

        let ours = BTreeSet::from(["wayland-1"]);
        let started = |vars: &[(&str, &str)]| started_for_skarn(&environ(vars), &ours);
        assert!(started(&[("WAYLAND_DISPLAY", "wayland-1")]));
        assert!(started(&[("XDG_CURRENT_DESKTOP", "SKARN")]));
        assert!(started(&[("XDG_CURRENT_DESKTOP", "GNOME:skarn")]));
        assert!(!started(&[
            ("XDG_CURRENT_DESKTOP", "skarnish"),
            ("WAYLAND_DISPLAY", "wayland-10")
        ]));
        assert!(!started(&[("WAYLAND_DISPLAY", "")]));
        assert!(!started(&[]));
        // The first of two entries counts, as for getenv.
        assert!(!started(&[
            ("WAYLAND_DISPLAY", "wayland-0"),
            ("WAYLAND_DISPLAY", "wayland-1")
        ]));
        assert!(!started_for_skarn(
            &environ(&[("WAYLAND_DISPLAY", "")]),
            &BTreeSet::from([""])
        ));
    }

    #[test]
    fn a_command_that_does_not_end_is_killed_at_its_timeout() {
        // The system's tools, on commands that touch nothing of the session.
        let mut tools = SystemTools;
        let sh = |script: &str| vec!["/bin/sh".to_string(), "-c".to_string(), script.to_string()];
        let secs = Duration::from_secs;
        assert_eq!(tools.run(&sh("echo out; echo err >&2"), secs(10)), Ok("out\n".into()));
        assert_eq!(
            tools.run(&sh("echo out; echo err >&2; exit 3"), secs(10)),
            Err("/bin/sh: exit status: 3: err".into())
        );
        // More output than a pipe holds.
        let long = tools
            .run(&sh("head -c 200000 /dev/zero | tr '\\0' x"), secs(10))
            .unwrap();
        assert_eq!(long.len(), 200_000);

        let start = Instant::now();
        assert_eq!(
            tools.run(&sh("exec sleep 10"), Duration::from_millis(100)),
            Err("/bin/sh: no answer within 100 ms".into())
        );
        // A command that closes its output but lingers is waited for no longer either.
        assert_eq!(
            tools.run(&sh("exec >&- 2>&-; exec sleep 10"), Duration::from_millis(100)),
            Err("/bin/sh: no answer within 100 ms".into())
        );
        assert!(start.elapsed() < secs(5), "{:?}", start.elapsed());

        assert!(tools
            .run(&["/nonexistent/tool".to_string()], secs(1))
            .unwrap_err()
            .starts_with("cannot run /nonexistent/tool"));
        assert_eq!(tools.run(&[], secs(1)), Err("empty command".into()));

        // A detached run is handed back to be reaped; /proc shows a process's environment.
        let mut child = tools.spawn(&["true".to_string()]).unwrap().expect("a process");
        assert!(child.wait().unwrap().success());
        let own = tools.environ(std::process::id()).unwrap();
        assert!(own.split(|byte| *byte == 0).any(|entry| entry.starts_with(b"PATH=")));
        tools.sleep(Duration::ZERO);
    }
}
