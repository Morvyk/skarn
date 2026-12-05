//! The test control socket of `skarn --headless --test-socket PATH` (04 §4.3): what the
//! end-to-end harness uses to read the screen back, count frames, wait for the outputs to go
//! quiet, plug and unplug outputs, and be the keyboard and the mouse.
//!
//! It exists only headless, never on KMS: the verbs could drive a real desktop, and the IPC's
//! stable schema has no place for them (04 TD6). The socket is a Unix stream socket of mode
//! 0600 at the absolute path given; a peer whose uid is not Skarn's is closed at once. The wire
//! is UTF-8 JSON, one object per line, at most [`MAX_LINE`] bytes a line (a longer line closes
//! the connection). Every request carries an `id` that its reply echoes; replies may come out of
//! order, because readbacks finish on the GPU and a worker thread:
//!
//! ```text
//! {"id":1,"verb":"ping"}
//! {"id":1,"ok":{"version":"0.1.0","headless":true}}
//! {"id":3,"verb":"output-remove","output":"HEADLESS-9"}
//! {"id":3,"error":{"code":"no-such-output","message":"no headless output named HEADLESS-9"}}
//! ```
//!
//! A line that is not a request is answered `bad-request`, with the line's `id` when it has one
//! and `null` otherwise.
//!
//! **Input is physical** (contract A9): the input verbs call the seat functions of
//! [`crate::input`] with [`InputSource::Physical`], because on a headless seat this socket *is*
//! the keyboard and the mouse. Test input therefore behaves exactly like libinput's: it fires
//! binds, reaches Skarn's dialogs and the lock screen, counts as user activity and wakes outputs,
//! and a VT chord is swallowed (headless has no terminal to switch to).
//!
//! **Nothing blocks the loop** (00 §1.1). A readback copies the part of the output's offscreen
//! target it needs with [`VulkanRenderer::copy_texture_async`] and watches the copy's
//! `sync_file` in the event loop; once it is readable the bytes are mapped (without waiting) and
//! handed to a worker thread that turns them the right way up, encodes the PNG and writes the
//! file. At most [`MAX_READBACKS`] readbacks are in flight (`busy` beyond), and one that has not
//! finished after [`READBACK_TIMEOUT`] is answered `timeout`. `wait-idle` polls the outputs on a
//! timer.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fmt,
    io::{self, BufWriter, Read, Write},
    os::{
        fd::OwnedFd,
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use rustix::{
    fs::Mode as FileMode,
    io::Errno,
    net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType},
};
use serde::Deserialize;
use serde_json::{json, Value};
use skarn_panel_proto::{
    common::Unavailable,
    panel::{Domain, Service, ServiceState},
};
use smithay::{
    backend::{
        allocator::Fourcc,
        drm::DrmNode,
        input::{Axis, AxisSource, ButtonState, KeyState},
        renderer::ExportMem,
    },
    input::{
        keyboard::{keysyms, xkb, Keycode, Keysym},
        pointer::AxisFrame,
    },
    reexports::{
        calloop::{
            channel::{self, Channel, Sender},
            generic::Generic,
            timer::{TimeoutAction, Timer},
            Interest, Mode, PostAction, RegistrationToken,
        },
        drm::control::crtc,
    },
    utils::{Buffer as BufferCoord, Logical, Physical, Point, Rectangle, Size, Transform},
};
use tracing::{debug, info, warn};

use super::headless::{valid_name, HeadlessGpu, HeadlessOutputError, HeadlessOutputSpec, REFRESH_MHZ_RANGE, SIZE_RANGE};
use crate::{
    client::RetryingListener,
    config::Chord,
    input::InputSource,
    lock::PhaseKind,
    panel::{
        core::PanelStatus,
        host::{Anchor, Band},
        stats::{DomainStats, HelpersStats},
    },
    render::VulkanTextureMapping,
    state::Skarn,
    synthetic::keymap::{keycode_for, resolve_chord, KeyStroke},
    ui::kit::time::{OverrideBase, WallClockOverride},
};

/// The longest request line, bytes (without its newline). A longer one closes the connection.
pub const MAX_LINE: usize = 64 * 1024;
/// The longest text `type` takes, bytes.
pub const MAX_TYPE_TEXT: usize = 4 * 1024;
/// Readbacks in flight at once (each has a worker thread while it encodes).
pub const MAX_READBACKS: usize = 2;
/// How long a readback may take from request to reply.
pub const READBACK_TIMEOUT: Duration = Duration::from_secs(10);
/// How often `wait-idle` looks at the outputs.
const IDLE_POLL: Duration = Duration::from_millis(4);
/// The highest Linux input code (`KEY_MAX`): keys and buttons are below it.
const KEY_MAX: u32 = 0x2ff;
/// Linux input codes are xkb keycodes minus this.
const EVDEV_OFFSET: u32 = 8;
/// How much a read takes from the socket at a time.
const READ_CHUNK: usize = 16 * 1024;
/// The listen backlog.
const BACKLOG: i32 = 8;
/// The longest socket path `sun_path` holds.
const MAX_SOCKET_PATH: usize = 107;

/*
 * The wire
 */

/// One request line: the id its reply echoes, and the request.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct TestLine {
    pub id: u64,
    #[serde(flatten)]
    pub request: TestRequest,
}

/// The verbs (04 §4.3). Unknown fields are ignored.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "verb", rename_all = "kebab-case")]
pub enum TestRequest {
    /// `{"version","headless":true}`.
    Ping,
    /// Plugs in a headless output (`NAME=WxH@HZ[,hdr]` as fields).
    OutputAdd {
        name: String,
        width: i32,
        height: i32,
        #[serde(default = "default_refresh_mhz")]
        refresh_mhz: i32,
        #[serde(default)]
        hdr: bool,
    },
    /// Unplugs a headless output.
    OutputRemove { output: String },
    /// PNG of the output's last rendered frame: what the screen shows, Skarn's overlays and the
    /// pointer included. 8-bit sRGB for SDR outputs; 16-bit PQ/BT.2020 with cICP for HDR ones.
    /// `rect` is in logical coordinates of the output. `path` must be absolute.
    Readback {
        output: String,
        path: PathBuf,
        #[serde(default)]
        rect: Option<LogicalRect>,
    },
    /// `{"rendered":u64,"presented":u64}`.
    FrameCounters { output: String },
    /// Replies once every output went `quiet_frames` frame durations without scheduling a
    /// render.
    WaitIdle {
        #[serde(default = "default_quiet_frames")]
        quiet_frames: u32,
        #[serde(default = "default_idle_timeout_ms")]
        timeout_ms: u64,
    },
    /// Puts the pointer at a global logical position, exactly (clamped to the outputs).
    PointerMove { x: f64, y: f64 },
    /// A button by its Linux input code (272 left, 273 right, 274 middle).
    PointerButton { button: u32, state: PressState },
    /// A scroll, logical pixels; with `v120`, a wheel's (120 = one notch).
    Axis {
        #[serde(default)]
        vertical: f64,
        #[serde(default)]
        horizontal: f64,
        #[serde(default)]
        v120: Option<i32>,
    },
    /// A key by its Linux input code (`KEY_*`).
    Key { keycode: u32, state: PressState },
    /// A key by its keysym name, with modifiers pressed first and released last.
    Keysym {
        name: String,
        #[serde(default)]
        mods: Vec<Modifier>,
        #[serde(default)]
        state: PressState,
    },
    /// Taps the keys of each character (with Shift or AltGr for the levels they are on).
    Type { text: String },
    /// Sets the panel's wall clock (contract A13): `unix_ms` or `offset_ms` (from the system's
    /// time), neither for the system's clock again; `utc_offset_s` (default 0) and `frozen`
    /// (default false) go with either. Monotonic timers are untouched.
    SetWallClock(WallClockSet),
    /// The panel on an output (contract A13, 04 §2.2): the bar's rectangle, every anchor, the
    /// open popups and toasts, and the lock's phase. `no-panel` with the panel off.
    PanelLayout { output: String },
    /// Every output's damage and frame accounting ([`crate::backend::damage`]): frames rendered,
    /// submitted and skipped as empty, the painted area, what the renderer's scissors covered and
    /// why each render ran. `reset` zeroes the counters after they were read.
    DamageStats {
        #[serde(default)]
        reset: bool,
    },
    /// The effects' counters and state ([`crate::effects::stats`], contract §9.2): per output the
    /// backdrops of the last list, jobs run, pixels processed, cache hits, budget deferrals, pool
    /// hits and misses, video memory, refusals, failures and the GPU time of the chains
    /// (`SKARN_EFFECTS_TIMING=1`), and the rule engine's evaluation counters. `reset` zeroes the
    /// outputs' counters after they were read.
    EffectsState {
        #[serde(default)]
        reset: bool,
    },
    /// The panel's counters and its helpers' states (04 §2.2.1, A13, A30). `no-panel` with the
    /// panel off.
    PanelStats,
    /// What animates ([`crate::anim`]): `{"active","count","ghosts","started","finished","frames"}`.
    /// `active` is false when the display is still, which is when it renders nothing.
    AnimState,
    /// The polkit dialog, when one is open: its title, message, the count of dots in its field
    /// and its line (never the typed text). `no-panel` with the panel off, `no-dialog` when none
    /// is open.
    Dialog,
}

