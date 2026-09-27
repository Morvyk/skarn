//! A session: one `skarn --headless` in private directories with a private bus, the test
//! socket and the IPC connected, and the clients a test starts on it (04 §4.5).
//!
//! [`SessionBuilder::start`] finds the binary (`$SKARN_E2E_SKARN`, else `skarn` next to the
//! test's own executable in the target directory) and refuses one older than the sources (the
//! stale-binary guard, 04 TD15), writes the Skarn config, starts the bus and Skarn, and waits for
//! Skarn's ready line. Dropping the [`Session`] stops everything: Skarn gets SIGTERM, then SIGKILL
//! after 3 s, and every other process of the session (found by its `XDG_RUNTIME_DIR`) SIGKILL.
//! The session's directory (`logs/`, every PNG it read back, the config) is removed, unless the
//! test failed or `SKARN_E2E_KEEP=1`, in which case its path is printed.
//!
//! **The config.** The harness writes `$XDG_CONFIG_HOME/skarn/config.toml` as one TOML document:
//! its own settings (no environment export, the `us` layout, no portal and no XWayland unless
//! asked, each output's scale, the private screenshot path), then every snippet of
//! [`SessionBuilder::config`] merged over them (a snippet's keys win), then one `[binds]` table:
//! the per-output still binds (contract A32) and those of [`SessionBuilder::bind`]. Skarn's
//! default binds stay in force. A snippet with a `[binds]` table is refused.
//!
//! **Validation (00 §1.7).** With `SKARN_E2E_VALIDATION=1` Skarn runs under the Vulkan
//! validation layer; the session fails when the layer was not enabled, and when Skarn's log has a
//! `VUID-` or hazard line by the time it is dropped.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;
use skarn_ipc::model::Window;

use crate::bus::PrivateBus;
use crate::dirs::{self, Env, PrivateDirs};
use crate::image::{Image, Rgb};
use crate::ipc::Ipc;
use crate::testctl::{LogicalRect, TestCtl};
use crate::{PATIENCE, Skip, quickshell, tools};

/// How long Skarn may take to become ready (Vulkan device creation dominates; the validation
/// layer slows it down).
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long Skarn gets to exit after SIGTERM before SIGKILL.
const TERM_GRACE: Duration = Duration::from_secs(3);

/// The validation layer's defaults: the copy on this machine (00 §1.7). `VK_ADD_LAYER_PATH` in
/// the harness's environment overrides the manifest's directory and `SKARN_E2E_VALIDATION_LIB`
/// the library's (which goes in front of `LD_LIBRARY_PATH`: `cargo test` sets that variable
/// itself, so its value says nothing about the layer).
const VALIDATION_LAYER_PATH: &str = "/mnt/HDD/Projects/Bounce/.cache/validation/usr/share/vulkan/explicit_layer.d";
const VALIDATION_LIBRARY_PATH: &str = "/mnt/HDD/Projects/Bounce/.cache/validation/usr/lib";
/// What Skarn logs when it enabled the layer.
const VALIDATION_ENABLED: &str = "enabling VK_LAYER_KHRONOS_validation";

/// One output of the session.
#[derive(Clone, Debug, PartialEq)]
struct OutputSpec {
    name: String,
    width: i32,
    height: i32,
    hz: u32,
    hdr: bool,
    scale: Option<f64>,
}

impl OutputSpec {
    /// `NAME=WxH@HZ[,hdr]`, as `--output` takes it.
    fn arg(&self) -> String {
        let hdr = if self.hdr { ",hdr" } else { "" };
        format!("{}={}x{}@{}{hdr}", self.name, self.width, self.height, self.hz)
    }
}

/// What a session is made of.
pub struct SessionBuilder {
    outputs: Vec<OutputSpec>,
    snippets: Vec<String>,
    binds: Vec<(String, String)>,
    xwayland: bool,
    portal: bool,
    quickshell: Option<PathBuf>,
    quickshell_env: Vec<(OsString, OsString)>,
    parent_env: Option<Env>,
}

impl Default for SessionBuilder {
    fn default() -> Self {
        SessionBuilder::new()
    }
}

impl SessionBuilder {
    /// One output `HEADLESS-1`, 3840x2160 at 60 Hz and scale 1.5 (the user's DP-1).
    pub fn new() -> SessionBuilder {
        SessionBuilder {
            outputs: vec![OutputSpec {
                name: "HEADLESS-1".into(),
                width: 3840,
                height: 2160,
                hz: 60,
                hdr: false,
                scale: Some(1.5),
            }],
            snippets: Vec::new(),
            binds: Vec::new(),
            xwayland: false,
            portal: false,
            quickshell: None,
            quickshell_env: Vec::new(),
            parent_env: None,
        }
    }

    /// Adds an SDR output (scale 1), laid out to the right of the others.
    pub fn output(mut self, name: &str, width: i32, height: i32, hz: u32) -> SessionBuilder {
        self.outputs.push(OutputSpec {
            name: name.into(),
            width,
            height,
            hz,
            hdr: false,
            scale: None,
        });
        self
    }

    /// Adds an output that claims HDR (switching it is S1.TEST.5's).
    pub fn hdr_output(mut self, name: &str, width: i32, height: i32, hz: u32) -> SessionBuilder {
        self.outputs.push(OutputSpec {
            name: name.into(),
            width,
            height,
            hz,
            hdr: true,
            scale: None,
        });
        self
    }

    /// Removes the outputs added so far (the default `HEADLESS-1` included).
    pub fn no_outputs(mut self) -> SessionBuilder {
        self.outputs.clear();
        self
    }

    /// Sets an output's scale (`[outputs.NAME] scale`).
    pub fn scale(mut self, output: &str, scale: f64) -> SessionBuilder {
        let spec = self
            .outputs
            .iter_mut()
            .find(|spec| spec.name == output)
            .unwrap_or_else(|| panic!("no output {output} in the session"));
        spec.scale = Some(scale);
        self
    }

