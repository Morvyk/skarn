//! The headless backend: `skarn --headless`, the shipped binary with offscreen outputs instead of
//! KMS, for the end-to-end tests (04 §4.2).
//!
//! ```text
//! skarn --headless [--output NAME=WxH[@HZ][,hdr][,gpu2|gpu2-copy]]... [--render-node PATH]
//!                  [--socket NAME] [--test-socket PATH] [--ready-fd FD]
//! ```
//!
//! [`run`] renders on one DRM render node and never opens libseat, udev or libinput: every
//! output is a [`HeadlessSink`] (an offscreen target) on a [`Device`] of the render node without
//! KMS, keyed by synthetic CRTC handles (`0xE000_0001 + n`), so the frame loop, the captures and
//! the colour bookkeeping, which are keyed by `(node, crtc)`, run unchanged. A timer of one frame
//! stands in for the vblank ([`crate::backend::surface`]); an idle output renders nothing, as on
//! KMS.
//!
//! Tests must never reach the session they run from, so headless Skarn never exports the session
//! environment (`[general] export_environment` is forced off, [`without_export`]), tells the
//! portal not to restart the user's portal frontends (`SKARN_PORTAL_NO_XDP_RESTART=1`) and
//! treats a configuration that does not parse as fatal (exit 3) rather than falling back on the
//! defaults a test did not ask for.
//!
//! Once the outputs are mapped, the globals created, XWayland started (if configured) and the
//! startup gate armed, one line of JSON goes to `--ready-fd` ([`ready_line`]), which is then
//! closed.
//!
//! Exit codes: 0 on the `exit` bind, SIGTERM or SIGINT; 1 fatal initialisation (render node,
//! Vulkan, socket, `$XDG_RUNTIME_DIR`) or a lost GPU; 2 usage; 3 configuration error.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    io::Write,
    os::{
        fd::{BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    process::ExitCode,
};

use smithay::{
    backend::{
        allocator::{format::FormatSet, Modifier},
        drm::{compositor::FrameFlags, DrmDeviceFd, DrmNode, NodeType, VrrSupport},
    },
    output::{Mode as WlMode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::EventLoop,
        drm::control::{self, connector, crtc},
        rustix,
        wayland_server::Display,
    },
    utils::{DeviceFd, Logical, Point, Transform},
};
use tracing::{debug, error, info, warn};

use super::{
    apply::{parse_scale, parse_transform},
    device::{map_new_output, Device, OutputId},
    finish_startup,
    hdr::OutputColor,
    init_render_globals, main_loop,
    scanner::{HdrCapabilities, OutputIdentity},
    sink::{HeadlessSink, OutputSink, RemoteSink, HEADLESS_HDR_FORMATS, HEADLESS_SDR_FORMATS},
    surface::SurfaceData,
    vrr::{VrrMode, VrrState},
    Backend, Options,
};
use crate::{
    config::GeneralConfig,
    cursor::Cursor,
    render::{VulkanError, VulkanRenderer},
    state::Skarn,
};

/// The output made when no `--output` is given.
const DEFAULT_OUTPUT: &str = "HEADLESS-1=1920x1080@60";
/// Bounds of an output's width and height, pixels.
pub(crate) const SIZE_RANGE: std::ops::RangeInclusive<i32> = 64..=16384;
/// Bounds of an output's refresh rate, Hz.
const REFRESH_RANGE: std::ops::RangeInclusive<f64> = 1.0..=500.0;
/// [`REFRESH_RANGE`] in mHz, for the test socket's `output-add`.
pub(crate) const REFRESH_MHZ_RANGE: std::ops::RangeInclusive<i32> = 1_000..=500_000;
/// The longest output name.
const MAX_NAME_LEN: usize = 32;
/// The first synthetic CRTC handle; output `n` (from 0, never reused) gets this plus `n`.
const CRTC_BASE: u32 = 0xE000_0001;
/// The first synthetic connector handle, as [`CRTC_BASE`].
const CONNECTOR_BASE: u32 = 0xE100_0001;
/// The pixel density headless outputs claim, for their physical size.
const DPI: f64 = 96.0;
/// What a `,hdr` output claims to be able to show, cd/m²: peak, frame average, minimum.
const HDR_LUMINANCE: (f32, f32, f32) = (1000.0, 400.0, 0.0005);

/// The usage line, for `--help` and usage errors.
pub const USAGE: &str = "skarn --headless [--output NAME=WxH[@HZ][,hdr][,gpu2|gpu2-copy]]... [--render-node PATH] [--socket NAME] \
                         [--test-socket PATH] [--ready-fd FD]";

/// The GPU a headless output is an output of.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeadlessGpu {
    /// The one Skarn composes on, as every output of a machine with one GPU is.
    #[default]
    Composing,
    /// A second one (`gpu2`): a second renderer on the same render node, which stands in for
    /// the GPU of a second card. Skarn composes the output's frames on the first and brings
    /// them over as it does between two cards ([`super::transfer`]): in a dma-buf, or through
    /// memory with `copy` (`gpu2-copy`), which is what two cards without a layout in common do.
    Second { copy: bool },
}

/// One `--output NAME=WxH[@HZ][,hdr][,gpu2|gpu2-copy]`.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadlessOutputSpec {
    /// The output's name (`[A-Za-z0-9-]{1,32}`).
    pub name: String,
    /// The mode's width, pixels.
    pub width: i32,
    /// The mode's height, pixels.
    pub height: i32,
    /// The mode's refresh rate, mHz.
    pub refresh_mhz: i32,
    /// Whether the output claims HDR (PQ, BT.2020) and can switch to it (`hdr = "on" | "auto"`,
    /// `toggle-hdr`).
    pub hdr: bool,
    /// Extra explicitly advertised fixture modes; the first/native mode is preferred.
    pub extra_modes: Vec<WlMode>,
    /// The GPU it is an output of.
    pub gpu: HeadlessGpu,
}