/// `set-wall-clock`'s fields, parsed into the clock's override (`None`: the system's clock).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "WallClockFields")]
pub struct WallClockSet(pub Option<WallClockOverride>);

/// `set-wall-clock` as written.
#[derive(Deserialize)]
struct WallClockFields {
    unix_ms: Option<i64>,
    offset_ms: Option<i64>,
    utc_offset_s: Option<i32>,
    frozen: Option<bool>,
}

impl TryFrom<WallClockFields> for WallClockSet {
    type Error = String;

    fn try_from(fields: WallClockFields) -> Result<WallClockSet, String> {
        let base = match (fields.unix_ms, fields.offset_ms) {
            (Some(_), Some(_)) => return Err("set-wall-clock takes `unix_ms` or `offset_ms`, not both".into()),
            (Some(unix_ms), None) => OverrideBase::Absolute { unix_ms },
            (None, Some(ms)) => OverrideBase::Offset { ms },
            (None, None) if fields.utc_offset_s.is_some() || fields.frozen.is_some() => {
                return Err("`utc_offset_s` and `frozen` need `unix_ms` or `offset_ms`".into());
            }
            (None, None) => return Ok(WallClockSet(None)),
        };
        let set = WallClockOverride {
            base,
            utc_offset_s: fields.utc_offset_s.unwrap_or(0),
            frozen: fields.frozen.unwrap_or(false),
        };
        set.check()?;
        Ok(WallClockSet(Some(set)))
    }
}

fn default_refresh_mhz() -> i32 {
    60_000
}

fn default_quiet_frames() -> u32 {
    3
}

fn default_idle_timeout_ms() -> u64 {
    5_000
}

/// A rectangle in logical coordinates of an output.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
pub struct LogicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// What a key or button does.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PressState {
    Pressed,
    Released,
    /// Press, then release.
    #[default]
    Tap,
}

impl PressState {
    fn presses(self) -> bool {
        matches!(self, PressState::Pressed | PressState::Tap)
    }

    fn releases(self) -> bool {
        matches!(self, PressState::Released | PressState::Tap)
    }
}

/// A modifier of `keysym`.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Modifier {
    Super,
    Ctrl,
    Alt,
    Shift,
}

/// The error codes of the test socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    /// Unparseable, unknown verb, bad field.
    BadRequest,
    NoSuchOutput,
    OutputExists,
    /// An output's name, size or refresh rate is out of bounds.
    InvalidSpec,
    PathNotAbsolute,
    /// The file could not be written (or the pixels not read).
    Io,
    /// [`MAX_READBACKS`] readbacks are in flight.
    Busy,
    Timeout,
    /// A keysym or character the current keymap cannot produce.
    NoKeysym,
    /// A panel verb while `[general] panel` is off.
    NoPanel,
    /// `dialog` while no polkit dialog is open.
    NoDialog,
    /// A verb whose effect is not built yet (none today: `set-wall-clock` has its effect since
    /// KIT.7; kept for the next verb added ahead of its effect, S1 IPC.2's pattern).
    #[allow(dead_code)]
    Unsupported,
}

impl ErrorCode {
    /// The code's name on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorCode::BadRequest => "bad-request",
            ErrorCode::NoSuchOutput => "no-such-output",
            ErrorCode::OutputExists => "output-exists",
            ErrorCode::InvalidSpec => "invalid-spec",
            ErrorCode::PathNotAbsolute => "path-not-absolute",
            ErrorCode::Io => "io",
            ErrorCode::Busy => "busy",
            ErrorCode::Timeout => "timeout",
            ErrorCode::NoKeysym => "no-keysym",
            ErrorCode::NoPanel => "no-panel",
            ErrorCode::NoDialog => "no-dialog",
            ErrorCode::Unsupported => "unsupported",
        }
    }
}

/// An error reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestError {
    pub code: ErrorCode,
    pub message: String,
}

