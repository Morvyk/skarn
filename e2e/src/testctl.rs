//! The client of Skarn's test control socket (04 §4.3): JSON lines with an `id` each, replies
//! matched by id (a readback's reply may overtake an earlier request's).
//!
//! The verbs' methods panic on an error reply, because in a test an unexpected error is a
//! failure; [`TestCtl::request`] returns the error for tests that expect one.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How long a reply may take. Skarn answers a readback within 10 s (or says `timeout`), and
/// `wait-idle` within the timeout it was given.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// The Linux input codes of the mouse buttons.
pub const BTN_LEFT: u32 = 272;
pub const BTN_RIGHT: u32 = 273;
pub const BTN_MIDDLE: u32 = 274;

/// A rectangle in logical coordinates of an output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl LogicalRect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> LogicalRect {
        LogicalRect { x, y, width, height }
    }
}

/// What a key or button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Press {
    Pressed,
    Released,
    /// Press, then release.
    Tap,
}

impl Press {
    fn as_str(self) -> &'static str {
        match self {
            Press::Pressed => "pressed",
            Press::Released => "released",
            Press::Tap => "tap",
        }
    }
}

/// An error reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CtlError {
    pub code: String,
    pub message: String,
}

impl fmt::Display for CtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// `readback`'s answer: the PNG's size and encoding (`srgb8` or `pq16`).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ReadbackInfo {
    pub width: u32,
    pub height: u32,
    pub encoding: String,
}

/// `frame-counters`' answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct FrameCounters {
    pub rendered: u64,
    pub presented: u64,
}

/// `anim-state`'s answer: what animates on the display.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct AnimState {
    /// Something animates (a still display is not).
    pub active: bool,
    /// Animations running: windows, ghosts and slides.
    pub count: u64,
    /// Ghosts held (closed or minimized windows, a workspace slid away from).
    pub ghosts: u64,
    /// Animations begun since Skarn started.
    pub started: u64,
    /// Animations ended.
    pub finished: u64,
    /// Frames drawn with animated elements.
    pub frames: u64,
}

/// The draws of one kind and the pixels their scissors covered, in `damage-stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct PassCounts {
    pub draws: u64,
    pub area: u64,
}

/// What the renderer's scissors covered, per pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Scissored {
    pub clear: PassCounts,
    pub solid: PassCounts,
    pub texture: PassCounts,
    pub shadow: PassCounts,
    /// The composites of blurred backdrops in the display frame (EFX.13).
    #[serde(default)]
    pub backdrop: PassCounts,
    /// The blur chains' passes, into the backdrops' private images (EFX.13).
    #[serde(default)]
    pub blur: PassCounts,
    pub total: PassCounts,
}

/// Renders started, by cause, and the flips that retired frames.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Wakeups {
    pub repaint: u64,
    pub after_flip: u64,
    pub animation: u64,
    pub retry: u64,
    pub deferred: u64,
    pub flip: u64,
}

/// One output's counters in `damage-stats` (`src/backend/damage.rs`; areas are physical pixels).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct OutputDamage {
    pub output_px: u64,
    /// Renders that built the element list.
    pub renders: u64,
    /// Renders that produced a frame to queue.
    pub frames_rendered: u64,
    /// Frames handed to the display.
    pub frames_submitted: u64,
    /// Renders with nothing to show.
    pub empty_frames: u64,
    pub primary_frames: u64,
    pub scanout_frames: u64,
    pub plane_only_frames: u64,
    pub cursor_plane_frames: u64,
    pub damage_px_total: u64,
    pub damage_px_max: u64,
    pub damage_px_last: u64,
    pub last_rects: Vec<LogicalRect>,
    /// The bounding box of everything painted since the counters began (physical pixels).
    pub bounds: Option<LogicalRect>,
    pub scissored_total: Scissored,
    pub scissored_last: Scissored,
    pub scissored_px_max: u64,
    pub wakeups: Wakeups,
}

impl OutputDamage {
    /// The damaged area of all frames since the counters were last reset, as a fraction of one
    /// output's worth of pixels.
    pub fn damage_fraction(&self) -> f64 {
        self.damage_px_total as f64 / self.output_px.max(1) as f64
    }