impl HeadlessOutputSpec {
    /// Parses `NAME=WxH[@HZ][,hdr]`; the refresh rate defaults to 60 Hz.
    pub fn parse(spec: &str) -> Result<HeadlessOutputSpec, String> {
        let bad = |why: &str| format!("bad output {spec:?}: {why} (expected NAME=WxH[@HZ][,hdr])");
        let (name, rest) = spec.split_once('=').ok_or_else(|| bad("no '='"))?;
        if !valid_name(name) {
            return Err(bad(&format!(
                "the name must be 1 to {MAX_NAME_LEN} of A-Z, a-z, 0-9 and '-'"
            )));
        }
        let mut parts = rest.split(',');
        let mode = parts.next().unwrap_or_default();
        let mut hdr = false;
        let mut gpu = HeadlessGpu::Composing;
        let mut extra_modes = Vec::new();
        for flag in parts {
            if flag == "hdr" && !hdr { hdr = true; }
            else if matches!(flag, "gpu2" | "gpu2-copy") && gpu == HeadlessGpu::Composing {
                gpu = HeadlessGpu::Second { copy: flag == "gpu2-copy" };
            }
            else if let Some(modes) = flag.strip_prefix("modes=") {
                if !extra_modes.is_empty() { return Err(bad("duplicate mode list")); }
                for mode in modes.split(';') {
                    if extra_modes.len() >= 16 { return Err(bad("at most 16 extra modes")); }
                    extra_modes.push(Self::parse(&format!("mode={mode}"))?.mode());
                }
            } else { return Err(bad(&format!("unknown flag {flag:?}"))); }
        }
        let (size, refresh) = match mode.split_once('@') {
            Some((size, refresh)) => (size, Some(refresh)),
            None => (mode, None),
        };
        let (width, height) = size.split_once('x').ok_or_else(|| bad("no 'x' in the size"))?;
        let dimension = |text: &str| {
            text.parse::<i32>()
                .ok()
                .filter(|value| SIZE_RANGE.contains(value))
                .ok_or_else(|| bad(&format!("sizes are {}…{} pixels", SIZE_RANGE.start(), SIZE_RANGE.end())))
        };
        let (width, height) = (dimension(width)?, dimension(height)?);
        let refresh_mhz = match refresh {
            None => 60_000,
            Some(text) => text
                .parse::<f64>()
                .ok()
                .filter(|hz| REFRESH_RANGE.contains(hz))
                .map(|hz| (hz * 1000.0).round() as i32)
                .ok_or_else(|| {
                    bad(&format!(
                        "refresh rates are {}…{} Hz",
                        REFRESH_RANGE.start(),
                        REFRESH_RANGE.end()
                    ))
                })?,
        };
        Ok(HeadlessOutputSpec {
            name: name.to_owned(),
            width,
            height,
            refresh_mhz,
            hdr,
            extra_modes,
            gpu,
        })
    }

    pub(crate) fn modes(&self) -> Vec<WlMode> {
        let mut modes = vec![self.mode()];
        for mode in &self.extra_modes { if !modes.contains(mode) { modes.push(*mode); } }
        modes
    }

    pub(crate) fn selected_mode(&self, requested: Option<&str>) -> Option<WlMode> {
        let modes = self.modes();
        let candidates: Vec<_> = modes.iter().enumerate().map(|(index, mode)| super::apply::ModeCandidate {
            width: mode.size.w as u16, height: mode.size.h as u16, refresh_mhz: mode.refresh, preferred: index == 0,
        }).collect();
        let spec = match requested { Some(value) => Some(super::apply::parse_mode_spec(value)?), None => None };
        super::apply::pick_mode(&candidates, spec.as_ref()).map(|index| modes[index])
    }

    /// The output's preferred/native mode.
    pub fn mode(&self) -> WlMode {
        WlMode {
            size: (self.width, self.height).into(),
            refresh: self.refresh_mhz,
        }
    }
}

/// Whether `name` may name a headless output: `[A-Za-z0-9-]{1,32}`.
pub(crate) fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.len()) && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// The command line of `skarn --headless`.
#[derive(Clone, Debug, PartialEq)]
pub struct HeadlessOptions {
    /// The outputs, in order (laid out left to right unless the config places them).
    pub outputs: Vec<HeadlessOutputSpec>,
    /// `--render-node`: else `$SKARN_DRM_DEVICE`, else the first usable `/dev/dri/renderD*`.
    pub render_node: Option<PathBuf>,
    /// `--socket`: the Wayland socket's name in `$XDG_RUNTIME_DIR`.
    pub socket: Option<String>,
    /// `--test-socket`: the absolute path of the test control socket (S1.TEST.4).
    pub test_socket: Option<PathBuf>,
    /// `--ready-fd`: an inherited descriptor that gets the ready line.
    pub ready_fd: Option<RawFd>,
}

impl HeadlessOptions {
    /// Parses the arguments after `--headless`. Options take their value as the next argument
    /// or after `=`; the error is a usage error (exit 2).
    pub fn parse(args: &[String]) -> Result<HeadlessOptions, String> {
        let mut options = HeadlessOptions {
            outputs: Vec::new(),
            render_node: None,
            socket: None,
            test_socket: None,
            ready_fd: None,
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
                _ => (arg.as_str(), None),
            };
            let mut value = || {
                inline
                    .clone()
                    .or_else(|| args.next().cloned())
                    .ok_or_else(|| format!("{flag} needs a value"))
            };
            let once = |set: bool| {
                if set {
                    Err(format!("{flag} is given twice"))
                } else {
                    Ok(())
                }
            };
            match flag {
                "--output" => options.outputs.push(HeadlessOutputSpec::parse(&value()?)?),
                "--render-node" => {
                    once(options.render_node.is_some())?;
                    options.render_node = Some(PathBuf::from(value()?));
                }
                "--socket" => {
                    once(options.socket.is_some())?;
                    let name = value()?;
                    if name.is_empty() || name.contains('/') {
                        return Err(format!("bad socket name {name:?}: a file name in $XDG_RUNTIME_DIR"));
                    }
                    options.socket = Some(name);
                }
                "--test-socket" => {
                    once(options.test_socket.is_some())?;
                    let path = PathBuf::from(value()?);
                    if !path.is_absolute() {
                        return Err(format!("the test socket's path must be absolute: {}", path.display()));
                    }
                    options.test_socket = Some(path);
                }
                "--ready-fd" => {
                    once(options.ready_fd.is_some())?;
                    let text = value()?;
                    let fd = text
                        .parse::<RawFd>()
                        .ok()
                        .filter(|fd| *fd >= 0)
                        .ok_or_else(|| format!("bad --ready-fd {text:?}: a file descriptor number"))?;
                    options.ready_fd = Some(fd);
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        if options.outputs.is_empty() {
            options.outputs.push(HeadlessOutputSpec::parse(DEFAULT_OUTPUT)?);
        }
        let mut names = HashSet::new();
        if let Some(twice) = options.outputs.iter().find(|spec| !names.insert(spec.name.as_str())) {
            return Err(format!("two outputs are named {}", twice.name));
        }
        Ok(options)
    }
}

/// What the headless backend keeps beside the outputs ([`Backend::headless`]).
#[derive(Debug)]
pub struct HeadlessState {
    /// Physically present virtual connectors, including those disabled by configuration.
    pub(crate) connectors: Vec<HeadlessOutputSpec>,
    /// The render node everything is rendered on; the outputs' device.
    pub render_node: DrmNode,
    /// The device of the outputs of a second GPU ([`HeadlessGpu::Second`]), once there is one:
    /// a second renderer on the same render node, under the GPU's other node.
    pub second: Option<DrmNode>,
    /// The index of the next output's synthetic handles; never reused, so a late timer of a
    /// removed output cannot reach a new one.
    next_index: u32,
    /// `--test-socket`.
    pub test_socket: Option<PathBuf>,
    /// The test control socket while it is served ([`super::testctl`]).
    pub testctl: Option<super::testctl::TestCtl>,
}

/// Why `skarn --headless` did not run or ended badly, by exit code.
#[derive(Debug)]
pub enum HeadlessError {
    /// Initialisation failed or the GPU was lost (exit 1).
    Fatal(String),
    /// The command line is wrong (exit 2).
    Usage(String),
    /// The configuration does not parse (exit 3).
    Config(String),
}

impl HeadlessError {
    /// The process's exit code for this error.
    pub fn exit_code(&self) -> u8 {
        match self {
            HeadlessError::Fatal(_) => 1,
            HeadlessError::Usage(_) => 2,
            HeadlessError::Config(_) => 3,
        }
    }
}

impl fmt::Display for HeadlessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HeadlessError::Fatal(message) | HeadlessError::Usage(message) | HeadlessError::Config(message) => {
                f.write_str(message)
            }
        }
    }
}