impl TestError {
    fn new(code: ErrorCode, message: impl Into<String>) -> TestError {
        TestError {
            code,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> TestError {
        TestError::new(ErrorCode::BadRequest, message)
    }
}

impl fmt::Display for TestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

/// Parses one line (without its newline). An error carries the line's id when it has one, so
/// the reply can still be matched.
pub fn parse_line(line: &[u8]) -> Result<TestLine, (Option<u64>, TestError)> {
    let value: Value = serde_json::from_slice(line)
        .map_err(|err| (None, TestError::bad_request(format!("not a JSON object: {err}"))))?;
    let id = match value.get("id") {
        Some(id) => Some(
            id.as_u64()
                .ok_or_else(|| (None, TestError::bad_request("`id` must be an unsigned integer")))?,
        ),
        None => None,
    };
    if !value.is_object() {
        return Err((None, TestError::bad_request("a request is a JSON object")));
    }
    serde_json::from_value(value).map_err(|err| (id, TestError::bad_request(err.to_string())))
}

/// The reply line of `result` to request `id` (`null` when the request had none), with its
/// newline.
pub fn reply_line(id: Option<u64>, result: Result<Value, TestError>) -> String {
    let mut line = match result {
        Ok(ok) => json!({ "id": id, "ok": ok }),
        Err(err) => json!({ "id": id, "error": { "code": err.code.as_str(), "message": err.message } }),
    }
    .to_string();
    line.push('\n');
    line
}

/// Bytes read from a connection, cut into lines.
#[derive(Debug, Default)]
pub struct Lines {
    buf: Vec<u8>,
    /// How far `buf` was searched for a newline already.
    searched: usize,
}

/// A line longer than [`MAX_LINE`]: the connection is closed.
#[derive(Debug, PartialEq, Eq)]
pub struct LineTooLong;

impl Lines {
    /// Appends bytes read.
    pub fn extend(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete line, without its newline; `None` until one is complete. A line (or
    /// the start of one) beyond [`MAX_LINE`] is an error, before its newline arrives.
    pub fn next_line(&mut self) -> Result<Option<Vec<u8>>, LineTooLong> {
        match self.buf[self.searched..].iter().position(|&byte| byte == b'\n') {
            Some(at) => {
                let end = self.searched + at;
                if end > MAX_LINE {
                    return Err(LineTooLong);
                }
                let mut line: Vec<u8> = self.buf.drain(..=end).collect();
                line.pop();
                self.searched = 0;
                Ok(Some(line))
            }
            None if self.buf.len() > MAX_LINE => Err(LineTooLong),
            None => {
                self.searched = self.buf.len();
                Ok(None)
            }
        }
    }
}

/// Checks the fields of `output-add` and builds its spec: the bounds of `--output`.
pub fn output_spec(
    name: &str,
    width: i32,
    height: i32,
    refresh_mhz: i32,
    hdr: bool,
) -> Result<HeadlessOutputSpec, TestError> {
    if !valid_name(name) {
        return Err(TestError::new(
            ErrorCode::InvalidSpec,
            format!("bad output name {name:?}: 1 to 32 of A-Z, a-z, 0-9 and '-'"),
        ));
    }
    if !SIZE_RANGE.contains(&width) || !SIZE_RANGE.contains(&height) {
        return Err(TestError::new(
            ErrorCode::InvalidSpec,
            format!(
                "bad size {width}x{height}: sizes are {}…{} pixels",
                SIZE_RANGE.start(),
                SIZE_RANGE.end()
            ),
        ));
    }
    if !REFRESH_MHZ_RANGE.contains(&refresh_mhz) {
        return Err(TestError::new(
            ErrorCode::InvalidSpec,
            format!(
                "bad refresh rate {refresh_mhz} mHz: refresh rates are {}…{} mHz",
                REFRESH_MHZ_RANGE.start(),
                REFRESH_MHZ_RANGE.end()
            ),
        ));
    }
    Ok(HeadlessOutputSpec {
        name: name.to_owned(),
        width,
        height,
        refresh_mhz,
        hdr,
        extra_modes: Vec::new(),
        gpu: HeadlessGpu::Composing,
    })
}

/// The keysym named `name` (as xkb spells it, `Return`, `q`, `F2`; else ignoring case).
pub fn keysym_named(name: &str) -> Option<Keysym> {
    [xkb::KEYSYM_NO_FLAGS, xkb::KEYSYM_CASE_INSENSITIVE]
        .into_iter()
        .map(|flags| xkb::keysym_from_name(name, flags))
        .find(|keysym| keysym.raw() != keysyms::KEY_NoSymbol)
}

/// The keysym typing `c`: control characters by their keys, others by their code point.
pub fn keysym_for_char(c: char) -> Option<Keysym> {
    let keysym = match c {
        '\n' | '\r' => Keysym::new(keysyms::KEY_Return),
        '\t' => Keysym::new(keysyms::KEY_Tab),
        '\u{8}' => Keysym::new(keysyms::KEY_BackSpace),
        '\u{1b}' => Keysym::new(keysyms::KEY_Escape),
        c => xkb::utf32_to_keysym(u32::from(c)),
    };
    (keysym.raw() != keysyms::KEY_NoSymbol).then_some(keysym)
}

/// The xkb keycode of the Linux input code `code`.
fn evdev_key(code: u32) -> Result<Keycode, TestError> {
    if code > KEY_MAX {
        return Err(TestError::bad_request(format!(
            "{code} is not a Linux input code (0…{KEY_MAX})"
        )));
    }
    Ok(Keycode::new(code + EVDEV_OFFSET))
}

/// The scroll of `axis`: logical pixels per axis, and with `v120` a wheel's discrete steps on
/// each axis that moves (signed like its amount).
pub fn axis_frame(time: u32, vertical: f64, horizontal: f64, v120: Option<i32>) -> Result<AxisFrame, TestError> {
    if !vertical.is_finite() || !horizontal.is_finite() {
        return Err(TestError::bad_request("scroll amounts must be finite"));
    }
    let source = if v120.is_some() {
        AxisSource::Wheel
    } else {
        AxisSource::Continuous
    };
    let mut frame = AxisFrame::new(smithay::backend::input::InputTime::from_millis(time)).source(source);
    for (axis, amount) in [(Axis::Horizontal, horizontal), (Axis::Vertical, vertical)] {
        if amount == 0.0 {
            continue;
        }
        frame = frame.value(axis, amount);
        if let Some(v120) = v120 {
            frame = frame.v120(axis, if amount < 0.0 { -v120.abs() } else { v120.abs() });
        }
    }
    Ok(frame)
}

/*
 * Readback: the pixels the right way up, and the PNG
 */

/// Where a readback's pixels are: the output's size on screen (physical pixels, after its
/// transform), the rectangle asked for in it, the output's transform, and the part of the
/// target (buffer coordinates, before the transform) copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Orientation {
    pub transform: Transform,
    pub screen: Size<i32, Physical>,
    pub rect: Rectangle<i32, Physical>,
    pub region: Rectangle<i32, BufferCoord>,
}

impl Orientation {
    /// The geometry of reading `rect` (logical, of the output; `None` = all of it) back from an
    /// output whose target is `buffer` pixels, shown with `transform` at `scale`.
    pub fn new(
        buffer: Size<i32, Physical>,
        transform: Transform,
        scale: f64,
        rect: Option<LogicalRect>,
    ) -> Result<Orientation, TestError> {
        let screen = transform.transform_size(buffer);
        let rect = match rect {
            None => Rectangle::from_size(screen),
            Some(rect) => {
                if rect.width <= 0 || rect.height <= 0 {
                    return Err(TestError::bad_request("the rectangle is empty"));
                }
                let edge = |value: i32| (f64::from(value) * scale).round() as i32;
                let (x0, y0) = (edge(rect.x), edge(rect.y));
                let (x1, y1) = (
                    edge(rect.x.saturating_add(rect.width)),
                    edge(rect.y.saturating_add(rect.height)),
                );
                if x0 < 0 || y0 < 0 || x1 > screen.w || y1 > screen.h || x1 <= x0 || y1 <= y0 {
                    return Err(TestError::bad_request(format!(
                        "the rectangle {}x{}+{}+{} is not inside the output",
                        rect.width, rect.height, rect.x, rect.y
                    )));
                }
                Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into())
            }
        };
        // The corners of the rectangle through the same mapping as its pixels.
        let corners = [rect.loc, rect.loc + rect.size.to_point()]
            .map(|corner| target_point(transform, corner.to_f64(), screen.to_f64()).to_i32_round::<i32>());
        let (x0, x1) = (corners[0].x.min(corners[1].x), corners[0].x.max(corners[1].x));
        let (y0, y1) = (corners[0].y.min(corners[1].y), corners[0].y.max(corners[1].y));
        Ok(Orientation {
            transform,
            screen,
            rect,
            region: Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into()),
        })
    }

    /// The pixel of the copied region (column, row) that shows the pixel (`x`, `y`) of the
    /// rectangle: the centre of the screen pixel taken through the transform into the target.
    pub fn source_pixel(&self, x: i32, y: i32) -> (i32, i32) {
        let centre: Point<f64, Physical> = (
            f64::from(self.rect.loc.x + x) + 0.5,
            f64::from(self.rect.loc.y + y) + 0.5,
        )
            .into();
        let at = target_point(self.transform, centre, self.screen.to_f64());
        (
            at.x.floor() as i32 - self.region.loc.x,
            at.y.floor() as i32 - self.region.loc.y,
        )
    }
}

/// Where the point `p` of the screen (of size `screen`, after the transform) is in the target
/// an output renders into with `transform`. Found on real frames rather than from smithay's
/// `Transform::transform_point_in` or `transform_rect_in`, which give the opposite rotation for
/// 90° and 270°: with this mapping a readback of every transform shows the pointer in the same
/// place, upright.
fn target_point(transform: Transform, p: Point<f64, Physical>, screen: Size<f64, Physical>) -> Point<f64, Physical> {
    let (x, y, w, h) = (p.x, p.y, screen.w, screen.h);
    match transform {
        Transform::Normal => (x, y),
        Transform::_90 => (y, w - x),
        Transform::_180 => (w - x, h - y),
        Transform::_270 => (h - y, x),
        Transform::Flipped => (w - x, y),
        Transform::Flipped90 => (y, x),
        Transform::Flipped180 => (x, h - y),
        Transform::Flipped270 => (h - y, w - x),
    }
    .into()
}

/// How a readback's PNG is encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    /// 8-bit RGB, sRGB (an SDR output's framebuffer as it is).
    Srgb8,
    /// 16-bit RGB, PQ with BT.2020 primaries (cICP 9/16/0/1): an HDR output's framebuffer.
    Pq16,
}

impl Encoding {
    /// The encoding's name in the reply.
    pub fn as_str(self) -> &'static str {
        match self {
            Encoding::Srgb8 => "srgb8",
            Encoding::Pq16 => "pq16",
        }
    }

    /// The encoding of a target in `format`, and how its pixels are laid out.
    fn of(format: Fourcc) -> Option<(Encoding, Layout)> {
        match format {
            Fourcc::Argb8888 | Fourcc::Xrgb8888 => Some((Encoding::Srgb8, Layout::Bgra8)),
            Fourcc::Abgr8888 | Fourcc::Xbgr8888 => Some((Encoding::Srgb8, Layout::Rgba8)),
            Fourcc::Abgr16161616f | Fourcc::Xbgr16161616f => Some((Encoding::Pq16, Layout::RgbaF16)),
            _ => None,
        }
    }
}

/// The byte layout of a copied pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    /// B, G, R, A (`Argb8888` little-endian).
    Bgra8,
    /// R, G, B, A (`Abgr8888` little-endian).
    Rgba8,
    /// R, G, B, A half floats, little-endian (`Abgr16161616f`).
    RgbaF16,
}

impl Layout {
    fn bytes(self) -> usize {
        match self {
            Layout::Bgra8 | Layout::Rgba8 => 4,
            Layout::RgbaF16 => 8,
        }
    }
}

/// An IEEE half float as a float.
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exponent = i32::from((bits >> 10) & 0x1f);
    let mantissa = f32::from(bits & 0x3ff);
    match exponent {
        0 => sign * mantissa * 2f32.powi(-24),
        0x1f if mantissa == 0.0 => sign * f32::INFINITY,
        0x1f => f32::NAN,
        exponent => sign * (1.0 + mantissa / 1024.0) * 2f32.powi(exponent - 15),
    }
}

/// A PQ signal in [0, 1] as a 16-bit sample (NaN and below 0 are 0).
fn pq_sample(value: f32) -> u16 {
    if value.is_nan() {
        return 0;
    }
    (value.clamp(0.0, 1.0) * 65535.0).round() as u16
}

/// A copied region the worker encodes.
pub struct CopiedPixels {
    /// The region's pixels, rows packed, top-down.
    pub data: Vec<u8>,
    /// The target's format.
    pub format: Fourcc,
}