    /// The scissored area of all frames since the counters were last reset, as a fraction of one
    /// output's worth of pixels.
    pub fn scissored_fraction(&self) -> f64 {
        self.scissored_total.total.area as f64 / self.output_px.max(1) as f64
    }
}

/// `damage-stats`' answer: every output's counters by name.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct DamageStats {
    pub outputs: BTreeMap<String, OutputDamage>,
}

impl DamageStats {
    /// The counters of `output`; panics when Skarn has no such output.
    pub fn of(&self, output: &str) -> &OutputDamage {
        self.outputs.get(output).unwrap_or_else(|| panic!("damage-stats has no output {output}"))
    }
}

/// One backdrop of the last list in `effects-state` (`src/effects/stats.rs`).
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct BackdropInfo {
    /// The element id of the surface it belongs to (opaque; stable while the surface lives).
    pub owner: String,
    /// What it blurs: disjoint rectangles, physical pixels of the output.
    pub shape: Vec<LogicalRect>,
    pub levels: u32,
    pub offset: f32,
    pub reach: u32,
    pub xray: bool,
    pub alpha: f32,
    /// `current`, `pending` or `none`.
    pub state: String,
    /// `new`, `key` or `beneath`: why the job behind its picture ran (or is owed).
    pub reason: Option<String>,
}

/// The GPU time of the blur chains (`SKARN_EFFECTS_TIMING=1`; zeroes otherwise).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct GpuTime {
    pub chains: u64,
    pub total_ns: u64,
    pub last_ns: u64,
    pub max_ns: u64,
}

/// One output's effects counters in `effects-state`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct OutputEffects {
    pub backdrops: usize,
    pub planned_jobs: usize,
    /// Jobs run (an `S` draw and a chain each).
    pub jobs: u64,
    pub job_pixels: u64,
    pub cache_hits: u64,
    pub budget_deferred: u64,
    pub pool_hits: u64,
    pub pool_misses: u64,
    pub pooled: usize,
    pub allocated_bytes: usize,
    pub refusals: u64,
    pub failures: u64,
    /// The reasons of the most recent jobs, oldest first, at most eight.
    pub reasons: Vec<String>,
    pub generation: u64,
    pub timing: bool,
    pub gpu: GpuTime,
    pub list: Vec<BackdropInfo>,
}

/// How often the rule engine ran (compositor-wide, never reset).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Evaluations {
    pub window: u64,
    pub layer: u64,
    pub panel: u64,
    pub skipped: u64,
}

/// `effects-state`'s answer: the rule engine's counters and every output's effects counters.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct EffectsState {
    /// The configuration generation of the rules.
    pub generation: u64,
    pub eval: Evaluations,
    pub outputs: BTreeMap<String, OutputEffects>,
}

impl EffectsState {
    /// The counters of `output`; panics when Skarn has no such output.
    pub fn of(&self, output: &str) -> &OutputEffects {
        self.outputs.get(output).unwrap_or_else(|| panic!("effects-state has no output {output}"))
    }
}

/// `panel-layout`'s answer (contract A13, 04 §2.2): what the panel shows on an output, in
/// logical coordinates of the output.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PanelLayout {
    /// `None` while the output shows no bar (none configured, a fullscreen window, locked).
    pub bar: Option<LogicalRect>,
    /// `shown` or `hidden`: the reactive bar's target (`[panel] visibility`).
    #[serde(default)]
    pub bar_visibility: String,
    /// Whether the bar is (going to be) flush and square under a maximized window.
    #[serde(default)]
    pub bar_flat: bool,
    /// Back to front: the bar's, the toasts', the popups', the lock's.
    pub anchors: Vec<Anchor>,
    pub popups: Vec<PanelSurface>,
    pub toasts: Vec<PanelSurface>,
    pub lock: PanelLock,
}

impl PanelLayout {
    /// The anchor called `key`, if it shows.
    pub fn anchor(&self, key: &str) -> Option<&Anchor> {
        self.anchors.iter().find(|anchor| anchor.key == key)
    }