/// Errors of [`Skarn::add_headless_output`] and [`Skarn::remove_headless_output`].
#[derive(Debug, thiserror::Error)]
pub enum HeadlessOutputError {
    /// Not running headless.
    #[error("Skarn is not running headless")]
    NotHeadless,
    /// An output of that name exists.
    #[error("an output named {0} exists already")]
    Exists(String),
    /// No headless output of that name exists.
    #[error("no headless output named {0}")]
    NoSuchOutput(String),
    /// The offscreen target could not be created.
    #[error("cannot create the render target of {0}: {1}")]
    Target(String, VulkanError),
}

/// `skarn --headless ARGS…`: runs until the exit bind or a stop signal and returns the exit
/// code (errors are logged and printed).
pub fn main(args: &[String]) -> ExitCode {
    let result = HeadlessOptions::parse(args).map_err(HeadlessError::Usage).and_then(run);
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!("skarn --headless: {err}");
            if matches!(err, HeadlessError::Usage(_)) {
                eprintln!("usage: {USAGE}");
            }
            ExitCode::from(err.exit_code())
        }
    }
}

/// Runs the compositor on offscreen outputs until it exits.
pub fn run(options: HeadlessOptions) -> Result<(), HeadlessError> {
    // First, so that nothing Skarn starts inherits it.
    let ready = options
        .ready_fd
        .map(take_ready_fd)
        .transpose()
        .map_err(HeadlessError::Usage)?;
    check_runtime_dir().map_err(HeadlessError::Fatal)?;
    // Before the portal's child is started: it inherits the process environment, and Skarn's
    // exit reads it too (`crate::portal::shared_env`).
    std::env::set_var(crate::portal::shared_env::NO_RESTART_ENV, "1");

    let config_path = crate::config::config_path();
    let mut config = crate::config::load(&config_path).map_err(HeadlessError::Config)?;
    info!(path = %config_path.display(), "config loaded");
    if config.general.export_environment {
        info!("headless: [general] export_environment is ignored, nothing is exported");
        config.general = without_export(&config.general);
    }

    let (render_node, renderer) = select_render_node(options.render_node.as_deref()).map_err(HeadlessError::Fatal)?;
    info!(%render_node, "headless: rendering on this node");

    let mut event_loop: EventLoop<'static, Skarn> =
        EventLoop::try_new().map_err(|err| HeadlessError::Fatal(format!("cannot create the event loop: {err}")))?;
    let display: Display<Skarn> =
        Display::new().map_err(|err| HeadlessError::Fatal(format!("cannot create the display: {err}")))?;
    let options_env = Options::from_env();
    debug!(options = ?options_env, "backend options");
    let cursor_selection = crate::config::cursor_selection(&config.general);
    let backend = Backend {
        session: None,
        primary_gpu: render_node,
        primary_node: render_node,
        devices: HashMap::new(),
        leasing: HashMap::new(),
        cursor: Cursor::load_theme(cursor_selection.0.as_deref(), cursor_selection.1),
        keyboards: Vec::new(),
        pointers: Vec::new(),
        absolutes: Vec::new(),
        options: options_env,
        headless: Some(HeadlessState {
            connectors: Vec::new(),
            render_node,
            second: None,
            next_index: 0,
            test_socket: options.test_socket.clone(),
            testctl: None,
        }),
        output_overrides: Default::default(),
        fatal: None,
    };

    let mut state = Skarn::with_socket(display, &mut event_loop, backend, options.socket.as_deref())
        .map_err(|err| HeadlessError::Fatal(format!("cannot listen on the wayland socket: {err}")))?;
    // Before the outputs, which take their `[outputs.NAME]` from it.
    state.config = config.clone();
    (state.binds, state.switcher_binds) = crate::config::compile_all_binds(&config);
    state.cursor_selection = cursor_selection;
    // Before anything is started that would outlive a failure here; the loop serves it only
    // once it runs, after the ready line.
    if let Some(path) = &options.test_socket {
        state.start_test_socket(path).map_err(HeadlessError::Fatal)?;
    }

    add_render_device(&mut state, render_node, renderer);
    let syncobj_fd = open_render_node(render_node).map_err(HeadlessError::Fatal)?;
    init_render_globals(&mut state, syncobj_fd).map_err(|err| HeadlessError::Fatal(err.to_string()))?;

    let mut outputs = Vec::new();
    for spec in &options.outputs {
        match state.add_headless_output(spec) {
            Ok(Some(output)) => outputs.push(output.name()),
            Ok(None) => {}
            Err(err) => return Err(HeadlessError::Fatal(err.to_string())),
        }
    }

    finish_startup(&mut state, &event_loop, &config);

    if let Some(ready) = ready {
        let ipc_socket = state.ipc.path().map(Path::to_path_buf);
        let line = ready_line(
            &state.socket_name,
            options.test_socket.as_deref(),
            ipc_socket.as_deref(),
            &outputs,
            std::process::id(),
        );
        write_ready(ready, &line);
    }

    main_loop(state, event_loop).map_err(HeadlessError::Fatal)
}

/// `general` with `export_environment` off: what headless Skarn applies instead of a config
/// that asks for the export.
pub fn without_export(general: &GeneralConfig) -> GeneralConfig {
    GeneralConfig {
        export_environment: false,
        ..general.clone()
    }
}

/// The ready line: `{"wayland_display":…,"test_socket":…|null,"ipc_socket":…|null,
/// "outputs":[…],"pid":…}` and a newline.
pub fn ready_line(
    wayland_display: &str,
    test_socket: Option<&Path>,
    ipc_socket: Option<&Path>,
    outputs: &[String],
    pid: u32,
) -> String {
    let path = |path: Option<&Path>| path.map(|path| path.to_string_lossy().into_owned());
    let mut line = serde_json::json!({
        "wayland_display": wayland_display,
        "test_socket": path(test_socket),
        "ipc_socket": path(ipc_socket),
        "outputs": outputs,
        "pid": pid,
    })
    .to_string();
    line.push('\n');
    line
}