/// Encodes the rectangle of `orientation` from `pixels` as a PNG into `out`, the right way up:
/// opaque RGB (the screen has no transparency), 8-bit sRGB or 16-bit PQ with cICP. Returns the
/// image's size and encoding.
pub fn encode_readback(
    pixels: &CopiedPixels,
    orientation: &Orientation,
    out: impl Write,
) -> Result<(u32, u32, Encoding), String> {
    let (encoding, layout) =
        Encoding::of(pixels.format).ok_or_else(|| format!("cannot encode a {:?} framebuffer", pixels.format))?;
    let region = orientation.region.size;
    let bpp = layout.bytes();
    let stride = region.w as usize * bpp;
    if pixels.data.len() != stride * region.h as usize {
        return Err(format!(
            "{} bytes read back for {}x{} pixels of {:?}",
            pixels.data.len(),
            region.w,
            region.h,
            pixels.format
        ));
    }
    let (width, height) = (orientation.rect.size.w as u32, orientation.rect.size.h as u32);
    let mut encoder = png::Encoder::new(out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    match encoding {
        Encoding::Srgb8 => {
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
        }
        Encoding::Pq16 => encoder.set_depth(png::BitDepth::Sixteen),
    }
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().map_err(|err| err.to_string())?;
    if encoding == Encoding::Pq16 {
        // BT.2020 primaries, PQ, RGB (identity matrix), full range.
        writer
            .write_chunk(png::chunk::cICP, &[9, 16, 0, 1])
            .map_err(|err| err.to_string())?;
    }
    let mut stream = writer.stream_writer().map_err(|err| err.to_string())?;
    let mut row = Vec::with_capacity(width as usize * 6);
    for y in 0..orientation.rect.size.h {
        row.clear();
        for x in 0..orientation.rect.size.w {
            let (column, line) = orientation.source_pixel(x, y);
            let at = line as usize * stride + column as usize * bpp;
            let pixel = &pixels.data[at..at + bpp];
            match layout {
                Layout::Bgra8 => row.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]),
                Layout::Rgba8 => row.extend_from_slice(&pixel[..3]),
                Layout::RgbaF16 => {
                    for channel in pixel[..6].chunks_exact(2) {
                        let value = f16_to_f32(u16::from_le_bytes([channel[0], channel[1]]));
                        row.extend_from_slice(&pq_sample(value).to_be_bytes());
                    }
                }
            }
        }
        stream.write_all(&row).map_err(|err| err.to_string())?;
    }
    stream.finish().map_err(|err| err.to_string())?;
    Ok((width, height, encoding))
}

/// The worker's part of a readback: encode and write `path`.
fn write_readback(pixels: &CopiedPixels, orientation: &Orientation, path: &Path) -> Result<Value, TestError> {
    let file = std::fs::File::create(path)
        .map_err(|err| TestError::new(ErrorCode::Io, format!("cannot create {}: {err}", path.display())))?;
    let mut out = BufWriter::new(file);
    let (width, height, encoding) = encode_readback(pixels, orientation, &mut out)
        .map_err(|err| TestError::new(ErrorCode::Io, format!("cannot write {}: {err}", path.display())))?;
    out.flush()
        .map_err(|err| TestError::new(ErrorCode::Io, format!("cannot write {}: {err}", path.display())))?;
    Ok(json!({ "width": width, "height": height, "encoding": encoding.as_str() }))
}

/*
 * The socket
 */

/// The bound socket's path, unlinked on drop while it is still the socket bound there.
#[derive(Debug)]
struct SocketFile {
    path: PathBuf,
    inode: (u64, u64),
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        match rustix::fs::stat(&self.path) {
            Ok(stat) if (stat.st_dev, stat.st_ino) == self.inode => {
                if let Err(err) = rustix::fs::unlink(&self.path) {
                    warn!(path = %self.path.display(), "cannot remove the test socket: {err}");
                }
            }
            _ => {}
        }
    }
}

/// Binds the test socket at `path` (absolute): mode 0600 before it listens, non-blocking and
/// close-on-exec. A socket left behind by a Skarn that is gone is replaced; one something
/// listens on is an error.
fn bind_socket(path: &Path) -> Result<(UnixListener, SocketFile), String> {
    if !path.is_absolute() {
        return Err(format!("the test socket's path must be absolute: {}", path.display()));
    }
    if path.as_os_str().len() > MAX_SOCKET_PATH {
        return Err(format!(
            "the test socket's path {} is longer than {MAX_SOCKET_PATH} bytes",
            path.display()
        ));
    }
    let listener = match listen_at(path) {
        Ok(listener) => listener,
        Err(Errno::ADDRINUSE) => {
            if connects(path) {
                return Err(format!("another process listens on {}", path.display()));
            }
            match rustix::fs::unlink(path) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(errno) => return Err(format!("cannot remove the stale socket {}: {errno}", path.display())),
            }
            listen_at(path).map_err(|errno| format!("cannot bind {}: {errno}", path.display()))?
        }
        Err(errno) => return Err(format!("cannot bind {}: {errno}", path.display())),
    };
    let stat = rustix::fs::stat(path).map_err(|errno| format!("cannot stat {}: {errno}", path.display()))?;
    Ok((
        listener,
        SocketFile {
            path: path.to_owned(),
            inode: (stat.st_dev, stat.st_ino),
        },
    ))
}

/// A listening socket at `path`, 0600 before anything can connect.
fn listen_at(path: &Path) -> Result<UnixListener, Errno> {
    let socket: OwnedFd = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )?;
    let address = SocketAddrUnix::new(path)?;
    rustix::net::bind(&socket, &address)?;
    if let Err(errno) =
        rustix::fs::chmod(path, FileMode::from_raw_mode(0o600)).and_then(|()| rustix::net::listen(&socket, BACKLOG))
    {
        let _ = rustix::fs::unlink(path);
        return Err(errno);
    }
    Ok(UnixListener::from(socket))
}

/// Whether something listens on `path`.
fn connects(path: &Path) -> bool {
    let Ok(socket) = rustix::net::socket_with(AddressFamily::UNIX, SocketType::STREAM, SocketFlags::CLOEXEC, None)
    else {
        return false;
    };
    let Ok(address) = SocketAddrUnix::new(path) else {
        return false;
    };
    rustix::net::connect(&socket, &address).is_ok()
}

/// A connection's id.
type ConnId = u64;

/// One connection.
struct Conn {
    stream: Arc<UnixStream>,
    token: Option<RegistrationToken>,
    lines: Lines,
    /// Replies not written yet.
    out: VecDeque<u8>,
    /// The peer closed its end: nothing more is read, and the connection closes once the
    /// replies still owed are written.
    eof: bool,
    /// Replies still owed (readbacks and waits in progress).
    owed: usize,
}

/// A readback's stage.
enum Stage {
    /// The copy is on the GPU; its fence is watched by `fence`.
    Copying {
        mapping: VulkanTextureMapping,
        fence: Option<RegistrationToken>,
    },
    /// A worker encodes it.
    Encoding,
}

/// A readback in flight.
struct Readback {
    conn: ConnId,
    id: u64,
    node: DrmNode,
    format: Fourcc,
    orientation: Orientation,
    path: PathBuf,
    stage: Stage,
    timeout: Option<RegistrationToken>,
}

/// What a worker hands back: the readback's ticket and its reply.
type Encoded = (u64, Result<Value, TestError>);

/// The test control socket's state, kept in [`super::headless::HeadlessState`].
pub struct TestCtl {
    /// Unlinked when Skarn exits (the listener's and the workers' sources live as long as
    /// the event loop).
    socket: SocketFile,
    conns: HashMap<ConnId, Conn>,
    next_conn: ConnId,
    readbacks: HashMap<u64, Readback>,
    next_ticket: u64,
    encoded: Sender<Encoded>,
    uid: u32,
}

impl fmt::Debug for TestCtl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestCtl")
            .field("path", &self.socket.path)
            .field("connections", &self.conns.len())
            .field("readbacks", &self.readbacks.len())
            .finish()
    }
}

impl TestCtl {
    /// The socket's path.
    pub fn path(&self) -> &Path {
        &self.socket.path
    }
}

/// What handling a request did.
enum Handled {
    /// The reply, now.
    Reply(Result<Value, TestError>),
    /// The reply comes later (readback, wait-idle).
    Later,
}

impl Skarn {
    /// Opens the test control socket at `path` and serves it from the event loop. Headless
    /// only: the caller is [`super::headless::run`].
    pub fn start_test_socket(&mut self, path: &Path) -> Result<(), String> {
        if self.backend.headless.is_none() {
            return Err("the test socket exists only headless".into());
        }
        let (listener, socket) = bind_socket(path)?;
        let source = RetryingListener::new(Generic::new(listener, Interest::READ, Mode::Level));
        let listening = self
            .handle
            .insert_source(source, |_, listener, state: &mut Skarn| loop {
                match listener.accept() {
                    Ok((stream, _)) => state.testctl_accept(stream),
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(PostAction::Continue),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                    Err(err) => return Err(err),
                }
            })
            .map_err(|err| format!("cannot watch the test socket: {}", err.error))?;
        let (encoded, results): (Sender<Encoded>, Channel<Encoded>) = channel::channel();
        if let Err(err) = self.handle.insert_source(results, |event, _, state: &mut Skarn| {
            if let channel::Event::Msg((ticket, result)) = event {
                state.testctl_encoded(ticket, result);
            }
        }) {
            self.handle.remove(listening);
            return Err(format!("cannot watch the readback workers: {}", err.error));
        }
        info!(path = %path.display(), "test control socket listening");
        if let Some(headless) = self.backend.headless.as_mut() {
            headless.testctl = Some(TestCtl {
                socket,
                conns: HashMap::new(),
                next_conn: 0,
                readbacks: HashMap::new(),
                next_ticket: 0,
                encoded,
                uid: rustix::process::geteuid().as_raw(),
            });
        }
        Ok(())
    }