    /// A TOML snippet merged over the generated config (never a `[binds]` table: use
    /// [`SessionBuilder::bind`]).
    pub fn config(mut self, toml: &str) -> SessionBuilder {
        self.snippets.push(toml.into());
        self
    }

    /// One entry of the generated `[binds]`: `bind("Super+T", r#"{ spawn = "kitty" }"#)`.
    pub fn bind(mut self, chord: &str, action_toml: &str) -> SessionBuilder {
        self.binds.push((chord.into(), action_toml.into()));
        self
    }

    /// Runs XWayland (`[general] xwayland = true`); [`Session::x_display`] names its display.
    pub fn xwayland(mut self) -> SessionBuilder {
        self.xwayland = true;
        self
    }

    /// Runs the portal on the private bus (`[general] portal = true`).
    pub fn portal(mut self) -> SessionBuilder {
        self.portal = true;
        self
    }

    /// Copies the port (`$SKARN_E2E_QS_CONFIG`, else `~/.config/quickshell/skarn`) into the
    /// session and starts `qs -c skarn` once Skarn is ready. Skips without `qs`.
    pub fn quickshell(mut self) -> SessionBuilder {
        self.quickshell = Some(quickshell::port_source());
        self
    }

    /// [`SessionBuilder::quickshell`] with the Quickshell config at `dir` (a fixture).
    pub fn quickshell_config(mut self, dir: &Path) -> SessionBuilder {
        self.quickshell = Some(dir.to_owned());
        self
    }

    /// Sets `name` in the environment of the session's `qs`, over the test seams it gets anyway
    /// ([`quickshell::seams`]). [`Session::set_qs_env`] changes it for a later start.
    pub fn quickshell_env(mut self, name: &str, value: impl Into<OsString>) -> SessionBuilder {
        self.quickshell_env.push((name.into(), value.into()));
        self
    }

    /// The environment the session's allowlist is applied to, in place of the harness's own: a
    /// stand-in for a terminal of another compositor (HL-8).
    pub fn parent_env(mut self, env: Env) -> SessionBuilder {
        self.parent_env = Some(env);
        self
    }

    /// Starts the session. Behind the gate (contract A32); skips when a tool the session needs
    /// is missing; panics when Skarn does not start.
    pub fn start(self) -> Result<Session, Skip> {
        crate::gate()?;
        let skarn = binary(
            "skarn",
            "SKARN_E2E_SKARN",
            &["src", "protocols", "ipc/src", "shaders", "build.rs"],
        );
        let portal = self.portal.then(|| {
            binary(
                "xdg-desktop-portal-skarn",
                "SKARN_E2E_PORTAL",
                &["portal/src", "protocols", "file-chooser/src"],
            )
        });
        let render_node = std::env::var_os("SKARN_E2E_RENDER_NODE").map(PathBuf::from);
        if render_node.is_none() && !has_render_node() {
            return Err(tools::skip("no render node in /dev/dri"));
        }
        if self.quickshell.is_some() {
            tools::require_tool("qs")?;
        }
        if self.xwayland {
            tools::require_tool("Xwayland")?;
        }
        let validation = std::env::var_os("SKARN_E2E_VALIDATION").is_some_and(|v| v == "1");

        let dirs = PrivateDirs::new().expect("cannot make the session's directories");
        let parent = self.parent_env.clone().unwrap_or_else(dirs::process_env);
        // The bus itself gets the base environment with an address that leads nowhere.
        let bus = PrivateBus::start(&dirs.run, &dirs::base_env(&parent, &dirs, "unix:path=/nonexistent"))?;
        let base = dirs::base_env(&parent, &dirs, bus.address());

        let config_dir = dirs.config.join("skarn");
        fs::create_dir_all(&config_dir).unwrap();
        let config_path = config_dir.join("config.toml");
        let config = self.config_text(&dirs.pictures);
        fs::write(&config_path, &config).unwrap();

        let mut skarn_env = base.clone();
        skarn_env.insert("RUST_LOG".into(), "skarn=debug".into());
        // The log is a file: no colour codes in it.
        skarn_env.insert("NO_COLOR".into(), "1".into());
        if let Some(portal) = &portal {
            skarn_env.insert("SKARN_PORTAL".into(), portal.into());
        }
        if validation {
            for (name, value) in validation_env(&parent) {
                skarn_env.insert(name.into(), value);
            }
        }

        let test_socket = dirs.run.join("test.sock");
        let mut args: Vec<OsString> = vec!["--headless".into()];
        for spec in &self.outputs {
            args.push("--output".into());
            args.push(spec.arg().into());
        }
        if let Some(node) = &render_node {
            args.push("--render-node".into());
            args.push(node.into());
        }
        args.push("--test-socket".into());
        args.push(test_socket.clone().into());

        let (ready_read, ready_write) =
            rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).expect("cannot make the ready pipe");
        // The write end is inherited (not close-on-exec) for as long as the spawn takes.
        rustix::io::fcntl_setfd(&ready_write, rustix::io::FdFlags::empty()).unwrap();
        args.push("--ready-fd".into());
        args.push(ready_write.as_raw_fd().to_string().into());

        let log_path = dirs.logs.join("skarn.log");
        let log = File::create(&log_path).unwrap();
        let child = Command::new(&skarn)
            .args(&args)
            .env_clear()
            .envs(&skarn_env)
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap_or_else(|err| panic!("cannot start {}: {err}", skarn.display()));
        drop(ready_write);