/// Takes the inherited `--ready-fd`, so it is closed once written, and keeps it from the
/// processes Skarn starts before then (XWayland, the portal).
fn take_ready_fd(fd: RawFd) -> Result<OwnedFd, String> {
    // SAFETY: `fd` is only looked at here; it is taken over below once it is known to be open.
    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
    let flags = rustix::io::fcntl_getfd(borrowed).map_err(|err| format!("--ready-fd {fd} is not open: {err}"))?;
    rustix::io::fcntl_setfd(borrowed, flags | rustix::io::FdFlags::CLOEXEC)
        .map_err(|err| format!("--ready-fd {fd}: {err}"))?;
    // SAFETY: the descriptor is open, was handed to Skarn for this purpose and nothing else in
    // the process owns it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Writes the ready line to `fd` and closes it. A reader that went away is only logged.
fn write_ready(fd: OwnedFd, line: &str) {
    let mut file = std::fs::File::from(fd);
    match file.write_all(line.as_bytes()) {
        Ok(()) => info!("headless: ready"),
        Err(err) => warn!("cannot write the ready line: {err}"),
    }
}

/// `$XDG_RUNTIME_DIR` must be set, a directory of this user and private (0700): the Wayland,
/// IPC and test sockets go there.
fn check_runtime_dir() -> Result<(), String> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .ok_or("XDG_RUNTIME_DIR is not set to an absolute path")?;
    let metadata = std::fs::metadata(&dir).map_err(|err| format!("XDG_RUNTIME_DIR={}: {err}", dir.display()))?;
    let uid = rustix::process::getuid().as_raw();
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(format!(
            "XDG_RUNTIME_DIR={} must be a directory of this user with mode 0700",
            dir.display()
        ));
    }
    Ok(())
}

/// The render node to use and its renderer: `path`, else `$SKARN_DRM_DEVICE` (its render node),
/// else the first `/dev/dri/renderD*` whose Vulkan device Skarn accepts.
fn select_render_node(path: Option<&Path>) -> Result<(DrmNode, VulkanRenderer), String> {
    let named = match path {
        Some(path) => Some(render_node_at(path, false)?),
        None => match std::env::var_os("SKARN_DRM_DEVICE") {
            Some(path) => Some(render_node_at(Path::new(&path), true)?),
            None => None,
        },
    };
    if let Some(node) = named {
        let renderer = VulkanRenderer::new(&node).map_err(|err| format!("cannot render on {node}: {err}"))?;
        return Ok((node, renderer));
    }
    let mut paths: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .map_err(|err| format!("cannot list /dev/dri: {err}"))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("renderD"))
        })
        .collect();
    paths.sort();
    for path in paths {
        let Ok(node) = DrmNode::from_path(&path) else {
            continue;
        };
        match VulkanRenderer::new(&node) {
            Ok(renderer) => return Ok((node, renderer)),
            Err(err) => info!(path = %path.display(), "not rendering on this node: {err}"),
        }
    }
    Err("no render node with a Vulkan device Skarn can use".into())
}

/// The render node at `path`; a primary node is taken to its render node when `follow` (for
/// `SKARN_DRM_DEVICE`, which KMS reads as a primary node too).
fn render_node_at(path: &Path, follow: bool) -> Result<DrmNode, String> {
    let node = DrmNode::from_path(path).map_err(|err| format!("{} is not a DRM node: {err}", path.display()))?;
    if node.ty() == NodeType::Render {
        return Ok(node);
    }
    if follow {
        if let Some(Ok(render)) = node.node_with_type(NodeType::Render) {
            return Ok(render);
        }
    }
    Err(format!("{} is not a render node", path.display()))
}

/// Opens `node` for the explicit sync global (syncobjs live on any node of the GPU).
pub(super) fn open_render_node(node: DrmNode) -> Result<DrmDeviceFd, String> {
    let path = node.dev_path().ok_or_else(|| format!("{node} has no device path"))?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(&path)
        .map_err(|err| format!("cannot open {}: {err}", path.display()))?;
    Ok(DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file))))
}

/// Records the render node's [`Device`] (no KMS): its renderer, the dma-buf formats clients may
/// use and the capture's render device, as a KMS GPU's setup does.
fn add_render_device(state: &mut Skarn, render_node: DrmNode, renderer: VulkanRenderer) {
    // Explicit modifiers only, as on KMS.
    let dmabuf_formats: FormatSet = renderer
        .client_dmabuf_formats()
        .iter()
        .filter(|format| format.modifier != Modifier::Invalid)
        .copied()
        .collect();
    state.capture.set_render_device(render_node, &renderer.render_formats());
    state.backend.devices.insert(
        render_node,
        Device {
            node: render_node,
            render_node,
            surfaces: HashMap::new(),
            kms: None,
            renderer,
            dmabuf_formats,
        },
    );
}

/// The device of the outputs of a second GPU ([`HeadlessGpu::Second`]), made when the first of
/// them comes: a renderer of its own on the render node, kept under the GPU's other node (its
/// primary one), which is a GPU other than the composing one to everything that asks. It has no
/// outputs of the clients' own: no dma-buf formats, no capture device.
fn second_device(state: &mut Skarn) -> Result<DrmNode, VulkanError> {
    let headless = state
        .backend
        .headless
        .as_ref()
        .ok_or_else(|| VulkanError::Other("not headless".into()))?;
    if let Some(node) = headless.second {
        return Ok(node);
    }
    let render_node = headless.render_node;
    let node = render_node
        .node_with_type(NodeType::Primary)
        .and_then(Result::ok)
        .filter(|node| *node != render_node)
        .ok_or_else(|| VulkanError::Other(format!("{render_node} has no other node to keep a second GPU under")))?;
    let renderer = VulkanRenderer::new(&render_node)?;
    info!(%node, %render_node, "headless: a second renderer stands in for a second GPU");
    state.backend.devices.insert(
        node,
        Device {
            node,
            render_node,
            surfaces: HashMap::new(),
            kms: None,
            renderer,
            dmabuf_formats: FormatSet::default(),
        },
    );
    if let Some(headless) = state.backend.headless.as_mut() {
        headless.second = Some(node);
    }
    Ok(node)
}

/// Makes the backend of a compositor a test built without devices (the seat harness's, which
/// only names a render node) headless on a render node that renders, as [`run`] does: headless
/// outputs can then be added to it, rendered and read back. An error when the machine has no
/// render node Skarn can render on.
#[cfg(test)]
pub(crate) fn headless_for_tests(state: &mut Skarn) -> Result<(), String> {
    let (render_node, renderer) = select_render_node(None)?;
    state.backend.primary_gpu = render_node;
    state.backend.primary_node = render_node;
    state.backend.headless = Some(HeadlessState {
        render_node,
        second: None,
        next_index: 0,
        connectors: Vec::new(),
        test_socket: None,
        testctl: None,
    });
    add_render_device(state, render_node, renderer);
    Ok(())
}