    /// The popup whose surface is called `kind`, if it is open.
    pub fn popup(&self, kind: &str) -> Option<&PanelSurface> {
        self.popups.iter().find(|popup| popup.kind.as_deref() == Some(kind))
    }
}

/// A place on the panel a test names by its stable key (`launcher`, `pill:3`, `clock`, …).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Anchor {
    pub key: String,
    pub rect: LogicalRect,
    /// The text drawn, if any (a password field's dot count, never its text).
    #[serde(default)]
    pub label: Option<String>,
    /// Of `hover`, `pressed`, `open`, `selected`, `disabled`, `stale`, `focused`.
    pub state: Vec<String>,
}

impl Anchor {
    /// Whether it is in `state` (`"open"`, `"hover"`, …).
    pub fn is(&self, state: &str) -> bool {
        self.state.iter().any(|name| name == state)
    }

    /// Its centre, output-local: where a click on it goes (add the output's position for the
    /// pointer's global one).
    pub fn centre(&self) -> (f64, f64) {
        (
            f64::from(self.rect.x) + f64::from(self.rect.width) / 2.0,
            f64::from(self.rect.y) + f64::from(self.rect.height) / 2.0,
        )
    }
}

/// An open popup or toast: its surface's anchor key (`None` when it has none) and its card.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PanelSurface {
    pub kind: Option<String>,
    pub rect: LogicalRect,
}

/// The lock in `panel-layout`: S1's phase (`unlocked`, `locking`, `locked`, `abandoned`) and
/// whether it is the panel's own lock screen.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PanelLock {
    pub phase: String,
    pub internal: bool,
}

/// `panel-stats`' answer (04 §2.2.1): counters since Skarn started, never reset (take deltas).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PanelStats {
    pub enabled: bool,
    pub timer_wakeups: u64,
    pub layouts: u64,
    pub rasters: u64,
    pub max_apply_us: u64,
    /// Frames rendered with the panel, by output.
    pub frames: BTreeMap<String, u64>,
    /// The panel's damage in each output's last frame.
    pub last_damage: BTreeMap<String, Vec<LogicalRect>>,
    pub images: ImageCounts,
    pub helpers: Helpers,
}

impl PanelStats {
    /// The frames rendered with the panel on `output`.
    pub fn frames_of(&self, output: &str) -> u64 {
        self.frames.get(output).copied().unwrap_or(0)
    }
}

/// `panel-stats`' `images`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct ImageCounts {
    pub count: u64,
    pub bytes: u64,
}

/// `panel-stats`' `helpers`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Helpers {
    pub panel: HelperStats,
    pub auth: HelperStats,
}

/// A helper in `panel-stats`: its process, its services and (skarn-panel-helper's) its link and
/// replicas.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct HelperStats {
    /// `disabled`, `starting`, `running`, `restarting`, `failed`, `missing` or `outdated`.
    pub state: String,
    pub pid: Option<u32>,
    pub restarts: u32,
    pub version: Option<String>,
    #[serde(default)]
    pub packets_in: u64,
    #[serde(default)]
    pub packets_out: u64,
    /// `owned`, `taken:<comm>`, `off`, `ok`, `unavailable:<reason>`, `registered`, `ready` or
    /// `starting`, by service name.
    pub services: BTreeMap<String, String>,
    /// skarn-panel-helper's replicas by domain name.
    #[serde(default)]
    pub domains: BTreeMap<String, DomainStats>,
}

/// A replica in `panel-stats`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct DomainStats {
    pub synced: bool,
    pub stale: bool,
    pub objects: u64,
}

struct Inner {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
    /// Replies that came while another was awaited.
    early: HashMap<u64, Value>,
}

/// A connection to the test socket. Calls take `&self` and are serialised.
pub struct TestCtl {
    inner: Mutex<Inner>,
    path: PathBuf,
}