        let mut session = Session {
            skarn: Mutex::new(child),
            skarn_path: skarn,
            pid: 0,
            ready: Value::Null,
            wayland_display: String::new(),
            x_display: None,
            outputs: self.outputs.iter().map(|spec| spec.name.clone()).collect(),
            ctl: None,
            ipc: None,
            base_env: base,
            validation,
            qs: Mutex::new(None),
            qs_config: None,
            qs_env: Mutex::new(Env::new()),
            readbacks: Mutex::new(0),
            log_path,
            config_path,
            bus,
            dirs,
            finished: AtomicBool::new(false),
        };
        let ready = session.read_ready(ready_read);
        session.pid = ready["pid"].as_u64().expect("the ready line has no pid") as u32;
        session.wayland_display = ready["wayland_display"]
            .as_str()
            .expect("the ready line has no wayland_display")
            .to_owned();
        let test_socket = ready["test_socket"]
            .as_str()
            .expect("Skarn serves no test socket")
            .to_owned();
        let ipc_socket = ready["ipc_socket"].as_str().map(PathBuf::from);
        session.ready = ready;
        session.ctl = Some(TestCtl::connect(Path::new(&test_socket)).expect("cannot connect to the test socket"));
        if validation && !session.log().contains(VALIDATION_ENABLED) {
            panic!("SKARN_E2E_VALIDATION=1 but Skarn did not enable the validation layer (is it installed?)");
        }
        if let Some(path) = ipc_socket {
            session.ipc = Some(Ipc::connect(&path).expect("cannot connect to the IPC"));
        }
        if self.xwayland {
            session.x_display = Some(session.wait_x_display());
        }
        if let Some(source) = &self.quickshell {
            let installed = quickshell::install(source, &session.dirs.config, &session.dirs.path().join("pam"))
                .unwrap_or_else(|err| panic!("cannot copy the Quickshell config {}: {err}", source.display()));
            session.qs_config = Some(installed);
            let mut env = quickshell::seams(&session.dirs).expect("cannot make the port's test directories");
            env.extend(self.quickshell_env.iter().cloned());
            *session.qs_env.lock().unwrap() = env;
            session.start_qs();
        }
        Ok(session)
    }

    /// The config file's text.
    fn config_text(&self, pictures: &Path) -> String {
        let mut config: toml::Table = toml::from_str(&format!(
            "[general]\nexport_environment = false\nkeyboard_layout = \"us\"\nportal = {}\nxwayland = {}\n\
             [ipc]\nenable = true\n",
            self.portal, self.xwayland
        ))
        .unwrap();
        let mut outputs = toml::Table::new();
        for spec in &self.outputs {
            if let Some(scale) = spec.scale {
                let mut table = toml::Table::new();
                table.insert("scale".into(), scale.into());
                outputs.insert(spec.name.clone(), table.into());
            }
        }
        if !outputs.is_empty() {
            config.insert("outputs".into(), outputs.into());
        }
        let mut screenshot = toml::Table::new();
        let path = pictures.join("stills").join("still-%Y%m%d-%H%M%S.png");
        screenshot.insert("path".into(), path.to_string_lossy().into_owned().into());
        config.insert("screenshot".into(), screenshot.into());
        for snippet in &self.snippets {
            let table: toml::Table =
                toml::from_str(snippet).unwrap_or_else(|err| panic!("a config snippet is not TOML: {err}\n{snippet}"));
            assert!(
                !table.contains_key("binds"),
                "a config snippet has a [binds] table: use SessionBuilder::bind (contract A32)"
            );
            merge(&mut config, table);
        }
        let mut binds = toml::Table::new();
        for (n, spec) in self.outputs.iter().enumerate().take(9) {
            binds.insert(still_chord(n), action_value(&still_action(&spec.name)));
        }
        for (chord, action) in &self.binds {
            binds.insert(chord.clone(), action_value(action));
        }
        config.insert("binds".into(), binds.into());
        toml::to_string(&config).expect("the config does not serialise")
    }
}

/// The chord of output `n`'s still bind (from 0).
fn still_chord(n: usize) -> String {
    format!("Super+Ctrl+Alt+Shift+{}", n + 1)
}

/// The still bind's action for `output` (contract A32).
fn still_action(output: &str) -> String {
    format!("{{ screenshot = {{ target = {{ output = {output:?} }}, clipboard = false, notify = false }} }}")
}

/// A bind's action written in TOML (a string, or an inline table) as a value.
fn action_value(action: &str) -> toml::Value {
    let table: toml::Table =
        toml::from_str(&format!("v = {action}")).unwrap_or_else(|err| panic!("bad bind action {action}: {err}"));
    table["v"].clone()
}