/// The HDR capabilities a headless output claims: none, or for `,hdr` PQ and BT.2020 with
/// [`HDR_LUMINANCE`].
pub(crate) fn hdr_capabilities(hdr: bool) -> HdrCapabilities {
    if !hdr {
        return HdrCapabilities::default();
    }
    let (peak, average, minimum) = HDR_LUMINANCE;
    HdrCapabilities {
        pq: true,
        hlg: false,
        bt2020_rgb: true,
        max_luminance: Some(peak),
        max_fall: Some(average),
        min_luminance: Some(minimum),
    }
}

/// The physical size of `pixels` at [`DPI`], millimetres.
fn millimetres(pixels: i32) -> i32 {
    (f64::from(pixels) * 25.4 / DPI).round() as i32
}

impl Skarn {
    /// Creates a headless output from `spec` with its `[outputs.NAME]` (`scale`, `transform`,
    /// `position`, `hdr`, `sdr_white`, `sdr_transfer`, `enabled`; `mode` and `vrr` do not apply):
    /// the `wl_output`, the mapping into the space right of the others unless placed, the
    /// offscreen target, the colour state, and the announcement. `None` when the configuration
    /// disables it.
    pub fn add_headless_output(&mut self, spec: &HeadlessOutputSpec) -> Result<Option<Output>, HeadlessOutputError> {
        let headless = self.backend.headless.as_mut().ok_or(HeadlessOutputError::NotHeadless)?;
        if headless.connectors.iter().any(|entry| entry.name == spec.name) { return Err(HeadlessOutputError::Exists(spec.name.clone())); }
        headless.connectors.push(spec.clone());
        let result = self.create_headless_output(spec);
        self.ipc.notify(skarn_ipc::event::Event::OutputSettingsChanged {});
        if result.is_err() { self.backend.headless.as_mut().unwrap().connectors.retain(|entry| entry.name != spec.name); }
        result
    }

    fn create_headless_output(&mut self, spec: &HeadlessOutputSpec) -> Result<Option<Output>, HeadlessOutputError> {
        let name = spec.name.clone();
        let exists = self.space.outputs().any(|output| output.name() == name)
            || self
                .backend
                .devices
                .values()
                .flat_map(|device| device.surfaces.values())
                .any(|surface| surface.output.name() == name);
        if exists {
            return Err(HeadlessOutputError::Exists(name));
        }
        let config = self.output_config_live(&name);
        if !config.enabled {
            info!(output = name, "headless output disabled by the configuration");
            return Ok(None);
        }
        // A screen of the session, or a mirror of one ([`crate::mirror`]).
        let mirror = self.mirror_source(&name);
        if config.vrr != VrrMode::Off {
            debug!(output = name, "[outputs] vrr does not apply to a headless output");
        }
        // The GPU it is an output of: the composing one, or the stand-in for a second.
        let node = match spec.gpu {
            HeadlessGpu::Composing => self.backend.headless.as_ref().map(|headless| headless.render_node),
            HeadlessGpu::Second { .. } => {
                Some(second_device(self).map_err(|err| HeadlessOutputError::Target(name.clone(), err))?)
            }
        };
        let (Some(headless), Some(node)) = (self.backend.headless.as_mut(), node) else {
            return Err(HeadlessOutputError::NotHeadless);
        };
        let index = headless.next_index;
        headless.next_index += 1;
        let (Some(crtc), Some(connector)) = (
            control::from_u32::<crtc::Handle>(CRTC_BASE + index),
            control::from_u32::<connector::Handle>(CONNECTOR_BASE + index),
        ) else {
            unreachable!("the synthetic handles are not zero");
        };

        let mode = spec.selected_mode(config.mode.as_deref()).unwrap_or_else(|| spec.mode());
        let output = Output::new(
            name.clone(),
            PhysicalProperties {
                size: (millimetres(spec.width), millimetres(spec.height)).into(),
                subpixel: Subpixel::Unknown,
                make: "SKN".into(),
                model: "Headless".into(),
                serial_number: String::new(),
            },
        );
        // A mirror is no output of the clients'.
        let global = mirror.is_none().then(|| output.create_global::<Skarn>(&self.display_handle));
        // The configured position, else right of the existing outputs, top-aligned.
        let position: Point<i32, Logical> = match config.position {
            Some([x, y]) => (x, y).into(),
            None if mirror.is_some() => (0, 0).into(),
            None => {
                let x = self
                    .space
                    .outputs()
                    .filter_map(|output| self.space.output_geometry(output))
                    .fold(0, |acc, geometry| acc.max(geometry.loc.x + geometry.size.w));
                (x, 0).into()
            }
        };
        let scale = parse_scale(config.scale, &name);
        let transform = match config.transform.as_deref() {
            None => Transform::Normal,
            Some(transform) => parse_transform(transform).unwrap_or_else(|| {
                warn!(output = name, transform, "unknown transform, using normal");
                Transform::Normal
            }),
        };
        output.set_preferred(spec.mode());
        for offered in spec.modes() { output.add_mode(offered); }
        let identity = OutputIdentity {
            make: "SKN".into(),
            model: "Headless".into(),
            serial: name.clone(),
        };
        let id = OutputId { node, crtc };
        map_new_output(&mut self.space, &output, mode, transform, scale, position, id, identity, mirror.is_none());

        // An output of the second GPU: what its frames cross in, and whether the composing GPU
        // can draw FP16, which an HDR frame is.
        let remote = match spec.gpu {
            HeadlessGpu::Composing => None,
            HeadlessGpu::Second { copy } => {
                let fp16 = self.backend.primary_device().is_some_and(|primary| {
                    HEADLESS_HDR_FORMATS
                        .iter()
                        .any(|format| primary.renderer.offscreen_formats().contains(format))
                });
                Some((self.backend.composer_gbm(), copy || self.backend.options.gpu_copy, fp16))
            }
        };
        let Some(device) = self.backend.devices.get_mut(&node) else {
            self.space.unmap_output(&output);
            if let Some(global) = global {
                self.display_handle.remove_global::<Skarn>(global);
            }
            return Err(HeadlessOutputError::NotHeadless);
        };
        // HDR is a new offscreen target, not a swapchain of dma-bufs: FP16 must be one.
        let fp16_render = HEADLESS_HDR_FORMATS
            .iter()
            .any(|format| device.renderer.offscreen_formats().contains(format))
            && remote.as_ref().map_or(true, |(_, _, composer_fp16)| *composer_fp16);
        let sink = match HeadlessSink::new(&mut device.renderer, &output, mode.size, HEADLESS_SDR_FORMATS) {
            Ok(sink) => sink,
            Err(err) => {
                self.space.unmap_output(&output);
                if let Some(global) = global {
                    self.display_handle.remove_global::<Skarn>(global);
                }
                return Err(HeadlessOutputError::Target(name, err));
            }
        };
        // HDR as it claims, when the renderer can draw FP16; the colour state `[outputs.NAME]
        // hdr` asks for is requested by `finish_output_setup`.
        let color = OutputColor::headless(
            &config,
            hdr_capabilities(spec.hdr),
            fp16_render,
            sink.format,
            self.backend.options.disable_hdr,
        );
        info!(
            output = name,
            format = ?sink.format,
            size = ?sink.size,
            "headless output: HDR capabilities: {}",
            color.describe_capabilities()
        );
        let sink = OutputSink::Headless(sink);
        let sink = match remote {
            Some((gbm, copy, _)) => OutputSink::Remote(Box::new(RemoteSink::new(sink, output.clone(), gbm, copy))),
            None => sink,
        };
        let surface = SurfaceData::new(
            output.clone(),
            connector,
            self.display_handle.clone(),
            global,
            sink,
            None,
            // Nothing to scan out: every element is composited.
            true,
            FrameFlags::empty(),
            color,
            VrrState::new(VrrMode::Off, VrrSupport::NotSupported),
        );
        // Nothing is scanned out, so nothing can tear: `supported` stays false.
        let mut surface = surface;
        surface.tearing.allowed = config.tearing;
        surface.mirror = mirror;
        self.finish_output_setup(id, surface, &config);
        self.fixup_window_positions();
        Ok(Some(output))
    }