impl TestCtl {
    /// Connects to the socket at `path`.
    pub fn connect(path: &Path) -> io::Result<TestCtl> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
        let reader = BufReader::new(stream.try_clone()?);
        Ok(TestCtl {
            inner: Mutex::new(Inner {
                writer: stream,
                reader,
                next_id: 1,
                early: HashMap::new(),
            }),
            path: path.to_owned(),
        })
    }

    /// The socket's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Sends `verb` with the fields of `fields` (an object) and returns the `ok` object, or the
    /// error Skarn answered. Panics when the connection fails or no reply comes.
    pub fn request(&self, verb: &str, fields: Value) -> Result<Value, CtlError> {
        let mut inner = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let id = inner.next_id;
        inner.next_id += 1;
        let mut line = match fields {
            Value::Object(map) => map,
            Value::Null => serde_json::Map::new(),
            other => panic!("test socket fields must be an object, not {other}"),
        };
        line.insert("id".into(), id.into());
        line.insert("verb".into(), verb.into());
        let mut text = Value::Object(line).to_string();
        text.push('\n');
        inner
            .writer
            .write_all(text.as_bytes())
            .unwrap_or_else(|err| panic!("test socket: cannot send {verb}: {err}"));
        let reply = loop {
            if let Some(reply) = inner.early.remove(&id) {
                break reply;
            }
            let mut line = String::new();
            match inner.reader.read_line(&mut line) {
                Ok(0) => panic!("test socket: Skarn closed the connection while {verb} waited"),
                Ok(_) => {}
                Err(err) => panic!("test socket: no reply to {verb}: {err}"),
            }
            let reply: Value = serde_json::from_str(&line)
                .unwrap_or_else(|err| panic!("test socket: a reply is not JSON ({err}): {line}"));
            match reply.get("id").and_then(Value::as_u64) {
                Some(reply_id) if reply_id == id => break reply,
                Some(reply_id) => {
                    inner.early.insert(reply_id, reply);
                }
                None => panic!("test socket: a reply without an id: {line}"),
            }
        };
        parse_reply(reply)
    }

    /// [`TestCtl::request`], panicking on an error reply.
    pub fn call(&self, verb: &str, fields: Value) -> Value {
        self.request(verb, fields)
            .unwrap_or_else(|err| panic!("test socket: {verb} failed: {err}"))
    }

    /// `ping`: `{"version","headless":true}`.
    pub fn ping(&self) -> Value {
        self.call("ping", Value::Null)
    }

    /// Plugs in an output; `{"output","enabled"}`.
    pub fn output_add(&self, name: &str, width: i32, height: i32, hz: u32, hdr: bool) -> Value {
        self.call(
            "output-add",
            json!({ "name": name, "width": width, "height": height, "refresh_mhz": hz * 1000, "hdr": hdr }),
        )
    }

    /// Unplugs an output.
    pub fn output_remove(&self, output: &str) {
        self.call("output-remove", json!({ "output": output }));
    }

    /// Writes a PNG of what `output` shows (the pointer and Skarn's overlays included) to
    /// `path`, of `rect` (logical, output-local) or the whole output.
    pub fn readback(&self, output: &str, path: &Path, rect: Option<LogicalRect>) -> ReadbackInfo {
        let mut fields = json!({ "output": output, "path": path });
        if let Some(rect) = rect {
            fields["rect"] = serde_json::to_value(rect).unwrap();
        }
        serde_json::from_value(self.call("readback", fields)).expect("a malformed readback reply")
    }

    /// The output's frame counters.
    pub fn frame_counters(&self, output: &str) -> FrameCounters {
        serde_json::from_value(self.call("frame-counters", json!({ "output": output })))
            .expect("a malformed frame-counters reply")
    }

    /// What animates.
    pub fn anim_state(&self) -> AnimState {
        serde_json::from_value(self.call("anim-state", json!({}))).expect("a malformed anim-state reply")
    }

    /// Waits until every output went three frames without a render (at most 5 s).
    pub fn wait_idle(&self) {
        self.wait_idle_for(3, Duration::from_secs(5));
    }

    /// Waits until every output went `quiet_frames` frames without a render.
    pub fn wait_idle_for(&self, quiet_frames: u32, timeout: Duration) {
        self.call(
            "wait-idle",
            json!({ "quiet_frames": quiet_frames, "timeout_ms": timeout.as_millis() as u64 }),
        );
    }

    /// Puts the pointer at a global logical position.
    pub fn pointer_move(&self, x: f64, y: f64) {
        self.call("pointer-move", json!({ "x": x, "y": y }));
    }

    /// A mouse button (`BTN_LEFT`, …).
    pub fn pointer_button(&self, button: u32, press: Press) {
        self.call("pointer-button", json!({ "button": button, "state": press.as_str() }));
    }

    /// Moves the pointer to `(x, y)` and clicks the left button there.
    pub fn click(&self, x: f64, y: f64) {
        self.pointer_move(x, y);
        self.pointer_button(BTN_LEFT, Press::Tap);
    }

    /// A scroll of logical pixels; with `v120`, a wheel's.
    pub fn axis(&self, vertical: f64, horizontal: f64, v120: Option<i32>) {
        self.call(
            "axis",
            json!({ "vertical": vertical, "horizontal": horizontal, "v120": v120 }),
        );
    }

    /// A key by its Linux input code.
    pub fn key(&self, keycode: u32, press: Press) {
        self.call("key", json!({ "keycode": keycode, "state": press.as_str() }));
    }

    /// A chord such as `"Super+Shift+E"` or `"Escape"`, as `[binds]` writes it.
    pub fn chord(&self, chord: &str, press: Press) {
        let (name, mods) = split_chord(chord);
        self.call("keysym", json!({ "name": name, "mods": mods, "state": press.as_str() }));
    }

    /// Taps a chord.
    pub fn tap(&self, chord: &str) {
        self.chord(chord, Press::Tap);
    }

    /// Types `text` on the headless keyboard.
    pub fn type_text(&self, text: &str) {
        self.call("type", json!({ "text": text }));
    }

    /// `set-wall-clock` (contract A13): runs the panel's wall clock from `set`, or on the
    /// system's clock again with [`WallClockSet::system`]. Monotonic timers are untouched.
    pub fn set_wall_clock(&self, set: WallClockSet) {
        self.call("set-wall-clock", set.fields());
    }

    /// `panel-layout` (contract A13): the bar, the anchors, the open popups and toasts, and the
    /// lock on `output`. Panics with the panel off (`no-panel`): [`TestCtl::request`] expects it.
    pub fn panel_layout(&self, output: &str) -> PanelLayout {
        serde_json::from_value(self.call("panel-layout", json!({ "output": output })))
            .expect("a malformed panel-layout reply")
    }

    /// `panel-stats` (contract A13): the panel's counters and both helpers' states.
    pub fn panel_stats(&self) -> PanelStats {
        serde_json::from_value(self.call("panel-stats", Value::Null)).expect("a malformed panel-stats reply")
    }

    /// `damage-stats`: every output's damage and frame accounting.
    pub fn damage_stats(&self) -> DamageStats {
        serde_json::from_value(self.call("damage-stats", Value::Null)).expect("a malformed damage-stats reply")
    }

    /// `damage-stats` with `reset`: the counters as they stand, zeroed afterwards.
    pub fn damage_stats_reset(&self) -> DamageStats {
        serde_json::from_value(self.call("damage-stats", json!({ "reset": true })))
            .expect("a malformed damage-stats reply")
    }

    /// `effects-state`: every output's backdrops, blur jobs, cache and memory counters (EFX.13).
    pub fn effects_state(&self) -> EffectsState {
        serde_json::from_value(self.call("effects-state", Value::Null)).expect("a malformed effects-state reply")
    }

    /// `effects-state` with `reset`: the counters as they stand, zeroed afterwards.
    pub fn effects_state_reset(&self) -> EffectsState {
        serde_json::from_value(self.call("effects-state", json!({ "reset": true })))
            .expect("a malformed effects-state reply")
    }

    /// `dialog`: the polkit dialog that is open, or `None` when Skarn answers `no-dialog`. Panics
    /// on any other error (the panel off is one).
    pub fn dialog(&self) -> Option<DialogInfo> {
        match self.request("dialog", Value::Null) {
            Ok(reply) => Some(serde_json::from_value(reply).expect("a malformed dialog reply")),
            Err(err) if err.code == "no-dialog" => None,
            Err(err) => panic!("test socket: dialog failed: {err}"),
        }
    }
}