/// Merges `from` into `into`, tables recursively; `from`'s values win.
fn merge(into: &mut toml::Table, from: toml::Table) {
    for (key, value) in from {
        match (into.get_mut(&key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(table)) => merge(existing, table),
            (_, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// The directory of the build's binaries: the test executable lives in `<profile>/deps/`.
pub fn profile_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("cannot find the test executable");
    let dir = exe.parent().expect("the test executable has no directory");
    if dir.file_name() == Some(OsStr::new("deps")) {
        dir.parent().unwrap().to_owned()
    } else {
        dir.to_owned()
    }
}

/// A binary built from this workspace (a test client, a probe), next to the test executable.
pub fn workspace_bin(name: &str) -> PathBuf {
    let path = profile_dir().join(name);
    assert!(
        path.exists(),
        "{} is not built (cargo build -p skarn-e2e)",
        path.display()
    );
    path
}

/// The repository's root.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_owned()
}

/// Finds a binary (`$variable`, else next to the test executable) and refuses one older than
/// the newest file under `sources` (04 TD15).
fn binary(name: &str, variable: &str, sources: &[&str]) -> PathBuf {
    let path = std::env::var_os(variable)
        .map(PathBuf::from)
        .unwrap_or_else(|| profile_dir().join(name));
    let built = fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .unwrap_or_else(|_| {
            panic!(
                "{} does not exist: build it first (make e2e, or cargo build -p skarn -p xdg-desktop-portal-skarn)",
                path.display()
            )
        });
    let root = repo_root();
    let newest = sources
        .iter()
        .filter_map(|source| newest_file(&root.join(source)))
        .max_by_key(|(time, _)| *time);
    if let Some((_, file)) = newest.filter(|(time, _)| *time > built) {
        panic!(
            "{} is older than {}: build it first (make e2e builds before it tests)",
            path.display(),
            file.display()
        );
    }
    path
}

/// The most recently modified file under `path` (a file or a directory).
fn newest_file(path: &Path) -> Option<(SystemTime, PathBuf)> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.is_file() {
        return Some((meta.modified().ok()?, path.to_owned()));
    }
    if !meta.is_dir() {
        return None;
    }
    fs::read_dir(path)
        .ok()?
        .filter_map(|entry| newest_file(&entry.ok()?.path()))
        .max_by_key(|(time, _)| *time)
}

/// Whether the machine has a DRM render node.
fn has_render_node() -> bool {
    fs::read_dir("/dev/dri").is_ok_and(|entries| {
        entries
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
    })
}

/// The variables that run Skarn under the validation layer (00 §1.7).
fn validation_env(parent: &Env) -> Vec<(&'static str, OsString)> {
    let get = |name: &str| parent.get(OsStr::new(name)).cloned();
    let mut libraries = get("SKARN_E2E_VALIDATION_LIB").unwrap_or_else(|| VALIDATION_LIBRARY_PATH.into());
    if let Some(inherited) = get("LD_LIBRARY_PATH").filter(|path| !path.is_empty()) {
        libraries.push(":");
        libraries.push(inherited);
    }
    vec![
        (
            "VK_ADD_LAYER_PATH",
            get("VK_ADD_LAYER_PATH").unwrap_or_else(|| VALIDATION_LAYER_PATH.into()),
        ),
        ("LD_LIBRARY_PATH", libraries),
        ("SKARN_VK_VALIDATION", "1".into()),
        ("VK_KHRONOS_VALIDATION_VALIDATE_SYNC", "true".into()),
        ("VK_KHRONOS_VALIDATION_ENABLE_MESSAGE_LIMIT", "false".into()),
    ]
}

/// The lines of a log that report a validation error or a synchronisation hazard.
pub fn validation_failures(log: &str) -> Vec<&str> {
    log.lines()
        .filter(|line| line.contains("VUID-") || line.to_ascii_lowercase().contains("hazard"))
        .collect()
}

/// A running session.
pub struct Session {
    skarn: Mutex<Child>,
    skarn_path: PathBuf,
    pid: u32,
    ready: Value,
    wayland_display: String,
    x_display: Option<String>,
    outputs: Vec<String>,
    ctl: Option<TestCtl>,
    ipc: Option<Ipc>,
    base_env: Env,
    validation: bool,
    qs: Mutex<Option<Client>>,
    qs_config: Option<PathBuf>,
    /// What `qs` gets on top of the clients' environment: the test seams and the builder's.
    qs_env: Mutex<Env>,
    readbacks: Mutex<u32>,
    log_path: PathBuf,
    config_path: PathBuf,
    bus: PrivateBus,
    dirs: PrivateDirs,
    /// The validation check already ran (it runs once, on drop or when asked).
    finished: AtomicBool,
}

impl Session {
    /// Reads the ready line, failing with Skarn's log when it exits or takes too long.
    fn read_ready(&self, fd: std::os::fd::OwnedFd) -> Value {
        let mut file = File::from(fd);
        let deadline = Instant::now() + READY_TIMEOUT;
        let mut text = Vec::new();
        loop {
            if let Some(end) = text.iter().position(|&b| b == b'\n') {
                return serde_json::from_slice(&text[..end]).unwrap_or_else(|err| {
                    panic!(
                        "the ready line is not JSON ({err}): {:?}",
                        String::from_utf8_lossy(&text)
                    )
                });
            }
            if let Some(status) = self.skarn.lock().unwrap().try_wait().unwrap() {
                panic!("Skarn exited before it was ready ({status}):\n{}", self.log_tail(40));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                panic!("Skarn was not ready after {READY_TIMEOUT:?}:\n{}", self.log_tail(40));
            }
            let mut fds = [rustix::event::PollFd::new(&file, rustix::event::PollFlags::IN)];
            let wait = rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 100_000_000,
            };
            match rustix::event::poll(&mut fds, Some(&wait)) {
                Ok(0) | Err(rustix::io::Errno::INTR) => continue,
                Ok(_) => {}
                Err(err) => panic!("cannot wait for the ready line: {err}"),
            }
            let mut buf = [0; 4096];
            match file.read(&mut buf) {
                // Skarn closed it without a line: its exit is found on the next turn.
                Ok(0) => std::thread::sleep(Duration::from_millis(20)),
                Ok(n) => text.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => panic!("cannot read the ready line: {err}"),
            }
        }
    }

    /// Waits for XWayland's display name in Skarn's log (`xwayland ready display=":1"`).
    fn wait_x_display(&self) -> String {
        crate::wait_until("XWayland to be ready", PATIENCE, || x_display_in(&self.log()))
    }

    /// Starts `qs -c skarn` on the installed config (again, after [`Session::stop_qs`]), with
    /// the test seams ([`Session::qs_env`]).
    pub fn start_qs(&self) {
        let mut qs = self.qs.lock().unwrap();
        assert!(qs.is_none(), "qs is running already");
        let env = self.qs_env();
        let client = self.spawn_env(&["qs", "-c", "skarn"], env.iter());
        *qs = Some(client);
        drop(qs);
        quickshell::wait_ready(&self.env_map()).unwrap_or_else(|err| {
            panic!("qs did not start: {err}\n{}", self.qs_log());
        });
    }

    /// Stops `qs` (SIGTERM, as a user quitting it) and what it started: its children (the port's
    /// `skarn msg … event-stream`, a clipboard listing) outlive it otherwise.
    pub fn stop_qs(&self) {
        if let Some(mut client) = self.qs.lock().unwrap().take() {
            let root = client.pid();
            let children: Vec<u32> = descendants(root).into_iter().filter(|&pid| pid != root).collect();
            client.terminate();
            kill_and_wait(&children);
        }
    }

    /// The variables `qs` gets on top of the clients' environment ([`Session::env`]): the port's
    /// test seams ([`quickshell::seams`]) and those of [`SessionBuilder::quickshell_env`] and
    /// [`Session::set_qs_env`].
    pub fn qs_env(&self) -> Env {
        self.qs_env.lock().unwrap().clone()
    }

    /// Sets `name` in `qs`'s environment from its next start on ([`Session::start_qs`]).
    pub fn set_qs_env(&self, name: &str, value: impl Into<OsString>) {
        self.qs_env.lock().unwrap().insert(name.into(), value.into());
    }

    /// The process id of the session's `qs`, while it runs.
    pub fn qs_pid(&self) -> Option<u32> {
        self.qs.lock().unwrap().as_ref().map(Client::pid)
    }

    /// `qs`'s log so far.
    pub fn qs_log(&self) -> String {
        self.qs.lock().unwrap().as_ref().map(Client::log).unwrap_or_default()
    }

    /// Skarn's process id.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Skarn's ready line (`wayland_display`, `test_socket`, `ipc_socket`, `outputs`, `pid`).
    pub fn ready_line(&self) -> &Value {
        &self.ready
    }

    /// The Wayland socket's name in the session's `XDG_RUNTIME_DIR`.
    pub fn wayland_display(&self) -> &str {
        &self.wayland_display
    }

    /// XWayland's display (`":1"`) when the session runs it.
    pub fn x_display(&self) -> Option<&str> {
        self.x_display.as_deref()
    }

    /// The outputs' names, in the order given.
    pub fn outputs(&self) -> &[String] {
        &self.outputs
    }

    /// The session's directories.
    pub fn dirs(&self) -> &PrivateDirs {
        &self.dirs
    }

    /// The private bus's address.
    pub fn bus_address(&self) -> &str {
        self.bus.address()
    }

    /// The private bus daemon's process id.
    pub fn bus_pid(&self) -> u32 {
        self.bus.pid()
    }

    /// The Skarn binary under test.
    pub fn skarn_path(&self) -> &Path {
        &self.skarn_path
    }

    /// The config Skarn was started with.
    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// The installed Quickshell config, when the session runs `qs`.
    pub fn qs_config(&self) -> Option<&Path> {
        self.qs_config.as_deref()
    }

    /// Skarn's log so far.
    pub fn log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    /// The last `n` lines of Skarn's log.
    pub fn log_tail(&self, n: usize) -> String {
        let log = self.log();
        let lines: Vec<&str> = log.lines().collect();
        lines[lines.len().saturating_sub(n)..].join("\n")
    }

    /// Waits until Skarn's log has a line containing `text`.
    pub fn wait_log(&self, text: &str) {
        crate::wait_until(&format!("{text:?} in Skarn's log"), PATIENCE, || {
            self.log().contains(text).then_some(())
        })
    }

    /// The environment of the session's clients.
    pub fn env(&self) -> Vec<(OsString, OsString)> {
        self.env_map().into_iter().collect()
    }

    fn env_map(&self) -> Env {
        let mut env = dirs::client_env(&self.base_env, &self.wayland_display);
        if let Some(display) = &self.x_display {
            env.insert("DISPLAY".into(), display.into());
        }
        // What Skarn gives the programs it starts, so the port finds the IPC and `skarn msg`.
        if let Some(ipc) = &self.ipc {
            env.insert("SKARN_SOCKET".into(), ipc.path().into());
        }
        env.insert("SKARN_EXE".into(), self.skarn_path.clone().into());
        env
    }

    /// Starts a client with the session's environment; its output goes to
    /// `logs/<program>.log`. It is killed when the returned [`Client`] is dropped.
    pub fn spawn(&self, argv: &[&str]) -> Client {
        self.spawn_with(argv, &[])
    }

    /// [`Session::spawn`] with extra environment variables.
    pub fn spawn_with(&self, argv: &[&str], extra_env: &[(&str, &str)]) -> Client {
        self.spawn_env(argv, extra_env.iter().map(|&(key, value)| (key, value)))
    }

    /// [`Session::spawn_with`] for any strings.
    fn spawn_env<K: AsRef<OsStr>, V: AsRef<OsStr>>(
        &self,
        argv: &[&str],
        extra_env: impl IntoIterator<Item = (K, V)>,
    ) -> Client {
        let (program, args) = argv.split_first().expect("spawn needs a program");
        let name = Path::new(program).file_name().unwrap().to_string_lossy().into_owned();
        let log_path = unique_path(&self.dirs.logs, &name, "log");
        let log = OpenOptions::new().create(true).append(true).open(&log_path).unwrap();
        let mut env = self.env_map();
        for (key, value) in extra_env {
            env.insert(key.as_ref().to_owned(), value.as_ref().to_owned());
        }
        let program_path = if program.contains('/') {
            PathBuf::from(program)
        } else {
            let profile = profile_dir().join(program);
            if profile.exists() {
                profile
            } else {
                PathBuf::from(program)
            }
        };
        let mut child = Command::new(&program_path)
            .args(args)
            .env_clear()
            .envs(&env)
            .current_dir(&self.dirs.home)
            .stdin(Stdio::piped())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap_or_else(|err| panic!("cannot start {program}: {err}"));
        let stdin = child.stdin.take();
        Client {
            child,
            name,
            log: log_path,
            stdin,
        }
    }

    /// Starts `e2e-solid-window` painting `rgb` with the app id `app_id` (also its title).
    pub fn solid_window(&self, app_id: &str, rgb: [u8; 3]) -> Client {
        self.solid_window_with(app_id, rgb, &[])
    }

    /// [`Session::solid_window`] with more of its options (`--size 400x300`, `--fullscreen`).
    pub fn solid_window_with(&self, app_id: &str, rgb: [u8; 3], options: &[&str]) -> Client {
        let colour = Rgb(rgb[0], rgb[1], rgb[2]).hex();
        let mut argv = vec![
            "e2e-solid-window",
            "--app-id",
            app_id,
            "--title",
            app_id,
            "--colour",
            &colour,
        ];
        argv.extend_from_slice(options);
        self.spawn(&argv)
    }

    /// The IPC. Panics when Skarn serves none (see [`Session::require_ipc`]).
    pub fn ipc(&self) -> &Ipc {
        self.ipc.as_ref().expect("Skarn serves no IPC socket")
    }

    /// The IPC, or the skip of a scenario that needs it (contract A25).
    pub fn require_ipc(&self) -> Result<&Ipc, Skip> {
        self.ipc
            .as_ref()
            .ok_or_else(|| tools::skip("ipc: Skarn serves no IPC socket"))
    }

    /// The test socket.
    pub fn ctl(&self) -> &TestCtl {
        self.ctl.as_ref().expect("the session has no test socket")
    }

    /// Waits until a window matches (polling the IPC's `windows`).
    pub fn wait_window(&self, pred: impl Fn(&Window) -> bool) -> Window {
        self.ipc().wait_window(pred, PATIENCE)
    }

    /// Waits until every output went quiet.
    pub fn wait_idle(&self) {
        self.ctl().wait_idle();
    }

    /// What `output` shows (the pointer and overlays included), whole or `rect` of it
    /// (logical). The PNG is kept among the session's artefacts.
    pub fn readback(&self, output: &str, rect: Option<LogicalRect>) -> Image {
        let path = {
            let mut count = self.readbacks.lock().unwrap();
            *count += 1;
            let dir = self.dirs.path().join("readbacks");
            fs::create_dir_all(&dir).unwrap();
            dir.join(format!("{:04}-{output}.png", *count))
        };
        self.ctl().readback(output, &path, rect);
        Image::load(&path).unwrap_or_else(|err| panic!("{err}"))
    }

    /// A native still of `output` (Skarn's screenshot, overlays excluded), taken through the
    /// session's generated bind for it (contract A32).
    pub fn still(&self, output: &str) -> Image {
        let n = self
            .outputs
            .iter()
            .position(|name| name == output)
            .unwrap_or_else(|| panic!("no output {output} in the session"));
        assert!(n < 9, "stills are bound for the first nine outputs only");
        let dir = self.dirs.pictures.join("stills");
        let before = pngs(&dir);
        self.ctl().tap(&still_chord(n));
        let path = crate::wait_until("the still's PNG", PATIENCE, || {
            pngs(&dir).into_iter().find(|path| !before.contains(path))
        });
        crate::wait_until("a complete still", PATIENCE, || Image::load(&path).ok())
    }

    /// `qs -c skarn ipc call <target> <function> <args…>`: what it printed.
    pub fn qs_call(&self, target: &str, function: &str, args: &[&str]) -> String {
        quickshell::call(&self.env_map(), target, function, args)
            .unwrap_or_else(|err| panic!("qs ipc call {target} {function}: {err}\n{}", self.qs_log()))
    }

    /// The port's state (`qs_call("debug", "state")`) as JSON.
    pub fn qs_state(&self) -> Value {
        let text = self.qs_call("debug", "state", &[]);
        serde_json::from_str(&text).unwrap_or_else(|err| panic!("debug.state is not JSON ({err}): {text}"))
    }

    /// Moves the pointer to (0, 0): no bar and no toasts there.
    pub fn park_pointer(&self) {
        self.ctl().pointer_move(0.0, 0.0);
    }

    /// Waits for Skarn to exit by itself (the exit bind, `exit` over the IPC).
    pub fn wait_skarn_exit(&self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.skarn.lock().unwrap().try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Skarn and every process it started, by process id (from `/proc`).
    pub fn process_tree(&self) -> Vec<u32> {
        descendants(self.pid)
    }

    /// Fails the test when validation is on and Skarn's log has a validation error or hazard.
    /// Runs on drop; a test may call it earlier.
    pub fn check_validation(&self) {
        if !self.validation || self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        let log = self.log();
        let failures = validation_failures(&log);
        if !failures.is_empty() {
            panic!(
                "Skarn's log has {} validation error(s) or hazard(s):\n{}",
                failures.len(),
                failures.join("\n")
            );
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop_qs();
        // What Skarn started (startup commands, XWayland, the portal) goes with it: Skarn does
        // not take its children down when it exits.
        let mut skarn = self.skarn.lock().unwrap_or_else(|p| p.into_inner());
        let root = skarn.id();
        let children: Vec<u32> = descendants(root).into_iter().filter(|&pid| pid != root).collect();
        if skarn.try_wait().ok().flatten().is_none() {
            let _ = rustix::process::kill_process(
                rustix::process::Pid::from_raw(skarn.id() as i32).unwrap(),
                rustix::process::Signal::TERM,
            );
            let deadline = Instant::now() + TERM_GRACE;
            while skarn.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = skarn.kill();
            let _ = skarn.wait();
        }
        drop(skarn);
        kill_and_wait(&children);
        // Then whatever of the session still runs, wherever it was reparented to: what `qs`
        // started detached (`wl-copy`), a client's own children (`cliphist store` under
        // `wl-paste --watch`). Each has the session's `XDG_RUNTIME_DIR`, and one still running
        // while the directory is removed recreates what it writes to (the clipboard listing's
        // cache directory, `cliphist`'s database, `run/pulse`), leaving a partial session
        // directory behind after a passing test.
        kill_and_wait(&session_processes(&self.dirs.run));
        // Checked after Skarn stopped, so the log is complete.
        let failed = std::thread::panicking() || {
            let check = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.check_validation()));
            check.is_err()
        };
        let keep = failed || std::env::var_os("SKARN_E2E_KEEP").is_some_and(|v| v == "1");
        if keep {
            self.dirs.keep();
            eprintln!(
                "skarn-e2e: the session's directory is kept: {}",
                self.dirs.path().display()
            );
        }
        if failed && !std::thread::panicking() {
            panic!("the session failed its validation check (see above)");
        }
    }
}