    /// Apply scale, transform, enabled state and all colour controls to a present
    /// virtual connector. Its advertised native mode stays the mode it supports.
    pub(crate) fn apply_headless_output_config(&mut self, name: &str) -> Result<(), String> {
        let headless = self.backend.headless.as_ref().ok_or("not headless")?;
        let spec = headless.connectors.iter().find(|spec| spec.name == name).cloned().ok_or("no such headless connector")?;
        let config = self.output_config_live(name);
        let output = self.headless_output(name);
        if !config.enabled {
            if output.is_some() { self.disable_headless_output(name).map_err(|e| format!("{e:?}"))?; }
            return Ok(());
        }
        let Some((node, crtc, output)) = output else {
            return self.create_headless_output(&spec).map(|_| ()).map_err(|e| format!("{e:?}"));
        };
        // A screen that is to mirror, or a mirror that is to be a screen or to show another
        // output: taken down and set up again ([`crate::mirror`]).
        if self.mirror_of(name) != self.mirror_source(name) {
            self.disable_headless_output(name).map_err(|e| format!("{e:?}"))?;
            return self.create_headless_output(&spec).map(|_| ()).map_err(|e| format!("{e:?}"));
        }
        let wanted_mode = spec.selected_mode(config.mode.as_deref()).ok_or("headless connector does not offer that mode")?;
        let scale = parse_scale(config.scale, name);
        let transform = config.transform.as_deref().and_then(parse_transform).unwrap_or(Transform::Normal);
        let mode_changed = output.current_mode() != Some(wanted_mode);
        if mode_changed {
            let device = self.backend.devices.get_mut(&node).ok_or("render device gone")?;
            let surface = device.surfaces.get_mut(&crtc).ok_or("output gone")?;
            surface.sink.headless_mut().ok_or("not an offscreen target")?.resize(&mut device.renderer, &output, wanted_mode.size)?;
        }
        let changed = output.current_scale().fractional_scale() != scale.fractional_scale() || output.current_transform() != transform;
        output.change_current_state(Some(wanted_mode), Some(transform), Some(scale), None);
        let surface = self.backend.devices.get_mut(&node).unwrap().surfaces.get_mut(&crtc).unwrap();
        if changed || surface.color.brightness != config.brightness { surface.sink.reset_buffers(); }
        surface.vrr.mode = config.vrr;
        surface.tearing.allowed = config.tearing;
        surface.color.apply_config(&config);
        if let Some(token) = surface.color.auto_timer.take() { self.handle.remove(token); }
        let target = surface.color.desired_state();
        self.request_color_state(node, crtc, target, super::hdr::ColorChangeReason::Config);
        self.schedule_repaint_output(&output);
        Ok(())
    }

    /// Removes the headless output `name`, as an unplugged monitor goes: its layer surfaces are
    /// closed, its windows move to the remaining outputs.
    pub fn remove_headless_output(&mut self, name: &str) -> Result<(), HeadlessOutputError> {
        let headless = self.backend.headless.as_mut().ok_or(HeadlessOutputError::NotHeadless)?;
        let index = headless.connectors.iter().position(|spec| spec.name == name).ok_or_else(|| HeadlessOutputError::NoSuchOutput(name.into()))?;
        headless.connectors.remove(index);
        self.ipc.notify(skarn_ipc::event::Event::OutputSettingsChanged {});
        match self.disable_headless_output(name) {
            Err(HeadlessOutputError::NoSuchOutput(_)) => Ok(()),
            result => result,
        }
    }

    /// The headless output `name`, of whichever GPU: its device, its handle and the output.
    fn headless_output(&self, name: &str) -> Option<(DrmNode, crtc::Handle, Output)> {
        self.backend.devices.iter().find_map(|(node, device)| {
            device
                .surfaces
                .iter()
                .find(|(_, surface)| surface.output.name() == name && surface.sink.headless().is_some())
                .map(|(crtc, surface)| (*node, *crtc, surface.output.clone()))
        })
    }

    fn disable_headless_output(&mut self, name: &str) -> Result<(), HeadlessOutputError> {
        if self.backend.headless.is_none() {
            return Err(HeadlessOutputError::NotHeadless);
        }
        let Some((node, crtc, _)) = self.headless_output(name) else {
            return Err(HeadlessOutputError::NoSuchOutput(name.to_owned()));
        };
        info!(output = name, "removing the headless output");
        self.remove_output(node, crtc);
        self.after_output_removed(node);
        self.fixup_window_positions();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        os::fd::AsFd,
        time::{Duration, Instant},
    };

    use smithay::backend::allocator::Fourcc;

    use super::*;
    use crate::{color::ColorMode, config::OutputConfig, input::seat_tests::Harness};

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn spec(name: &str, width: i32, height: i32, refresh_mhz: i32, hdr: bool) -> HeadlessOutputSpec {
        HeadlessOutputSpec {
            name: name.into(),
            width,
            height,
            refresh_mhz,
            hdr,
            extra_modes: Vec::new(),
            gpu: HeadlessGpu::Composing,
        }
    }