/// `dialog`'s answer: what the polkit dialog shows. Only the number of characters the field holds
/// is reported, never what was typed.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct DialogInfo {
    pub title: String,
    pub message: String,
    /// The dots in the password field.
    pub dots: usize,
    /// The line under the field (PAM's, or "Authentication failed, try again").
    pub line: Option<DialogLine>,
}

/// The line under the polkit dialog's field.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct DialogLine {
    pub text: String,
    pub error: bool,
}

/// Where `set-wall-clock` puts the panel's wall clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallClockSet {
    /// `None`: the system's clock (the other fields are then not sent).
    pub base: Option<WallClockBase>,
    /// The zone, seconds east of UTC (panel sessions run with `TZ=UTC`).
    pub utc_offset_s: i32,
    /// The time stands still instead of running on.
    pub frozen: bool,
}

/// Where the overridden time starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WallClockBase {
    /// At this Unix time, milliseconds.
    UnixMs(i64),
    /// At the system's time plus this, milliseconds.
    OffsetMs(i64),
}

impl WallClockSet {
    /// Back to the system's clock.
    pub const fn system() -> WallClockSet {
        WallClockSet {
            base: None,
            utc_offset_s: 0,
            frozen: false,
        }
    }

    /// From Unix time `unix_ms` on, in UTC.
    pub const fn at(unix_ms: i64) -> WallClockSet {
        WallClockSet {
            base: Some(WallClockBase::UnixMs(unix_ms)),
            utc_offset_s: 0,
            frozen: false,
        }
    }