/// XWayland's display in a log line `xwayland ready display=":1"` (quoted or not).
fn x_display_in(log: &str) -> Option<String> {
    let line = log.lines().find(|line| line.contains("xwayland ready"))?;
    let rest = &line[line.find("display=")? + "display=".len()..];
    let name: String = rest
        .trim_start_matches('"')
        .chars()
        .take_while(|c| *c == ':' || c.is_ascii_digit())
        .collect();
    (name.len() > 1).then_some(name)
}

/// The PNG files in `dir`.
fn pngs(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.extension() == Some(OsStr::new("png")))
                .collect()
        })
        .unwrap_or_default()
}

/// `dir/name.ext`, or `dir/name-2.ext`, … when it exists.
fn unique_path(dir: &Path, name: &str, ext: &str) -> PathBuf {
    let mut path = dir.join(format!("{name}.{ext}"));
    let mut n = 2;
    while path.exists() {
        path = dir.join(format!("{name}-{n}.{ext}"));
        n += 1;
    }
    path
}

/// `pid` and its descendants.
fn descendants(pid: u32) -> Vec<u32> {
    assert!(pid > 1, "no process tree of pid {pid}");
    let parents: Vec<(u32, u32)> = fs::read_dir("/proc")
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
                .filter_map(|child| Some((child, parent_of(child)?)))
                .collect()
        })
        .unwrap_or_default();
    let mut out = vec![pid];
    let mut i = 0;
    while i < out.len() {
        let parent = out[i];
        out.extend(parents.iter().filter(|(_, p)| *p == parent).map(|(c, _)| *c));
        i += 1;
    }
    out
}