    #[test]
    fn output_specs_parse() {
        assert_eq!(
            HeadlessOutputSpec::parse("A=1920x1080@60"),
            Ok(spec("A", 1920, 1080, 60_000, false))
        );
        assert_eq!(
            HeadlessOutputSpec::parse("DP-2=2560x1440"),
            Ok(spec("DP-2", 2560, 1440, 60_000, false))
        );
        assert_eq!(
            HeadlessOutputSpec::parse("HDR-1=3840x2160@59.94,hdr"),
            Ok(spec("HDR-1", 3840, 2160, 59_940, true))
        );
        assert_eq!(
            HeadlessOutputSpec::parse("B=64x16384@500"),
            Ok(spec("B", 64, 16384, 500_000, false))
        );
        assert_eq!(
            HeadlessOutputSpec::parse("C=800x600@1,hdr"),
            Ok(spec("C", 800, 600, 1_000, true))
        );
        assert_eq!(
            HeadlessOutputSpec::parse("D=800x600,gpu2"),
            Ok(HeadlessOutputSpec { gpu: HeadlessGpu::Second { copy: false }, ..spec("D", 800, 600, 60_000, false) })
        );
        assert_eq!(
            HeadlessOutputSpec::parse("E=800x600@30,gpu2-copy,hdr"),
            Ok(HeadlessOutputSpec { gpu: HeadlessGpu::Second { copy: true }, ..spec("E", 800, 600, 30_000, true) })
        );
        let name32 = "N".repeat(32);
        assert!(HeadlessOutputSpec::parse(&format!("{name32}=800x600")).is_ok());
        assert_eq!(spec("A", 1920, 1080, 60_000, false).mode().refresh, 60_000);
    }

    #[test]
    fn bad_output_specs_are_refused() {
        for bad in [
            "1920x1080",
            "=1920x1080",
            "A B=1920x1080",
            "A_1=1920x1080",
            "A.1=1920x1080",
            &format!("{}=800x600", "N".repeat(33)),
            "A=1920",
            "A=1920x",
            "A=x1080",
            "A=63x1080",
            "A=1920x16385",
            "A=-1920x1080",
            "A=1920x1080@0",
            "A=1920x1080@501",
            "A=1920x1080@nan",
            "A=1920x1080@",
            "A=1920x1080,sdr",
            "A=1920x1080@60,hdr,hdr",
            "A=1920x1080,gpu2,gpu2",
            "A=1920x1080,gpu2,gpu2-copy",
            "A=1920x1080,gpu3",
            "A=1920x1080,",
        ] {
            assert!(HeadlessOutputSpec::parse(bad).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn command_lines_parse() {
        let options = HeadlessOptions::parse(&[]).unwrap();
        assert_eq!(options.outputs, vec![spec("HEADLESS-1", 1920, 1080, 60_000, false)]);
        assert_eq!(options.render_node, None);
        assert_eq!(options.socket, None);
        assert_eq!(options.test_socket, None);
        assert_eq!(options.ready_fd, None);

        let options = HeadlessOptions::parse(&args(
            "--output A=1920x1080@60 --output=B=1280x720@30,hdr --render-node /dev/dri/renderD128 \
             --socket wayland-test --test-socket /run/t/test.sock --ready-fd=3",
        ))
        .unwrap();
        assert_eq!(
            options.outputs,
            vec![spec("A", 1920, 1080, 60_000, false), spec("B", 1280, 720, 30_000, true)]
        );
        assert_eq!(options.render_node, Some(PathBuf::from("/dev/dri/renderD128")));
        assert_eq!(options.socket.as_deref(), Some("wayland-test"));
        assert_eq!(options.test_socket, Some(PathBuf::from("/run/t/test.sock")));
        assert_eq!(options.ready_fd, Some(3));
    }

    #[test]
    fn bad_command_lines_are_usage_errors() {
        for bad in [
            "--output",
            "--output A=1x1",
            "--output A=800x600 --output A=1024x768",
            "--socket",
            "--socket a/b",
            "--socket=",
            "--socket a --socket b",
            "--test-socket relative.sock",
            "--ready-fd -1",
            "--ready-fd three",
            "--ready-fd 3 --ready-fd 4",
            "--render-node /a --render-node /b",
            "--frobnicate",
            "extra",
        ] {
            assert!(HeadlessOptions::parse(&args(bad)).is_err(), "{bad} was accepted");
        }
    }

    #[test]
    fn exit_codes_follow_the_error() {
        assert_eq!(HeadlessError::Fatal("x".into()).exit_code(), 1);
        assert_eq!(HeadlessError::Usage("x".into()).exit_code(), 2);
        assert_eq!(HeadlessError::Config("x".into()).exit_code(), 3);
    }

    #[test]
    fn the_ready_line_is_one_json_object() {
        let line = ready_line(
            "wayland-1",
            None,
            Some(Path::new("/run/user/1000/skarn-\"1\".sock")),
            &["A".into(), "B".into()],
            1234,
        );
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "wayland_display": "wayland-1",
                "test_socket": null,
                "ipc_socket": "/run/user/1000/skarn-\"1\".sock",
                "outputs": ["A", "B"],
                "pid": 1234,
            })
        );
        let with_test = ready_line("w", Some(Path::new("/t")), None, &[], 1);
        let value: serde_json::Value = serde_json::from_str(&with_test).unwrap();
        assert_eq!(value["test_socket"], "/t");
        assert_eq!(value["ipc_socket"], serde_json::Value::Null);
    }

    #[test]
    fn the_export_is_forced_off() {
        let general = GeneralConfig::default();
        assert!(general.export_environment);
        let headless = without_export(&general);
        assert!(!headless.export_environment);
        assert_eq!(
            GeneralConfig {
                export_environment: true,
                ..headless
            },
            general
        );
    }

    #[test]
    fn hdr_outputs_claim_pq_and_bt2020() {
        let sdr = hdr_capabilities(false);
        assert!(!sdr.supports_pq_bt2020());
        let hdr = hdr_capabilities(true);
        assert!(hdr.supports_pq_bt2020());
        assert_eq!(hdr.max_luminance, Some(1000.0));
        assert_eq!(hdr.max_fall, Some(400.0));
        assert_eq!(hdr.min_luminance, Some(0.0005));
        // 96 dpi.
        assert_eq!(millimetres(1920), 508);
        assert_eq!(millimetres(96), 25);
    }

    /*
     * HDR outputs on a headless compositor (the seat harness made headless, with a render node
     * that renders); without one they print why and pass.
     */

    /// The seat harness made headless, or `None` (and why, printed).
    fn harness() -> Option<Harness> {
        let mut harness = Harness::new()?;
        if let Err(why) = headless_for_tests(&mut harness.state) {
            eprintln!("skipped: {why}");
            return None;
        }
        Some(harness)
    }