    /// The test socket's state, while it is served.
    fn testctl(&mut self) -> Option<&mut TestCtl> {
        self.backend.headless.as_mut()?.testctl.as_mut()
    }

    /// A new connection: another user's is closed at once, ours is watched.
    fn testctl_accept(&mut self, stream: UnixStream) {
        let handle = self.handle.clone();
        let Some(ctl) = self.testctl() else {
            return;
        };
        match rustix::net::sockopt::socket_peercred(&stream) {
            Ok(cred) if cred.uid.as_raw() == ctl.uid => {}
            Ok(cred) => {
                warn!(
                    uid = cred.uid.as_raw(),
                    "test socket: a connection of another user refused"
                );
                return;
            }
            Err(err) => {
                warn!("test socket: a connection without credentials refused: {err}");
                return;
            }
        }
        if let Err(err) = stream.set_nonblocking(true) {
            warn!("test socket: cannot make a connection non-blocking: {err}");
            return;
        }
        let id = ctl.next_conn;
        ctl.next_conn += 1;
        let stream = Arc::new(stream);
        let source = Generic::new(stream.clone(), Interest::BOTH, Mode::Edge);
        let token = match handle.insert_source(source, move |_, _, state: &mut Skarn| {
            state.testctl_service(id);
            Ok(PostAction::Continue)
        }) {
            Ok(token) => token,
            Err(err) => {
                warn!("test socket: cannot watch a connection: {}", err.error);
                return;
            }
        };
        debug!(conn = id, "test socket: connection");
        ctl.conns.insert(
            id,
            Conn {
                stream,
                token: Some(token),
                lines: Lines::default(),
                out: VecDeque::new(),
                eof: false,
                owed: 0,
            },
        );
        self.testctl_service(id);
    }

    /// Reads what connection `id` sent, handles its complete lines and writes the replies.
    fn testctl_service(&mut self, id: ConnId) {
        loop {
            let Some(conn) = self.testctl().and_then(|ctl| ctl.conns.get_mut(&id)) else {
                return;
            };
            if conn.eof {
                break;
            }
            let mut buf = [0u8; READ_CHUNK];
            match (&*conn.stream).read(&mut buf) {
                Ok(0) => conn.eof = true,
                Ok(read) => conn.lines.extend(&buf[..read]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    debug!(conn = id, "test socket: read failed: {err}");
                    self.testctl_close(id);
                    return;
                }
            }
            loop {
                let Some(conn) = self.testctl().and_then(|ctl| ctl.conns.get_mut(&id)) else {
                    return;
                };
                match conn.lines.next_line() {
                    Ok(Some(line)) => self.testctl_line(id, &line),
                    Ok(None) => break,
                    Err(LineTooLong) => {
                        warn!(conn = id, "test socket: a line longer than {MAX_LINE} bytes; closing");
                        self.testctl_close(id);
                        return;
                    }
                }
            }
        }
        self.testctl_flush(id);
    }

    /// Handles one request line of connection `conn`.
    fn testctl_line(&mut self, conn: ConnId, line: &[u8]) {
        let (id, handled) = match parse_line(line) {
            Ok(TestLine { id, request }) => {
                debug!(conn, id, ?request, "test socket: request");
                (Some(id), self.testctl_request(conn, id, request))
            }
            Err((id, err)) => (id, Handled::Reply(Err(err))),
        };
        match handled {
            Handled::Reply(result) => {
                if let Err(err) = &result {
                    debug!(conn, id, "test socket: {err}");
                }
                self.testctl_queue(conn, &reply_line(id, result));
            }
            Handled::Later => {
                if let Some(conn) = self.testctl().and_then(|ctl| ctl.conns.get_mut(&conn)) {
                    conn.owed += 1;
                }
            }
        }
    }