    /// The system's time plus `ms`, in UTC.
    pub const fn offset(ms: i64) -> WallClockSet {
        WallClockSet {
            base: Some(WallClockBase::OffsetMs(ms)),
            utc_offset_s: 0,
            frozen: false,
        }
    }

    /// In the zone `utc_offset_s` seconds east of UTC.
    pub const fn utc_offset(self, utc_offset_s: i32) -> WallClockSet {
        WallClockSet { utc_offset_s, ..self }
    }

    /// Standing still.
    pub const fn frozen(self) -> WallClockSet {
        WallClockSet { frozen: true, ..self }
    }

    /// The verb's fields.
    fn fields(&self) -> Value {
        match self.base {
            None => json!({}),
            Some(WallClockBase::UnixMs(unix_ms)) => {
                json!({ "unix_ms": unix_ms, "utc_offset_s": self.utc_offset_s, "frozen": self.frozen })
            }
            Some(WallClockBase::OffsetMs(ms)) => {
                json!({ "offset_ms": ms, "utc_offset_s": self.utc_offset_s, "frozen": self.frozen })
            }
        }
    }
}

/// A reply's `ok` object or its error.
fn parse_reply(reply: Value) -> Result<Value, CtlError> {
    if let Some(ok) = reply.get("ok") {
        return Ok(ok.clone());
    }
    let error = reply
        .get("error")
        .unwrap_or_else(|| panic!("test socket: neither ok nor error: {reply}"));
    let text = |key: &str| error.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
    Err(CtlError {
        code: text("code"),
        message: text("message"),
    })
}