    /// Adds the output `spec` with `[outputs.NAME] hdr = mode`.
    fn add(harness: &mut Harness, spec: &str, mode: ColorMode) -> OutputId {
        let spec = HeadlessOutputSpec::parse(spec).unwrap();
        harness.state.config.outputs.insert(
            spec.name.clone(),
            OutputConfig {
                hdr: mode,
                ..OutputConfig::default()
            },
        );
        let output = harness
            .state
            .add_headless_output(&spec)
            .expect("the output is added")
            .expect("the output is enabled");
        output.user_data().get::<OutputId>().copied().expect("a backend output")
    }

    fn surface(harness: &Harness, id: OutputId) -> &SurfaceData {
        &harness.state.backend.devices[&id.node].surfaces[&id.crtc]
    }

    fn color_mut(harness: &mut Harness, id: OutputId) -> &mut OutputColor {
        let device = harness.state.backend.devices.get_mut(&id.node).unwrap();
        &mut device.surfaces.get_mut(&id.crtc).unwrap().color
    }

    /// The output's target format, whether its colour state is HDR, and frames rendered.
    fn looks(harness: &Harness, id: OutputId) -> (Fourcc, bool, u64) {
        let surface = surface(harness, id);
        let sink = surface.sink.headless().expect("a headless sink");
        (sink.format, surface.color.state.is_hdr(), sink.rendered)
    }

    /// Turns the event loop (with a short wait, for timers and fences) until `done` holds.
    fn pump_until(harness: &mut Harness, what: &str, mut done: impl FnMut(&Harness) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(harness) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            harness
                .event_loop
                .dispatch(Some(Duration::from_millis(5)), &mut harness.state)
                .expect("the event loop dispatches");
        }
    }

    /// Waits for the output to be `hdr` with the matching format and a frame drawn in it.
    fn wait_for(harness: &mut Harness, id: OutputId, hdr: bool, what: &str) {
        let format = if hdr { Fourcc::Abgr16161616f } else { SDR_FORMAT };
        let before = looks(harness, id).2;
        pump_until(harness, what, |harness| {
            let (now, is_hdr, rendered) = looks(harness, id);
            now == format && is_hdr == hdr && rendered > before
        });
    }

    /// What a headless SDR target is in practice (L23).
    const SDR_FORMAT: Fourcc = Fourcc::Argb8888;

    #[test]
    fn hdr_outputs_switch_their_target() {
        let Some(mut harness) = harness() else {
            return;
        };
        let hdr = add(&mut harness, "HDR-1=320x240@60,hdr", ColorMode::Sdr);
        let color = &surface(&harness, hdr).color;
        if !color.hdr_capable {
            eprintln!(
                "skipped: the renderer cannot draw FP16 ({})",
                color.describe_capabilities()
            );
            return;
        }
        let sdr = add(&mut harness, "SDR-1=320x240@60", ColorMode::Hdr);
        assert!(
            !surface(&harness, sdr).color.hdr_capable,
            "an output without ,hdr cannot do HDR"
        );
        pump_until(&mut harness, "the first frames", |harness| {
            looks(harness, hdr).2 > 0 && looks(harness, sdr).2 > 0
        });
        assert_eq!(looks(&harness, hdr), (SDR_FORMAT, false, looks(&harness, hdr).2));
        // `hdr = "on"` on an output that cannot: SDR.
        assert_eq!(looks(&harness, sdr).0, SDR_FORMAT);
        assert!(!looks(&harness, sdr).1);

        // `toggle-hdr` switches the target to FP16 and back.
        harness.state.toggle_hdr("HDR-1");
        wait_for(&mut harness, hdr, true, "HDR after toggle-hdr");
        harness.state.toggle_hdr("HDR-1");
        wait_for(&mut harness, hdr, false, "SDR after the second toggle-hdr");
        // Nothing happens to the output that cannot.
        harness.state.toggle_hdr("SDR-1");
        pump_until(&mut harness, "quiet", |harness| !surface(harness, sdr).is_busy());
        assert_eq!(looks(&harness, sdr).0, SDR_FORMAT);
    }

    #[test]
    fn hdr_on_starts_in_hdr_and_auto_follows_the_content() {
        let Some(mut harness) = harness() else {
            return;
        };
        let on = add(&mut harness, "HDR-1=320x240@60,hdr", ColorMode::Hdr);
        if !surface(&harness, on).color.hdr_capable {
            eprintln!("skipped: the renderer cannot draw FP16");
            return;
        }
        // Switched before its first frame.
        assert_eq!(looks(&harness, on).0, Fourcc::Abgr16161616f);
        wait_for(&mut harness, on, true, "the first HDR frame");

        let auto = add(&mut harness, "HDR-2=320x240@60,hdr", ColorMode::Auto);
        pump_until(&mut harness, "the first frame", |harness| looks(harness, auto).2 > 0);
        assert_eq!(looks(&harness, auto).0, SDR_FORMAT);
        // What a render reports when a PQ surface is visible (the e2e scenario HL-7 shows a real
        // one): HDR, then back to SDR once the content went and the timeout passed.
        let color = color_mut(&mut harness, auto);
        color.auto_hdr_timeout = Duration::from_millis(50);
        color.hdr_content = true;
        harness.state.update_auto_hdr(auto.node, auto.crtc);
        wait_for(&mut harness, auto, true, "HDR for HDR content");
        let color = color_mut(&mut harness, auto);
        color.hdr_content = false;
        harness.state.update_auto_hdr(auto.node, auto.crtc);
        wait_for(&mut harness, auto, false, "SDR after the timeout");
    }

    #[test]
    fn headless_colour_states_follow_the_capabilities() {
        let config = OutputConfig {
            hdr: ColorMode::Hdr,
            ..OutputConfig::default()
        };
        let color = OutputColor::headless(&config, hdr_capabilities(true), true, SDR_FORMAT, false);
        assert!(color.hdr_capable);
        assert!(!color.state.is_hdr(), "SDR until the state is requested");
        assert!(color.desired_state().is_hdr());
        assert!(!OutputColor::headless(&config, hdr_capabilities(false), true, SDR_FORMAT, false).hdr_capable);
        assert!(!OutputColor::headless(&config, hdr_capabilities(true), false, SDR_FORMAT, false).hdr_capable);
        assert!(!OutputColor::headless(&config, hdr_capabilities(true), true, SDR_FORMAT, true).hdr_capable);
    }

    #[test]
    fn a_ready_fd_that_is_not_open_is_refused() {
        // A descriptor far above anything the test process has open.
        assert!(take_ready_fd(1_000_000).is_err());
        let (read, write) = rustix::pipe::pipe().unwrap();
        let raw = std::os::fd::IntoRawFd::into_raw_fd(write);
        let owned = take_ready_fd(raw).unwrap();
        let flags = rustix::io::fcntl_getfd(owned.as_fd()).unwrap();
        assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
        write_ready(owned, "{}\n");
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::fs::File::from(read), &mut text).unwrap();
        assert_eq!(text, "{}\n");
    }
}