    /// Runs a request.
    fn testctl_request(&mut self, conn: ConnId, id: u64, request: TestRequest) -> Handled {
        let time = self.clock.now().as_millis();
        let physical = InputSource::Physical;
        let done = |result: Result<(), TestError>| Handled::Reply(result.map(|()| json!({})));
        match request {
            TestRequest::Ping => Handled::Reply(Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "headless": true,
            }))),
            TestRequest::OutputAdd {
                name,
                width,
                height,
                refresh_mhz,
                hdr,
            } => Handled::Reply(output_spec(&name, width, height, refresh_mhz, hdr).and_then(|spec| {
                match self.add_headless_output(&spec) {
                    Ok(output) => Ok(json!({ "output": name, "enabled": output.is_some() })),
                    Err(err) => Err(output_error(err)),
                }
            })),
            TestRequest::OutputRemove { output } => Handled::Reply(
                self.remove_headless_output(&output)
                    .map(|()| json!({}))
                    .map_err(output_error),
            ),
            TestRequest::Readback { output, path, rect } => {
                match self.testctl_readback(conn, id, &output, path, rect) {
                    Ok(()) => Handled::Later,
                    Err(err) => Handled::Reply(Err(err)),
                }
            }
            TestRequest::FrameCounters { output } => Handled::Reply(
                self.headless_surfaces()
                    .find(|surface| surface.name == output)
                    .map(|surface| json!({ "rendered": surface.rendered, "presented": surface.presented }))
                    .ok_or_else(|| no_such_output(&output)),
            ),
            TestRequest::WaitIdle {
                quiet_frames,
                timeout_ms,
            } => {
                self.testctl_wait_idle(conn, id, quiet_frames, Duration::from_millis(timeout_ms));
                Handled::Later
            }
            TestRequest::PointerMove { x, y } => {
                if !x.is_finite() || !y.is_finite() {
                    return done(Err(TestError::bad_request("coordinates must be finite")));
                }
                self.pointer_motion_to((x, y).into(), time, physical);
                done(Ok(()))
            }
            TestRequest::PointerButton { button, state } => {
                if button > KEY_MAX {
                    return done(Err(TestError::bad_request(format!(
                        "{button} is not a Linux input code (0…{KEY_MAX})"
                    ))));
                }
                if state.presses() {
                    self.pointer_button(button, ButtonState::Pressed, time, physical);
                }
                if state.releases() {
                    self.pointer_button(button, ButtonState::Released, time, physical);
                }
                done(Ok(()))
            }
            TestRequest::Axis {
                vertical,
                horizontal,
                v120,
            } => done(axis_frame(time, vertical, horizontal, v120).map(|frame| self.pointer_axis(frame, physical))),
            TestRequest::Key { keycode, state } => done(evdev_key(keycode).map(|keycode| {
                if state.presses() {
                    self.test_key(keycode, KeyState::Pressed);
                }
                if state.releases() {
                    self.test_key(keycode, KeyState::Released);
                }
            })),
            TestRequest::Keysym { name, mods, state } => done(self.testctl_keysym(&name, &mods, state)),
            TestRequest::Type { text } => done(self.testctl_type(&text)),
            // The panel's clock runs from the override from now on (A13).
            TestRequest::SetWallClock(WallClockSet(set)) => {
                self.panel_set_wall_clock(set);
                done(Ok(()))
            }
            TestRequest::PanelLayout { output } => Handled::Reply(self.testctl_panel_layout(&output)),
            TestRequest::PanelStats => Handled::Reply(self.testctl_panel_stats()),
            TestRequest::DamageStats { reset } => Handled::Reply(self.testctl_damage_stats(reset)),
            TestRequest::EffectsState { reset } => Handled::Reply(self.testctl_effects_state(reset)),
            TestRequest::AnimState => {
                let anim = self.anim_state();
                let stats = anim.stats();
                Handled::Reply(Ok(json!({
                    "active": anim.is_active(),
                    "count": anim.count(),
                    "ghosts": anim.ghost_count(),
                    "started": stats.started,
                    "finished": stats.finished,
                    "frames": stats.frames,
                })))
            }
            TestRequest::Dialog => Handled::Reply(self.testctl_dialog()),
        }
    }

    /// `panel-layout`: what the panel shows on `output`, as the next paint shows it (the stale
    /// surfaces are laid out first). Rectangles are output-local logical pixels. The bar is
    /// `null` while it does not show (over a fullscreen window, locked), and only the anchors,
    /// popups and toasts of the bands that show are listed, so a test sees what a person would.
    pub(crate) fn testctl_panel_layout(&mut self, output: &str) -> Result<Value, TestError> {
        if !self.panel.enabled {
            return Err(no_panel());
        }
        if !self.space.outputs().any(|known| known.name() == output) {
            return Err(no_such_output(output));
        }
        let anchors: Vec<Value> = self.panel_anchors(output).iter().map(anchor_value).collect();
        let phase = phase_name(self.lock.phase());
        let visible = self.panel.host.visible(output);
        let now: std::time::Duration = self.clock.now().into();
        let (host, source) = self.panel.host_and_source();
        let host = &*host;
        // A hidden bar (autohide, dodge) is not on screen either.
        let drawn = host.bar_drawn(output, now);
        let bar = host
            .bar(output)
            .filter(|_| visible.bar && drawn)
            .and_then(|id| host.rect(id))
            .map(rect_value);
        let bar_visibility = if drawn && host.bar_takes_input(output) { "shown" } else { "hidden" };
        let bar_flat = host.bar_flat_target(output);
        // A popup or toast is named by its whole-surface anchor (`launcher`, `toast:<id>`, …).
        let surfaces = |band: Band| -> Vec<Value> {
            if !visible.band(band) {
                return Vec::new();
            }
            host.ids()
                .filter(|&id| {
                    host.spec(id)
                        .is_some_and(|spec| spec.band == band && spec.output == output)
                })
                .filter_map(|id| {
                    let rect = host.rect(id)?;
                    let kind = source
                        .anchors(id)
                        .into_iter()
                        .find(|anchor| anchor.widget.is_none())
                        .map(|anchor| anchor.key);
                    Some(json!({ "kind": kind, "rect": rect_value(rect) }))
                })
                .collect()
        };
        Ok(json!({
            "bar": bar,
            // The reactive bar's targets (docs/PANEL.md): `shown` or `hidden`, and whether it is
            // (going to be) flush and square under a maximized window.
            "bar_visibility": bar_visibility,
            "bar_flat": bar_flat,
            "anchors": anchors,
            "popups": surfaces(Band::Popup),
            "toasts": surfaces(Band::Toast),
            // `internal` is CMP.14's, with the panel's own lock (A13).
            "lock": { "phase": phase, "internal": self.lock.phase() == PhaseKind::Internal },
        }))
    }

    /// `dialog`: the polkit dialog that is open, as `{"title","message","dots","line"}` where
    /// `line` is `null` or `{"text","error"}`. `dots` is how many characters the field holds:
    /// nothing typed into it is ever written out.
    pub(crate) fn testctl_dialog(&self) -> Result<Value, TestError> {
        if !self.panel.enabled {
            return Err(no_panel());
        }
        let model = self
            .panel
            .polkit
            .model()
            .ok_or_else(|| TestError::new(ErrorCode::NoDialog, "no polkit dialog is open"))?;
        let model = model.borrow();
        let line = model
            .line()
            .map(|line| json!({ "text": line.text, "error": line.error }));
        Ok(json!({
            "title": crate::panel::strings::POLKIT_TITLE,
            "message": model.message_text(),
            "dots": model.typed_chars(),
            "line": line,
        }))
    }

    /// `damage-stats`: `{"outputs": {NAME: counters}}` for every output, the counters being
    /// [`crate::backend::damage::DamageStats`]; zeroed afterwards with `reset`.
    pub(crate) fn testctl_damage_stats(&mut self, reset: bool) -> Result<Value, TestError> {
        let mut outputs = serde_json::Map::new();
        for device in self.backend.devices.values_mut() {
            for surface in device.surfaces.values_mut() {
                let value = serde_json::to_value(&surface.damage)
                    .map_err(|err| TestError::new(ErrorCode::Io, format!("cannot write the stats: {err}")))?;
                outputs.insert(surface.output.name(), value);
                if reset {
                    surface.damage.reset();
                }
            }
        }
        Ok(json!({ "outputs": outputs }))
    }

    /// `effects-state`: [`crate::effects::stats::EffectsState`], `{"generation", "eval",
    /// "outputs": {NAME: stats}}`; the outputs' counters are zeroed afterwards with `reset` (the
    /// rule engine's are the compositor's and only ever grow: a test takes a delta).
    pub(crate) fn testctl_effects_state(&mut self, reset: bool) -> Result<Value, TestError> {
        let mut outputs = std::collections::BTreeMap::new();
        for device in self.backend.devices.values_mut() {
            // The chains finished since the last frame (a frame reads them with its next job, which
            // a test may wait a long time for). They belong to the renderer, not to an output: the
            // first output of the device is given them, as the frames give them to whoever runs next.
            if crate::effects::stats::timing_enabled() {
                let timings = device.renderer.take_chain_timings();
                if let Some(surface) = device.surfaces.values_mut().next() {
                    surface.blur.record_timings(&timings);
                }
            }
            for surface in device.surfaces.values_mut() {
                outputs.insert(surface.output.name(), surface.blur.snapshot());
                if reset {
                    surface.blur.reset_stats();
                }
            }
        }
        let state = crate::effects::stats::EffectsState {
            generation: self.effects.generation(),
            eval: self.effects.counts().into(),
            outputs,
        };
        serde_json::to_value(&state)
            .map_err(|err| TestError::new(ErrorCode::Io, format!("cannot write the stats: {err}")))
    }

    /// `panel-stats`: the counters as they stand, with what is read when asked (the image store,
    /// both helpers' states from `panel_status()`, A30).
    pub(crate) fn testctl_panel_stats(&self) -> Result<Value, TestError> {
        if !self.panel.enabled {
            return Err(no_panel());
        }
        let mut stats = self.panel.stats.clone();
        stats.enabled = self.panel.enabled;
        stats.images = self.decorations.images().stats();
        fill_helpers(&mut stats.helpers, &self.panel_status());
        serde_json::to_value(&stats)
            .map_err(|err| TestError::new(ErrorCode::Io, format!("cannot write the stats: {err}")))
    }

    /// A key of the headless keyboard goes down or up, binds and all.
    fn test_key(&mut self, keycode: Keycode, state: KeyState) {
        let time = self.clock.now().as_millis();
        self.keyboard_key(keycode, state, time, None, InputSource::Physical, true);
    }

    /// Presses the stroke's modifiers and key, and/or releases them in reverse.
    fn test_stroke(&mut self, stroke: &KeyStroke, state: PressState) {
        if state.presses() {
            for &key in &stroke.mods {
                self.test_key(key, KeyState::Pressed);
            }
            self.test_key(stroke.keycode, KeyState::Pressed);
        }
        if state.releases() {
            self.test_key(stroke.keycode, KeyState::Released);
            for &key in stroke.mods.iter().rev() {
                self.test_key(key, KeyState::Released);
            }
        }
    }

    /// `keysym`: the keys of the chord `mods`+`name` in the current keymap.
    fn testctl_keysym(&mut self, name: &str, mods: &[Modifier], state: PressState) -> Result<(), TestError> {
        let keysym = keysym_named(name)
            .ok_or_else(|| TestError::new(ErrorCode::NoKeysym, format!("no keysym named {name:?}")))?;
        let chord = Chord {
            logo: mods.contains(&Modifier::Super),
            ctrl: mods.contains(&Modifier::Ctrl),
            alt: mods.contains(&Modifier::Alt),
            shift: mods.contains(&Modifier::Shift),
            keysym,
        };
        let stroke = self
            .with_seat_keymap(|keymap, layout| resolve_chord(keymap, layout, &chord))
            .ok_or_else(|| TestError::new(ErrorCode::NoKeysym, "the seat has no keyboard"))?
            .map_err(|err| TestError::new(ErrorCode::NoKeysym, err.to_string()))?;
        self.test_stroke(&stroke, state);
        Ok(())
    }

    /// `type`: every character is looked up first, so nothing is typed when one is missing.
    fn testctl_type(&mut self, text: &str) -> Result<(), TestError> {
        if text.len() > MAX_TYPE_TEXT {
            return Err(TestError::bad_request(format!(
                "`type` takes at most {MAX_TYPE_TEXT} bytes of text"
            )));
        }
        let strokes = self
            .with_seat_keymap(|keymap, layout| {
                text.chars()
                    .map(|c| {
                        keysym_for_char(c)
                            .and_then(|keysym| keycode_for(keymap, layout, keysym))
                            .ok_or(c)
                    })
                    .collect::<Result<Vec<_>, char>>()
            })
            .ok_or_else(|| TestError::new(ErrorCode::NoKeysym, "the seat has no keyboard"))?
            .map_err(|c| TestError::new(ErrorCode::NoKeysym, format!("the keyboard layout cannot type {c:?}")))?;
        for stroke in &strokes {
            self.test_stroke(stroke, PressState::Tap);
        }
        Ok(())
    }

    /// The headless outputs, for the counters and `wait-idle`.
    fn headless_surfaces(&self) -> impl Iterator<Item = SurfaceFacts> + '_ {
        self.backend
            .devices
            .iter()
            .flat_map(|(node, device)| {
                device
                    .surfaces
                    .iter()
                    .map(move |(crtc, surface)| (*node, *crtc, surface))
            })
            .filter_map(|(node, crtc, surface)| {
                let sink = surface.sink.headless()?;
                let frame = surface
                    .output
                    .current_mode()
                    .filter(|mode| mode.refresh > 0)
                    .map(|mode| Duration::from_secs_f64(1_000.0 / f64::from(mode.refresh)))
                    .unwrap_or(Duration::from_micros(16_667));
                Some(SurfaceFacts {
                    node,
                    crtc,
                    name: surface.output.name(),
                    busy: surface.is_busy(),
                    rendered: sink.rendered,
                    presented: sink.presented,
                    frame,
                })
            })
    }

    /// Starts a readback: the copy of the region on the GPU, its fence watched, and the
    /// timeout.
    fn testctl_readback(
        &mut self,
        conn: ConnId,
        id: u64,
        output: &str,
        path: PathBuf,
        rect: Option<LogicalRect>,
    ) -> Result<(), TestError> {
        if !path.is_absolute() {
            return Err(TestError::new(
                ErrorCode::PathNotAbsolute,
                format!("{} is not an absolute path", path.display()),
            ));
        }
        let in_flight = self.testctl().map_or(0, |ctl| ctl.readbacks.len());
        if in_flight >= MAX_READBACKS {
            return Err(TestError::new(
                ErrorCode::Busy,
                format!("{MAX_READBACKS} readbacks are in flight"),
            ));
        }
        let (node, crtc) = self
            .headless_surfaces()
            .find(|surface| surface.name == output)
            .map(|surface| (surface.node, surface.crtc))
            .ok_or_else(|| no_such_output(output))?;
        let device = self
            .backend
            .devices
            .get_mut(&node)
            .ok_or_else(|| no_such_output(output))?;
        let surface = device.surfaces.get(&crtc).ok_or_else(|| no_such_output(output))?;
        let sink = surface.sink.headless().ok_or_else(|| no_such_output(output))?;
        let scale = surface.output.current_scale().fractional_scale();
        let orientation = Orientation::new(sink.size, surface.output.current_transform(), scale, rect)?;
        let format = sink.format;
        let pending = device
            .renderer
            .copy_texture_async(&sink.target, orientation.region, format)
            .map_err(|err| TestError::new(ErrorCode::Io, format!("cannot read {output} back: {err}")))?;

        let handle = self.handle.clone();
        let Some(ctl) = self.testctl() else {
            return Err(no_such_output(output));
        };
        let ticket = ctl.next_ticket;
        ctl.next_ticket += 1;
        let timeout = handle
            .insert_source(
                Timer::from_duration(READBACK_TIMEOUT),
                move |_, _, state: &mut Skarn| {
                    state.testctl_readback_timeout(ticket);
                    TimeoutAction::Drop
                },
            )
            .map_err(|err| warn!("test socket: cannot arm a readback's timeout: {}", err.error))
            .ok();
        ctl.readbacks.insert(
            ticket,
            Readback {
                conn,
                id,
                node,
                format,
                orientation,
                path,
                stage: Stage::Copying {
                    mapping: pending.mapping,
                    fence: None,
                },
                timeout,
            },
        );
        let Some(fence) = pending.fence else {
            // The copy had completed already.
            self.testctl_readback_copied(ticket);
            return Ok(());
        };
        let watched = handle.insert_source(
            Generic::new(fence, Interest::READ, Mode::OneShot),
            move |_, _, state: &mut Skarn| {
                state.testctl_readback_copied(ticket);
                Ok(PostAction::Remove)
            },
        );
        match watched {
            Ok(token) => {
                if let Some(Readback {
                    stage: Stage::Copying { fence, .. },
                    ..
                }) = self.testctl().and_then(|ctl| ctl.readbacks.get_mut(&ticket))
                {
                    *fence = Some(token);
                }
            }
            Err(err) => {
                // Mapping waits for the copy: rare, and a readback, so it may.
                warn!(
                    "test socket: cannot watch a readback's fence, waiting for it: {}",
                    err.error
                );
                self.testctl_readback_copied(ticket);
            }
        }
        Ok(())
    }

    /// The copy of readback `ticket` is done: its bytes go to a worker to encode.
    fn testctl_readback_copied(&mut self, ticket: u64) {
        let Some(readback) = self.testctl().and_then(|ctl| ctl.readbacks.get_mut(&ticket)) else {
            return;
        };
        let Stage::Copying { mapping, .. } = std::mem::replace(&mut readback.stage, Stage::Encoding) else {
            return;
        };
        let node = readback.node;
        let data = match self.backend.devices.get_mut(&node) {
            Some(device) => device
                .renderer
                .map_texture(&mapping)
                .map(<[u8]>::to_vec)
                .map_err(|err| TestError::new(ErrorCode::Io, format!("cannot map the readback: {err}"))),
            None => Err(TestError::new(ErrorCode::Io, "the output's device is gone")),
        };
        drop(mapping);
        let data = match data {
            Ok(data) => data,
            Err(err) => return self.testctl_encoded(ticket, Err(err)),
        };
        let Some(ctl) = self.testctl() else {
            return;
        };
        let Some(readback) = ctl.readbacks.get(&ticket) else {
            return;
        };
        let pixels = CopiedPixels {
            data,
            format: readback.format,
        };
        let (orientation, path, sender) = (readback.orientation, readback.path.clone(), ctl.encoded.clone());
        let spawned = std::thread::Builder::new()
            .name("skarn-testctl-png".into())
            .spawn(move || {
                let result = write_readback(&pixels, &orientation, &path);
                let _ = sender.send((ticket, result));
            });
        if let Err(err) = spawned {
            self.testctl_encoded(
                ticket,
                Err(TestError::new(ErrorCode::Io, format!("cannot start an encoder: {err}"))),
            );
        }
    }

    /// Readback `ticket` is finished (or failed): its reply goes out.
    fn testctl_encoded(&mut self, ticket: u64, result: Result<Value, TestError>) {
        let handle = self.handle.clone();
        let Some(readback) = self.testctl().and_then(|ctl| ctl.readbacks.remove(&ticket)) else {
            // Answered `timeout` already.
            return;
        };
        if let Some(token) = readback.timeout {
            handle.remove(token);
        }
        if let Stage::Copying { fence: Some(token), .. } = readback.stage {
            handle.remove(token);
        }
        self.testctl_owed_reply(readback.conn, readback.id, result);
    }

    /// Readback `ticket` took too long.
    fn testctl_readback_timeout(&mut self, ticket: u64) {
        let handle = self.handle.clone();
        let Some(mut readback) = self.testctl().and_then(|ctl| ctl.readbacks.remove(&ticket)) else {
            return;
        };
        // The timer is going away by itself.
        readback.timeout = None;
        if let Stage::Copying { fence: Some(token), .. } = readback.stage {
            handle.remove(token);
        }
        warn!(output_path = %readback.path.display(), "test socket: a readback timed out");
        self.testctl_owed_reply(
            readback.conn,
            readback.id,
            Err(TestError::new(
                ErrorCode::Timeout,
                format!("the readback took longer than {READBACK_TIMEOUT:?}"),
            )),
        );
    }

    /// `wait-idle`: polls the headless outputs until every one of them went `quiet_frames`
    /// frame durations without being busy (a render scheduled or a frame in flight) or its
    /// counters moving, measured from the request, or `timeout` passes.
    fn testctl_wait_idle(&mut self, conn: ConnId, id: u64, quiet_frames: u32, timeout: Duration) {
        let started = Instant::now();
        let mut wait = IdleWait {
            started,
            deadline: started + timeout,
            quiet_frames,
            seen: HashMap::new(),
        };
        let inserted = self
            .handle
            .insert_source(Timer::immediate(), move |_, _, state: &mut Skarn| {
                let now = Instant::now();
                let facts: Vec<SurfaceFacts> = state.headless_surfaces().collect();
                if wait.quiet(&facts, now) {
                    state.testctl_owed_reply(conn, id, Ok(json!({})));
                    TimeoutAction::Drop
                } else if now >= wait.deadline {
                    state.testctl_owed_reply(
                        conn,
                        id,
                        Err(TestError::new(ErrorCode::Timeout, "the outputs did not go idle")),
                    );
                    TimeoutAction::Drop
                } else {
                    TimeoutAction::ToDuration(IDLE_POLL)
                }
            });
        if let Err(err) = inserted {
            warn!("test socket: cannot poll for idle: {}", err.error);
            // Answered at once, and not owed any more (`testctl_line` counts it after this).
            self.testctl_queue(
                conn,
                &reply_line(Some(id), Err(TestError::new(ErrorCode::Io, "cannot poll the outputs"))),
            );
            if let Some(conn) = self.testctl().and_then(|ctl| ctl.conns.get_mut(&conn)) {
                conn.owed = conn.owed.saturating_sub(1);
            }
        }
    }

    /// Queues the reply of a request answered later, and closes a connection whose peer is
    /// gone once it owes nothing more.
    fn testctl_owed_reply(&mut self, conn: ConnId, id: u64, result: Result<Value, TestError>) {
        if let Some(owed) = self.testctl().and_then(|ctl| ctl.conns.get_mut(&conn)) {
            owed.owed = owed.owed.saturating_sub(1);
        }
        self.testctl_queue(conn, &reply_line(Some(id), result));
        self.testctl_flush(conn);
    }

    /// Queues `line` on connection `id` (dropped when it is gone).
    fn testctl_queue(&mut self, id: ConnId, line: &str) {
        if let Some(conn) = self.testctl().and_then(|ctl| ctl.conns.get_mut(&id)) {
            conn.out.extend(line.as_bytes());
        }
    }

    /// Writes what connection `id` has queued, as far as the socket takes it; the rest waits
    /// for the socket's next edge. A peer that is gone and owed nothing is closed.
    fn testctl_flush(&mut self, id: ConnId) {
        let Some(conn) = self.testctl().and_then(|ctl| ctl.conns.get_mut(&id)) else {
            return;
        };
        while !conn.out.is_empty() {
            let (front, _) = conn.out.as_slices();
            match (&*conn.stream).write(front) {
                Ok(0) => {
                    self.testctl_close(id);
                    return;
                }
                Ok(written) => {
                    conn.out.drain(..written);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => {
                    debug!(conn = id, "test socket: write failed: {err}");
                    self.testctl_close(id);
                    return;
                }
            }
        }
        if conn.eof && conn.owed == 0 {
            self.testctl_close(id);
        }
    }

    /// Closes connection `id`. Replies still owed to it are dropped when they come.
    fn testctl_close(&mut self, id: ConnId) {
        let handle = self.handle.clone();
        if let Some(conn) = self.testctl().and_then(|ctl| ctl.conns.remove(&id)) {
            if let Some(token) = conn.token {
                handle.remove(token);
            }
            debug!(conn = id, "test socket: connection closed");
        }
    }
}