/// The processes whose `XDG_RUNTIME_DIR` is `run`: every process of a session has the session's
/// (the environment is built from nothing, [`dirs::base_env`]), the private bus included.
fn session_processes(run: &Path) -> Vec<u32> {
    let me = std::process::id();
    fs::read_dir("/proc")
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<u32>().ok())
                .filter(|&pid| pid != me)
                .filter(|&pid| {
                    environ(pid).is_some_and(|env| env.get(OsStr::new("XDG_RUNTIME_DIR")).map(Path::new) == Some(run))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Kills `pids` (SIGKILL) and waits, at most 2 s, until each is gone or a zombie, so none of
/// them writes anything afterwards.
fn kill_and_wait(pids: &[u32]) {
    for &pid in pids {
        if let Some(pid) = rustix::process::Pid::from_raw(pid as i32) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while pids.iter().any(|&pid| running(pid)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether `pid` exists and is not a zombie (state `Z`, or `X` while it is being reaped).
fn running(pid: u32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let state = stat
        .rfind(')')
        .and_then(|end| stat[end + 1..].split_whitespace().next())
        .unwrap_or("X");
    !matches!(state, "Z" | "X")
}

/// The parent of `pid` (field 4 of `/proc/<pid>/stat`, after the parenthesised name).
fn parent_of(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..].split_whitespace().nth(1)?.parse().ok()
}

/// The environment of process `pid` (`/proc/<pid>/environ`); `None` when it is gone.
pub fn environ(pid: u32) -> Option<Env> {
    let bytes = fs::read(format!("/proc/{pid}/environ")).ok()?;
    use std::os::unix::ffi::OsStrExt;
    Some(
        bytes
            .split(|&b| b == 0)
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| {
                let eq = entry.iter().position(|&b| b == b'=')?;
                Some((
                    OsStr::from_bytes(&entry[..eq]).to_owned(),
                    OsStr::from_bytes(&entry[eq + 1..]).to_owned(),
                ))
            })
            .collect(),
    )
}

/// A process a test started in the session. Killed (SIGKILL) when dropped.
pub struct Client {
    child: Child,
    name: String,
    log: PathBuf,
    stdin: Option<ChildStdin>,
}

impl Client {
    /// The process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The program's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Its log's path (stdout and stderr).
    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// Its output so far.
    pub fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// The JSON lines it printed so far (the probes' and clients' reports).
    pub fn json_lines(&self) -> Vec<Value> {
        json_lines(&self.log())
    }

    /// Waits for a JSON line matching `pred`.
    pub fn wait_json(&self, pred: impl Fn(&Value) -> bool) -> Value {
        crate::wait_until(&format!("a matching line from {}", self.name), PATIENCE, || {
            self.json_lines().into_iter().find(|line| pred(line))
        })
    }

    /// Writes a line to its stdin.
    pub fn send_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("the client's stdin is closed");
        writeln!(stdin, "{line}").and_then(|()| stdin.flush()).unwrap();
    }

    /// Whether it still runs.
    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_none()
    }

    /// Waits for it to exit.
    pub fn wait_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Asks it to stop (SIGTERM), killing it after 3 s.
    pub fn terminate(&mut self) {
        if !self.is_running() {
            return;
        }
        if let Some(pid) = rustix::process::Pid::from_raw(self.child.id() as i32) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::TERM);
        }
        if self.wait_exit(TERM_GRACE).is_none() {
            self.kill();
        }
    }

    /// Kills it (SIGKILL) and reaps it.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The lines of `text` that are JSON objects.