/// Splits `"Super+Shift+E"` into the keysym's name (`"e"`: a letter by its unshifted keysym,
/// as the chord's Shift is a modifier of its own) and the socket's modifier names.
fn split_chord(chord: &str) -> (String, Vec<&'static str>) {
    let mut parts: Vec<&str> = chord.split('+').collect();
    // `"Super+plus"` is written with the keysym's name; a trailing `+` means the key itself.
    let key = if chord.ends_with("++") {
        parts.truncate(parts.len() - 2);
        "plus"
    } else {
        parts.pop().unwrap_or_default()
    };
    let mods = parts
        .iter()
        .map(|part| match part.to_ascii_lowercase().as_str() {
            "super" | "logo" | "mod4" | "win" => "super",
            "ctrl" | "control" => "ctrl",
            "alt" | "mod1" => "alt",
            "shift" => "shift",
            other => panic!("unknown modifier {other:?} in {chord:?}"),
        })
        .collect();
    let key = if key.len() == 1 && key.chars().all(|c| c.is_ascii_alphabetic()) {
        key.to_ascii_lowercase()
    } else {
        key.to_owned()
    };
    (key, mods)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chords_split_into_a_keysym_and_modifiers() {
        assert_eq!(split_chord("Super+Shift+E"), ("e".into(), vec!["super", "shift"]));
        assert_eq!(split_chord("Escape"), ("Escape".into(), vec![]));
        assert_eq!(split_chord("Ctrl+Alt+F2"), ("F2".into(), vec!["ctrl", "alt"]));
        assert_eq!(
            split_chord("Super+Ctrl+Alt+Shift+1"),
            ("1".into(), vec!["super", "ctrl", "alt", "shift"])
        );
        assert_eq!(split_chord("Alt+F4"), ("F4".into(), vec!["alt"]));
    }

    #[test]
    fn wall_clock_sets_are_the_verbs_fields() {
        assert_eq!(WallClockSet::system().fields(), json!({}));
        assert_eq!(
            WallClockSet::at(1_790_517_910_000).fields(),
            json!({ "unix_ms": 1_790_517_910_000_i64, "utc_offset_s": 0, "frozen": false })
        );
        assert_eq!(
            WallClockSet::offset(65_000).utc_offset(-18_000).frozen().fields(),
            json!({ "offset_ms": 65_000, "utc_offset_s": -18_000, "frozen": true })
        );
    }

    /// The panel verbs' replies as Skarn writes them (`src/backend/testctl.rs`).
    #[test]
    fn effects_state_decodes_and_damage_stats_keeps_decoding_without_the_new_passes() {
        let state: EffectsState = serde_json::from_value(json!({
            "generation": 2,
            "eval": {"window": 3, "layer": 1, "panel": 0, "skipped": 4},
            "outputs": {"HEADLESS-1": {
                "backdrops": 1, "planned_jobs": 1, "jobs": 2, "job_pixels": 345600, "cache_hits": 5,
                "budget_deferred": 0, "pool_hits": 1, "pool_misses": 1, "pooled": 0,
                "allocated_bytes": 2097152, "refusals": 0, "failures": 0, "reasons": ["new", "beneath"],
                "generation": 1, "timing": true,
                "gpu": {"chains": 2, "total_ns": 130000, "last_ns": 40000, "max_ns": 90000},
                "list": [{"owner": "Id(1)", "shape": [{"x": 200, "y": 200, "width": 400, "height": 300}],
                          "levels": 3, "offset": 1.5, "reach": 39, "xray": false, "alpha": 1.0,
                          "state": "current", "reason": "beneath"}]
            }}
        }))
        .unwrap();
        let out = state.of("HEADLESS-1");
        assert_eq!((state.generation, state.eval.skipped, out.jobs, out.gpu.max_ns), (2, 4, 2, 90000));
        assert_eq!(out.list[0].shape, [LogicalRect::new(200, 200, 400, 300)]);
        assert_eq!(out.list[0].reason.as_deref(), Some("beneath"));

        // DMG.1's reply from before the two passes existed.
        let old: Scissored = serde_json::from_value(json!({
            "clear": {"draws": 1, "area": 2}, "solid": {"draws": 0, "area": 0},
            "texture": {"draws": 0, "area": 0}, "shadow": {"draws": 0, "area": 0},
            "total": {"draws": 1, "area": 2}
        }))
        .unwrap();
        assert_eq!((old.backdrop, old.blur), (PassCounts::default(), PassCounts::default()));
    }

    #[test]
    fn panel_replies_decode() {
        let layout: PanelLayout = serde_json::from_value(json!({
            "bar": {"x": 0, "y": 674, "width": 1280, "height": 46},
            "anchors": [
                {"key": "clock", "rect": {"x": 1200, "y": 677, "width": 70, "height": 40}, "state": ["open"]},
                {"key": "polkit:field", "rect": {"x": 10, "y": 20, "width": 200, "height": 32}, "label": "4",
                 "state": ["focused"]}
            ],
            "popups": [{"kind": "calendar", "rect": {"x": 900, "y": 300, "width": 360, "height": 369}}],
            "toasts": [{"kind": null, "rect": {"x": 900, "y": 10, "width": 360, "height": 80}}],
            "lock": {"phase": "unlocked", "internal": false}
        }))
        .unwrap();
        let clock = layout.anchor("clock").unwrap();
        assert!(clock.is("open") && !clock.is("hover"));
        assert_eq!(clock.label, None);
        assert_eq!(clock.centre(), (1235.0, 697.0));
        assert_eq!(layout.anchor("polkit:field").unwrap().label.as_deref(), Some("4"));
        assert_eq!(
            layout.popup("calendar").unwrap().rect,
            LogicalRect::new(900, 300, 360, 369)
        );
        assert_eq!(layout.toasts[0].kind, None);
        assert_eq!(layout.lock.phase, "unlocked");
        assert!(layout.anchor("launcher").is_none());
        let hidden: PanelLayout = serde_json::from_value(json!({
            "bar": null, "anchors": [], "popups": [], "toasts": [],
            "lock": {"phase": "locked", "internal": true}
        }))
        .unwrap();
        assert_eq!(hidden.bar, None);

        let stats: PanelStats = serde_json::from_value(json!({
            "enabled": true, "timer_wakeups": 12, "layouts": 40, "rasters": 18, "max_apply_us": 850,
            "frames": {"HEADLESS-1": 31},
            "last_damage": {"HEADLESS-1": [{"x": 1210, "y": 674, "width": 58, "height": 46}]},
            "images": {"count": 7, "bytes": 1843200},
            "helpers": {
                "panel": {"state": "running", "pid": 4242, "restarts": 0, "version": "0.1.0",
                          "packets_in": 310, "packets_out": 22,
                          "services": {"notifications": "owned", "pipewire": "ok"},
                          "domains": {"apps": {"synced": true, "stale": false, "objects": 120}}},
                "auth": {"state": "running", "pid": 4243, "restarts": 0, "version": "0.1.0",
                         "services": {"polkit-agent": "registered", "pam": "ready"}}
            }
        }))
        .unwrap();
        assert_eq!(stats.frames_of("HEADLESS-1"), 31);
        assert_eq!(stats.frames_of("HEADLESS-2"), 0);
        assert_eq!(stats.last_damage["HEADLESS-1"], [LogicalRect::new(1210, 674, 58, 46)]);
        assert_eq!(stats.helpers.panel.pid, Some(4242));
        assert_eq!(stats.helpers.panel.domains["apps"].objects, 120);
        assert_eq!(stats.helpers.auth.services["pam"], "ready");
        assert_eq!(stats.helpers.auth.packets_in, 0);

        let dialog: DialogInfo = serde_json::from_value(json!({
            "title": "Authentication required", "message": "Test wants to act", "dots": 3,
            "line": {"text": "Authentication failed, try again", "error": true}
        }))
        .unwrap();
        assert_eq!(dialog.dots, 3);
        assert!(dialog.line.unwrap().error);
    }

    #[test]
    fn replies_are_ok_or_errors() {
        assert_eq!(parse_reply(json!({"id": 1, "ok": {"a": 1}})), Ok(json!({"a": 1})));
        assert_eq!(
            parse_reply(json!({"id": 1, "error": {"code": "busy", "message": "two in flight"}})),
            Err(CtlError {
                code: "busy".into(),
                message: "two in flight".into()
            })
        );
    }

    /// A fake socket that answers the second request before the first: replies are matched by
    /// id, not by order.
    #[test]
    fn replies_are_matched_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut writer = stream;
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let first: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(first["verb"], "readback");
            writer
                .write_all(b"{\"id\":2,\"ok\":{\"rendered\":5,\"presented\":4}}\n")
                .unwrap();
            writer
                .write_all(b"{\"id\":1,\"ok\":{\"width\":8,\"height\":4,\"encoding\":\"srgb8\"}}\n")
                .unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            let second: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(second["verb"], "frame-counters");
        });
        let ctl = TestCtl::connect(&path).unwrap();
        let info = ctl.readback("A", Path::new("/tmp/a.png"), Some(LogicalRect::new(0, 0, 8, 4)));
        assert_eq!(info.width, 8);
        assert_eq!(
            ctl.frame_counters("A"),
            FrameCounters {
                rendered: 5,
                presented: 4
            }
        );
        server.join().unwrap();
    }
}