/// What the counters and `wait-idle` need of a headless output.
#[derive(Clone, Debug)]
struct SurfaceFacts {
    node: DrmNode,
    crtc: crtc::Handle,
    name: String,
    busy: bool,
    rendered: u64,
    presented: u64,
    frame: Duration,
}

/// A `wait-idle` in progress.
struct IdleWait {
    started: Instant,
    deadline: Instant,
    quiet_frames: u32,
    /// Per output: when it was last seen busy (or its counters moving), and its counters then.
    seen: HashMap<String, (Instant, u64, u64)>,
}

impl IdleWait {
    /// Notes what the outputs do at `now`; whether every one has been quiet long enough.
    fn quiet(&mut self, facts: &[SurfaceFacts], now: Instant) -> bool {
        let mut quiet = true;
        for surface in facts {
            let counters = (surface.rendered, surface.presented);
            let entry = self
                .seen
                .entry(surface.name.clone())
                .or_insert((self.started, counters.0, counters.1));
            if surface.busy || (entry.1, entry.2) != counters {
                *entry = (now, counters.0, counters.1);
            }
            if now.saturating_duration_since(entry.0) < surface.frame * self.quiet_frames {
                quiet = false;
            }
        }
        quiet
    }
}

/// `no-such-output` for `name`.
fn no_such_output(name: &str) -> TestError {
    TestError::new(ErrorCode::NoSuchOutput, format!("no headless output named {name}"))
}