pub fn json_lines(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|line| line.starts_with('{'))
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builder() -> SessionBuilder {
        SessionBuilder::new()
            .output("HEADLESS-2", 1920, 1080, 60)
            .config("[general]\nstartup = [\"true\"]\n[outputs.HEADLESS-2]\ntransform = \"90\"\n")
            .config("[general]\nkeyboard_layout = \"se\"\n")
            .bind("Super+T", r#"{ spawn = "kitty" }"#)
            .bind("Super+Q", r#""close-window""#)
    }

    /// Without `SKARN_E2E=1` (a plain `cargo test --workspace`), a session is a skip that starts
    /// nothing (contract A32).
    #[test]
    fn sessions_start_only_behind_the_gate() {
        if crate::gate_open(std::env::var_os(crate::GATE).as_deref()) {
            return;
        }
        // The gate is the first thing `start` checks, before any binary, directory or process.
        match SessionBuilder::new().quickshell().portal().start() {
            Err(Skip(reason)) => assert_eq!(reason, "gated"),
            Ok(_) => panic!("a session started without {}=1", crate::GATE),
        }
    }

    #[test]
    fn the_config_merges_snippets_over_the_harness_settings() {
        let text = builder().config_text(Path::new("/tmp/p"));
        let config: toml::Table = toml::from_str(&text).unwrap();
        let general = config["general"].as_table().unwrap();
        assert_eq!(general["export_environment"].as_bool(), Some(false));
        assert_eq!(general["keyboard_layout"].as_str(), Some("se"), "a snippet wins");
        assert_eq!(general["portal"].as_bool(), Some(false));
        assert_eq!(general["xwayland"].as_bool(), Some(false));
        assert_eq!(general["startup"].as_array().unwrap().len(), 1);
        let outputs = config["outputs"].as_table().unwrap();
        assert_eq!(outputs["HEADLESS-1"]["scale"].as_float(), Some(1.5));
        assert_eq!(outputs["HEADLESS-2"]["transform"].as_str(), Some("90"));
        assert!(outputs["HEADLESS-2"].get("scale").is_none());
        assert_eq!(
            config["screenshot"]["path"].as_str(),
            Some("/tmp/p/stills/still-%Y%m%d-%H%M%S.png")
        );
        let binds = config["binds"].as_table().unwrap();
        assert_eq!(binds["Super+T"]["spawn"].as_str(), Some("kitty"));
        assert_eq!(binds["Super+Q"].as_str(), Some("close-window"));
        let still = &binds["Super+Ctrl+Alt+Shift+2"]["screenshot"];
        assert_eq!(still["target"]["output"].as_str(), Some("HEADLESS-2"));
        assert_eq!(still["clipboard"].as_bool(), Some(false));
        assert_eq!(still["notify"].as_bool(), Some(false));
        assert!(binds.contains_key("Super+Ctrl+Alt+Shift+1"));
    }

    #[test]
    #[should_panic(expected = "SessionBuilder::bind")]
    fn a_snippet_may_not_bring_binds() {
        SessionBuilder::new()
            .config("[binds]\n\"Super+X\" = \"exit\"\n")
            .config_text(Path::new("/tmp"));
    }

    #[test]
    fn output_arguments() {
        let builder = SessionBuilder::new()
            .hdr_output("HDR-1", 2560, 1440, 144)
            .scale("HDR-1", 2.0);
        let args: Vec<String> = builder.outputs.iter().map(OutputSpec::arg).collect();
        assert_eq!(args, ["HEADLESS-1=3840x2160@60", "HDR-1=2560x1440@144,hdr"]);
        assert_eq!(builder.outputs[1].scale, Some(2.0));
        assert!(SessionBuilder::new().no_outputs().outputs.is_empty());
    }

    #[test]
    fn the_x_display_is_read_from_the_log() {
        assert_eq!(
            x_display_in("x\n2026 INFO skarn::xwayland: xwayland ready display=\":12\"\n"),
            Some(":12".into())
        );
        assert_eq!(x_display_in("xwayland ready display=:3 extra"), Some(":3".into()));
        assert_eq!(x_display_in("xwayland starting"), None);
    }

    #[test]
    fn validation_failures_are_found() {
        let log =
            "ok\nERROR Validation Error: [ VUID-vkCmdDraw-None-08600 ] x\nWARN SYNC-HAZARD-WRITE-AFTER-READ\nfine";
        assert_eq!(validation_failures(log).len(), 2);
        assert!(validation_failures("INFO enabling VK_LAYER_KHRONOS_validation").is_empty());
    }

    #[test]
    fn the_stale_guard_finds_the_newest_source() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/b")).unwrap();
        fs::write(dir.path().join("a/old"), "").unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(dir.path().join("a/b/new"), "").unwrap();
        let (_, newest) = newest_file(dir.path()).unwrap();
        assert_eq!(newest, dir.path().join("a/b/new"));
        assert!(newest_file(&dir.path().join("missing")).is_none());
    }

    #[test]
    fn process_trees_and_environments_come_from_proc() {
        let me = std::process::id();
        let mut child = Command::new("sleep")
            .arg("5")
            .env_clear()
            .env("SKARN_E2E_MARK", "1")
            .spawn()
            .unwrap();
        assert!(descendants(me).contains(&child.id()));
        let env = environ(child.id()).unwrap();
        assert_eq!(env.get(OsStr::new("SKARN_E2E_MARK")).unwrap(), "1");
        assert_eq!(env.len(), 1);
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_session_s_processes_are_found_by_their_runtime_directory_and_killed() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let spawn = |run: &Path| {
            Command::new("sleep")
                .arg("30")
                .env_clear()
                .env("XDG_RUNTIME_DIR", run)
                .spawn()
                .unwrap()
        };
        let mut ours = spawn(dir.path());
        let mut theirs = spawn(other.path());
        let found = session_processes(dir.path());
        assert_eq!(found, vec![ours.id()]);
        assert!(running(ours.id()));
        kill_and_wait(&found);
        // Killed: a zombie until reaped, which counts as gone.
        assert!(!running(ours.id()));
        assert!(running(theirs.id()), "another session's process was killed");
        ours.wait().unwrap();
        theirs.kill().unwrap();
        theirs.wait().unwrap();
        assert!(!running(ours.id()));
    }

    #[test]
    fn json_lines_skip_other_output() {
        let lines = json_lines("warning: x\n{\"event\":\"locked\"}\n{broken\n{\"a\":1}\n");
        assert_eq!(
            lines,
            vec![serde_json::json!({"event": "locked"}), serde_json::json!({"a": 1})]
        );
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("qs.log"), "").unwrap();
        assert_eq!(unique_path(dir.path(), "qs", "log"), dir.path().join("qs-2.log"));
        assert_eq!(unique_path(dir.path(), "skarn", "log"), dir.path().join("skarn.log"));
    }
}