/// `no-panel`: a panel verb with `[general] panel` off (04 §2.2).
fn no_panel() -> TestError {
    TestError::new(ErrorCode::NoPanel, "the panel is off ([general] panel = false)")
}

/*
 * The panel's verbs' replies
 */

/// A rectangle as the panel verbs write it: `{"x","y","width","height"}`.
fn rect_value(rect: Rectangle<i32, Logical>) -> Value {
    json!({ "x": rect.loc.x, "y": rect.loc.y, "width": rect.size.w, "height": rect.size.h })
}

/// An anchor of `panel-layout` (04 §2.2): `label` only when it draws text, `state` the names of
/// the states it is in.
fn anchor_value(anchor: &Anchor) -> Value {
    let mut value = json!({ "key": anchor.key, "rect": rect_value(anchor.rect), "state": anchor.state.names() });
    if let Some(label) = &anchor.label {
        value["label"] = label.as_str().into();
    }
    value
}

/// The lock's phase in `panel-layout`: the native lock is `locked` (with `internal: true`).
fn phase_name(phase: PhaseKind) -> &'static str {
    match phase {
        PhaseKind::Unlocked => "unlocked",
        PhaseKind::Locking => "locking",
        PhaseKind::Locked | PhaseKind::Internal => "locked",
        PhaseKind::Abandoned => "abandoned",
    }
}

/// Fills `panel-stats`' `helpers` with what `panel_status()` says of both helpers; the link's
/// packet counters are kept (CORE.2 counts them as they go).
fn fill_helpers(helpers: &mut HelpersStats, status: &PanelStatus) {
    let services = |services: &BTreeMap<Service, ServiceState>| -> BTreeMap<String, String> {
        services
            .iter()
            .map(|(service, state)| (service_name(*service).to_owned(), service_value(*service, state)))
            .collect()
    };
    let panel = &mut helpers.panel;
    panel.state = status.state;
    panel.pid = status.pid;
    panel.restarts = status.restarts;
    panel.version = status.version.clone();
    panel.services = services(&status.services);
    panel.domains = status
        .domains
        .iter()
        .map(|domain| {
            let stats = DomainStats {
                synced: domain.synced,
                stale: domain.stale,
                objects: domain.objects as u64,
            };
            (domain_name(domain.domain).to_owned(), stats)
        })
        .collect();
    let auth = &mut helpers.auth;
    auth.state = status.auth.state;
    auth.pid = status.auth.pid;
    auth.restarts = status.auth.restarts;
    auth.version = status.auth.version.clone();
    auth.services = services(&status.auth.services);
}

/// A service's name in `panel-stats` (04 §2.2.1: a D-Bus name's service by what it serves,
/// `status-notifier-watcher`, the audio by `pipewire`, the power actions by `logind`).
fn service_name(service: Service) -> &'static str {
    match service {
        Service::SessionBus => "session-bus",
        Service::SystemBus => "system-bus",
        Service::Apps => "apps",
        Service::Tray => "tray",
        Service::TrayWatcher => "status-notifier-watcher",
        Service::Notifications => "notifications",
        Service::Mpris => "mpris",
        Service::Audio => "pipewire",
        Service::Stats => "stats",
        Service::Weather => "weather",
        Service::Calc => "calculator",
        Service::Clipboard => "clipboard",
        Service::Wallpapers => "wallpapers",
        Service::Power => "logind",
        Service::SleepLock => "sleep-lock",
        Service::Pam => "pam",
        Service::Polkit => "polkit-agent",
        Service::Network => "network-manager",
        Service::Bluetooth => "bluez",
        Service::Batteries => "upower",
    }
}

/// A service's state in `panel-stats` (04 §2.2.1): a D-Bus name held is `owned` and one another
/// program holds `taken:<its comm>` (its pid when the comm is unknown), the polkit agent
/// `registered`, PAM `ready`, any other service that runs `ok`; `off` when `[panel]` switched
/// it off, `unavailable:<reason>`, and `starting` before the helper said.
fn service_value(service: Service, state: &ServiceState) -> String {
    match state {
        ServiceState::Starting => "starting".into(),
        ServiceState::Ready => match service {
            Service::Notifications | Service::TrayWatcher => "owned",
            Service::Polkit => "registered",
            Service::Pam => "ready",
            _ => "ok",
        }
        .into(),
        ServiceState::Disabled => "off".into(),
        ServiceState::Taken { owner: Some(owner), .. } => format!("taken:{owner}"),
        ServiceState::Taken {
            owner_pid: Some(pid), ..
        } => format!("taken:{pid}"),
        ServiceState::Taken { .. } => "taken:unknown".into(),
        ServiceState::Unavailable { reason, .. } => format!("unavailable:{}", unavailable_name(*reason)),
    }
}

/// Why a service is unavailable, as `panel-stats` writes it.
fn unavailable_name(reason: Unavailable) -> &'static str {
    match reason {
        Unavailable::NoSessionBus => "no-session-bus",
        Unavailable::NoSystemBus => "no-system-bus",
        Unavailable::NoPipeWire => "no-pipewire",
        Unavailable::NoGpu => "no-gpu",
        Unavailable::NotInstalled => "not-installed",
        Unavailable::Offline => "offline",
        Unavailable::NoPlace => "no-place",
        Unavailable::NotInSession => "not-in-session",
        Unavailable::Denied => "denied",
        Unavailable::Failed => "failed",
        Unavailable::NotRunning => "not-running",
    }
}

/// A replicated domain's name in `panel-stats`.
fn domain_name(domain: Domain) -> &'static str {
    match domain {
        Domain::Apps => "apps",
        Domain::Favourites => "favourites",
        Domain::Tray => "tray",
        Domain::Notifications => "notifications",
        Domain::Prefs => "prefs",
        Domain::Audio => "audio",
        Domain::Players => "players",
        Domain::Stats => "stats",
        Domain::Weather => "weather",
        Domain::Clipboard => "clipboard",
        Domain::Wallpapers => "wallpapers",
        Domain::Power => "power",
        Domain::Network => "network",
        Domain::Bluetooth => "bluetooth",
        Domain::Batteries => "batteries",
    }
}

/// The reply to a failed `output-add` or `output-remove`.
fn output_error(err: HeadlessOutputError) -> TestError {
    let code = match err {
        HeadlessOutputError::Exists(_) => ErrorCode::OutputExists,
        HeadlessOutputError::NoSuchOutput(_) => ErrorCode::NoSuchOutput,
        HeadlessOutputError::NotHeadless => ErrorCode::BadRequest,
        HeadlessOutputError::Target(..) => ErrorCode::Io,
    };
    TestError::new(code, err.to_string())
}

#[cfg(test)]
mod tests;
