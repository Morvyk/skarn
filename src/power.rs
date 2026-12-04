//! Output power (DPMS, 01 §11): switching outputs off and back on, wlr-output-power-management-v1,
//! the `set-output-power` action and waking up on input.
//!
//! **Off** disables the output's CRTC through the DRM compositor (`clear()`); a flip still in
//! flight is waited for first, since an atomic modeset while one is outstanding fails
//! ([`PowerState::request_off`], applied by `frame_finish`). A headless output stops rendering and
//! its target goes black, so a readback of it shows what a dark screen shows. While an output is
//! off nothing is rendered for it and its captures stall, as the screen does; a 1 Hz pacer runs
//! the frame-callback, fifo and commit-timing bookkeeping of a repaint instead, so clients waiting
//! on the output make slow progress rather than hanging (covered windows already get frame
//! callbacks once a second). A colour state asked for while it is off is held
//! ([`PowerState::held_color`]) and applied on the way back on: a connector-property commit on a
//! disabled CRTC is not attempted.
//!
//! **Staying off** takes work: the session's activation after a VT switch re-reads each CRTC
//! from the kernel, as the other VT left it (lit), and the output manager's bandwidth fallbacks
//! (a hotplug, a mode change, an output going away) commit a frame on every compositor of the
//! device, a cleared one included. After each of those [`Skarn::reclear_powered_off`] clears
//! the outputs that are off again.
//!
//! **On** drops the swapchain's buffers and renders: the next queued frame re-enables the CRTC
//! (a modeset), with the connector's colour properties checked after it and a held colour state
//! applied first.
//!
//! **Waking:** physical input and virtual devices ([`Skarn::on_user_activity`]) turn every output
//! that is off back on, whoever switched it off, as `[idle] wake_on_key` and `wake_on_pointer`
//! say. Only a key going down wakes: the release of the key that ran `set-output-power off` (a
//! bind, Enter after `skarn msg`) must not light the screens again at once. The IPC's input
//! actions and the typist are no activity, so a script never lights the screens.

use std::{
    fmt,
    sync::Mutex,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use skarn_ipc::{action::Toggle, ActionReply, ErrorBody, ErrorCode, OutputRef};
use smithay::{
    backend::{
        drm::{DrmError, DrmNode},
        renderer::element::RenderElementStates,
    },
    output::{Output, WeakOutput},
    reexports::{
        calloop::{
            timer::{TimeoutAction, Timer},
            RegistrationToken,
        },
        drm::control::crtc,
        wayland_protocols_wlr::output_power_management::v1::server::{
            zwlr_output_power_manager_v1::{self, ZwlrOutputPowerManagerV1},
            zwlr_output_power_v1::{self, ZwlrOutputPowerV1},
        },
        wayland_server::{
            backend::{ClientId, GlobalId},
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        },
    },
};
use tracing::{debug, error, info, warn};

use crate::{
    backend::{device::OutputId, surface::RenderFailure},
    capture::policy::{client_class, may_control_output_power},
    hooks::ActivityKind,
    state::Skarn,
};

/// How often the pacer of an output that is off runs the bookkeeping of a repaint.
pub const PACER_INTERVAL: Duration = Duration::from_secs(1);

/// The version of `zwlr_output_power_manager_v1` Skarn offers.
const MANAGER_VERSION: u32 = 1;

/// Whether an output is lit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputPower {
    /// Lit: the output shows the session.
    #[default]
    On,
    /// Switched off (its CRTC disabled).
    Off,
}

impl OutputPower {
    /// For the log: `"on"` or `"off"`.
    pub fn as_str(self) -> &'static str {
        match self {
            OutputPower::On => "on",
            OutputPower::Off => "off",
        }
    }
}

/// Who switched an output's power.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerCause {
    /// An IPC client (`set-output-power`).
    Ipc,
    /// A wlr-output-power-management client (an idle daemon).
    Protocol,
    /// A key or pointer binding.
    Bind,
    /// Input woke the outputs up.
    Wake,
    /// `[idle] screen_off_after` passed without input (the panel's idle timer, S2 CMP.14).
    Idle,
    /// The output it mirrors went off or came on ([`crate::mirror`]).
    Mirror,
}

impl fmt::Display for PowerCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            PowerCause::Ipc => "ipc",
            PowerCause::Protocol => "wlr-output-power",
            PowerCause::Bind => "binding",
            PowerCause::Wake => "wake",
            PowerCause::Idle => "idle",
            PowerCause::Mirror => "mirror",
        })
    }
}

/// `[idle]`: what wakes outputs that are off, and the native panel's idle timers. The wake keys
/// are output power's; the idle notifier's timeouts belong to its clients, not to configuration.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct IdleConfig {
    /// A key press turns outputs that are off back on.
    pub wake_on_key: bool,
    /// Pointer motion, a button or a scroll turns outputs that are off back on.
    pub wake_on_pointer: bool,
    /// Seconds without physical input before the native lock, 0 = never. Only with `[general]
    /// panel = true` (04 D5): the lock is the panel's, and without the panel an idle daemon of
    /// the user's (the Quickshell port's `IdleMonitor`) does this, as in S1.
    #[serde(deserialize_with = "idle_seconds::lock_after")]
    pub lock_after: u32,
    /// Seconds without physical input before every output goes off, 0 = never. Only with the
    /// panel on, like `lock_after`.
    #[serde(deserialize_with = "idle_seconds::screen_off_after")]
    pub screen_off_after: u32,
    /// Hold `lock_after` off while a window is fullscreen and covers its output (the explicit
    /// lock action still locks at once). `screen_off_after` has its own key.
    pub lock_inhibit_fullscreen: bool,
    /// Hold `lock_after` off while an MPRIS player on the session bus is playing (paused or
    /// stopped ones do not). `screen_off_after` has its own key.
    pub lock_inhibit_mpris: bool,
    /// Hold `screen_off_after` off while a window is fullscreen and covers its output and the
    /// session is not locked (a film, a game played with a controller).
    pub screen_off_inhibit_fullscreen: bool,
    /// Hold `screen_off_after` off while an MPRIS player on the session bus is playing and the
    /// session is not locked.
    pub screen_off_inhibit_mpris: bool,
}

impl Default for IdleConfig {
    fn default() -> Self {
        IdleConfig {
            wake_on_key: true,
            wake_on_pointer: true,
            lock_after: 300,
            screen_off_after: 600,
            lock_inhibit_fullscreen: true,
            lock_inhibit_mpris: true,
            screen_off_inhibit_fullscreen: true,
            screen_off_inhibit_mpris: true,
        }
    }
}

impl IdleConfig {
    /// The longest idle timeout, a day: anything longer is a typo rather than a wish (04 §1.4).
    pub const MAX_SECONDS: u32 = 86_400;

    /// For `--check-config`.
    pub fn describe(&self) -> String {
        format!(
            "wake_on_key={} wake_on_pointer={} lock_after={} screen_off_after={} lock_inhibit_fullscreen={} lock_inhibit_mpris={} screen_off_inhibit_fullscreen={} screen_off_inhibit_mpris={}",
            self.wake_on_key,
            self.wake_on_pointer,
            self.lock_after,
            self.screen_off_after,
            self.lock_inhibit_fullscreen,
            self.lock_inhibit_mpris,
            self.screen_off_inhibit_fullscreen,
            self.screen_off_inhibit_mpris
        )
    }

    /// How long without input before the native lock; `None` when it never locks by itself.
    pub fn lock_timeout(&self) -> Option<Duration> {
        (self.lock_after > 0).then(|| Duration::from_secs(self.lock_after.into()))
    }

    /// How long without input before the outputs go off; `None` when they never go off by
    /// themselves.
    pub fn screen_off_timeout(&self) -> Option<Duration> {
        (self.screen_off_after > 0).then(|| Duration::from_secs(self.screen_off_after.into()))
    }
}

/// The range checks of `[idle]`'s timeouts, as `deserialize_with` functions: the key's name goes
/// into the message, since the error itself only carries the value's line and column. Read as an
/// `i64` so a negative value gets the same message as one that is too large.
mod idle_seconds {
    use serde::{de, Deserialize, Deserializer};

    use super::IdleConfig;

    fn checked<'de, D: Deserializer<'de>>(deserializer: D, key: &str) -> Result<u32, D::Error> {
        let value = i64::deserialize(deserializer)?;
        match u32::try_from(value) {
            Ok(seconds) if seconds <= IdleConfig::MAX_SECONDS => Ok(seconds),
            _ => Err(de::Error::custom(format!(
                "{key} {value} is outside 0 ..= {} (seconds; 0 = never)",
                IdleConfig::MAX_SECONDS
            ))),
        }
    }

    pub fn lock_after<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
        checked(deserializer, "lock_after")
    }

    pub fn screen_off_after<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
        checked(deserializer, "screen_off_after")
    }
}

/// Whether input of `kind` wakes outputs that are off under `idle`. `keys_held`: some key was
/// already down before this key event, which is then the release of a key (or a key pressed
/// while another is held): only a key going down on an idle keyboard wakes, so the release of
/// the keys that switched the outputs off does not switch them straight back on.
pub fn wake_due(kind: ActivityKind, idle: &IdleConfig, keys_held: bool) -> bool {
    match kind {
        ActivityKind::Key => idle.wake_on_key && !keys_held,
        ActivityKind::Pointer => idle.wake_on_pointer,
    }
}

/// What `"toggle"` means (01 §11.3): every output on if any is off, else every one off.
pub fn toggle_target(any_off: bool) -> OutputPower {
    if any_off {
        OutputPower::On
    } else {
        OutputPower::Off
    }
}

/// What a request to switch an output off has to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OffStep {
    /// It is off, or goes off once its flip completes.
    Nothing,
    /// A flip is in flight: the output goes off when it completes (`frame_finish`).
    Deferred,
    /// Clear the CRTC now.
    Clear,
}

/// What a request to switch an output on has to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OnStep {
    /// It is on.
    Nothing,
    /// It was going off after its flip: it stays on.
    Cancelled,
    /// It was off: re-enable it.
    Enable,
}

/// One output's power, in its backend state (`SurfaceData::power`). Starts on.
#[derive(Debug, Default)]
pub struct PowerState {
    /// Whether the output is lit.
    pub mode: OutputPower,
    /// A mode waiting for the flip in flight (only ever `Off`).
    pub pending: Option<OutputPower>,
    /// The 1 Hz frame-callback timer while the output is off.
    pacer: Option<RegistrationToken>,
    /// A colour change arrived while the output was off (it waits in the colour state's
    /// `pending` for the way back on).
    pub held_color: bool,
    /// When the output was switched back on, until its first frame is on screen (logged: a
    /// driver may take long over the modeset).
    woke_at: Option<Instant>,
}

impl PowerState {
    /// Off was asked for; `frame_pending`: a flip is in flight.
    pub fn request_off(&mut self, frame_pending: bool) -> OffStep {
        if self.mode == OutputPower::Off || self.pending == Some(OutputPower::Off) {
            return OffStep::Nothing;
        }
        if frame_pending {
            self.pending = Some(OutputPower::Off);
            return OffStep::Deferred;
        }
        OffStep::Clear
    }

    /// The CRTC was cleared (or the device is inactive and it will be on activation).
    pub fn switched_off(&mut self) {
        self.mode = OutputPower::Off;
        self.pending = None;
        self.woke_at = None;
    }

    /// Clearing the CRTC failed: the output stays on.
    pub fn off_failed(&mut self) {
        self.pending = None;
    }

    /// On was asked for.
    pub fn request_on(&mut self) -> OnStep {
        match self.mode {
            OutputPower::On if self.pending.take().is_some() => OnStep::Cancelled,
            OutputPower::On => OnStep::Nothing,
            OutputPower::Off => {
                self.mode = OutputPower::On;
                self.pending = None;
                self.held_color = false;
                OnStep::Enable
            }
        }
    }

    /// The flip the output waited for completed: whether it goes off now.
    pub fn flip_done(&mut self) -> bool {
        self.pending.take() == Some(OutputPower::Off)
    }

    /// A colour state was asked for: whether it is held for the way back on (the output is off).
    pub fn hold_color(&mut self) -> bool {
        if self.mode == OutputPower::Off {
            self.held_color = true;
        }
        self.held_color
    }

    /// Whether the output is off.
    pub fn is_off(&self) -> bool {
        self.mode == OutputPower::Off
    }

    /// The first frame after the way back on is on screen: how long it took, once.
    pub fn first_frame_presented(&mut self) -> Option<Duration> {
        self.woke_at.take().map(|woke_at| woke_at.elapsed())
    }

    /// The pacer's token, for removal with the output's other timers.
    pub fn take_pacer(&mut self) -> Option<RegistrationToken> {
        self.pacer.take()
    }
}

/// The wlr-output-power-management global and its live `zwlr_output_power_v1` objects.
#[derive(Debug)]
pub struct OutputPowerState {
    #[allow(dead_code)] // Kept for the global's lifetime; never removed.
    global: GlobalId,
    /// Every object that is not inert, for the `mode` events.
    objects: Vec<ZwlrOutputPowerV1>,
}

impl OutputPowerState {
    /// Creates `zwlr_output_power_manager_v1`, visible to the clients
    /// [`may_control_output_power`] lets through.
    pub fn new(dh: &DisplayHandle) -> OutputPowerState {
        OutputPowerState {
            global: dh.create_global::<Skarn, ZwlrOutputPowerManagerV1, ()>(MANAGER_VERSION, ()),
            objects: Vec::new(),
        }
    }
}

/// What a `zwlr_output_power_v1` carries: its output, until the output goes (then it is inert).
#[derive(Debug)]
pub struct OutputPowerData {
    output: Mutex<Option<WeakOutput>>,
}

impl OutputPowerData {
    fn output(&self) -> Option<Output> {
        self.output
            .lock()
            .ok()
            .and_then(|output| output.as_ref().and_then(WeakOutput::upgrade))
    }

    fn is_for(&self, output: &Output) -> bool {
        self.output().as_ref() == Some(output)
    }

    fn forget(&self) {
        if let Ok(mut output) = self.output.lock() {
            *output = None;
        }
    }
}

fn wire_mode(mode: OutputPower) -> zwlr_output_power_v1::Mode {
    match mode {
        OutputPower::On => zwlr_output_power_v1::Mode::On,
        OutputPower::Off => zwlr_output_power_v1::Mode::Off,
    }
}

impl Skarn {
    /// Whether `output` is lit. An output without backend state (not set up yet, or in a test
    /// without a backend) counts as on.
    pub fn output_power(&self, output: &Output) -> OutputPower {
        self.power_of(output).map_or(OutputPower::On, |power| power.mode)
    }

    fn power_of(&self, output: &Output) -> Option<&PowerState> {
        let id = output.user_data().get::<OutputId>()?;
        self.backend
            .devices
            .get(&id.node)?
            .surfaces
            .get(&id.crtc)
            .map(|surface| &surface.power)
    }

    /// Every output with backend state, in the space's order.
    fn powered_outputs(&self) -> Vec<Output> {
        self.backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .map(|surface| surface.output.clone())
            .collect()
    }

    /// Whether some output is off.
    pub fn any_output_off(&self) -> bool {
        self.backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .any(|surface| surface.power.is_off())
    }

    /// Switches `output` off or on for `cause` (01 §11.1). An output whose flip is in flight
    /// goes off when it completes; one that is off already (or on) is left as it is.
    pub fn set_output_power(&mut self, output: &Output, mode: OutputPower, cause: PowerCause) {
        let Some(id) = output.user_data().get::<OutputId>().copied() else {
            debug!(output = output.name(), "no backend state: power left alone");
            return;
        };
        match mode {
            OutputPower::Off => self.power_off(id.node, id.crtc, cause),
            OutputPower::On => self.power_on(id.node, id.crtc, cause),
        }
        // Its mirrors go dark and come back with it: a picture nothing draws any more is
        // nothing to keep showing.
        for mirror in self.mirrors_of(&output.name()) {
            if let Some(id) = mirror.user_data().get::<OutputId>().copied() {
                match mode {
                    OutputPower::Off => self.power_off(id.node, id.crtc, PowerCause::Mirror),
                    OutputPower::On => self.power_on(id.node, id.crtc, PowerCause::Mirror),
                }
            }
        }
    }

    /// Switches every output off or on for `cause`.
    pub fn set_all_outputs_power(&mut self, mode: OutputPower, cause: PowerCause) {
        for output in self.powered_outputs() {
            self.set_output_power(&output, mode, cause);
        }
    }

    fn power_off(&mut self, node: DrmNode, crtc: crtc::Handle, cause: PowerCause) {
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return;
        };
        match surface.power.request_off(surface.frame_pending()) {
            OffStep::Nothing => {}
            OffStep::Deferred => {
                info!(output = surface.output.name(), %cause, "powering the output off after the flip in flight");
            }
            OffStep::Clear => {
                info!(output = surface.output.name(), %cause, "powering the output off");
                self.power_off_now(node, crtc);
            }
        }
    }

    /// Clears the CRTC of `crtc` now (no flip may be in flight): the output goes dark, stops
    /// rendering and gets its pacer. Also called by `frame_finish` for an off that waited for
    /// the flip.
    pub(crate) fn power_off_now(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            return;
        };
        let output = surface.output.clone();
        match surface.sink.set_power(false, &mut device.renderer) {
            Ok(()) => {}
            // Paused: the activation clears it (`reclear_powered_off`), as it would re-light it.
            Err(RenderFailure::DeviceInactive) => {
                debug!(
                    output = output.name(),
                    "device inactive: the CRTC is cleared on activation"
                );
            }
            Err(RenderFailure::Other(message)) => {
                error!(output = output.name(), "cannot power the output off: {message}");
                surface.power.off_failed();
                return;
            }
            Err(_) => {
                error!(output = output.name(), "cannot power the output off");
                surface.power.off_failed();
                return;
            }
        }
        surface.power.switched_off();
        let mirror = surface.mirror.is_some();
        let timers = surface.stop_repainting();
        for token in timers {
            self.handle.remove(token);
        }
        if mirror {
            // No client has a surface on a mirror: nothing to pace, nobody to tell. A mirror
            // that went dark shows no unlocked picture, which the lock may be waiting for.
            self.lock_check();
            return;
        }
        self.arm_pacer(node, crtc);
        self.on_output_power_changed(&output, false);
    }

    fn power_on(&mut self, node: DrmNode, crtc: crtc::Handle, cause: PowerCause) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            return;
        };
        let output = surface.output.clone();
        match surface.power.request_on() {
            OnStep::Nothing => return,
            OnStep::Cancelled => {
                info!(output = output.name(), %cause, "the output stays on");
                return;
            }
            OnStep::Enable => {}
        }
        info!(output = output.name(), %cause, "powering the output on");
        if let Some(token) = surface.power.take_pacer() {
            self.handle.remove(token);
        }
        if let Err(RenderFailure::Other(message)) = surface.sink.set_power(true, &mut device.renderer) {
            warn!(output = output.name(), "powering the output on: {message}");
        }
        surface.power.woke_at = Some(Instant::now());
        // Whatever the other master or the modeset did to Colorspace and HDR_OUTPUT_METADATA is
        // checked after the first frame.
        if surface.color.props.is_some() {
            surface.color.reapply = true;
        }
        let held = surface.color.pending.take();
        if let Some(held) = held {
            self.request_color_state(node, crtc, held.target, held.reason);
        }
        let render = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
            .is_some_and(|surface| surface.request_repaint());
        if render {
            self.schedule_render_now(node, crtc);
        }
        if self.mirror_of(&output.name()).is_none() {
            self.on_output_power_changed(&output, true);
        }
    }

    /// The flip of `crtc` completed (`frame_finish`): an off that waited for it happens now.
    /// Returns whether the output went off (no next frame is to be scheduled).
    pub(crate) fn power_flip_done(&mut self, node: DrmNode, crtc: crtc::Handle) -> bool {
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&node)
            .and_then(|device| device.surfaces.get_mut(&crtc))
        else {
            return false;
        };
        if let Some(took) = surface.power.first_frame_presented() {
            info!(
                output = surface.output.name(),
                ?took,
                "first frame on screen after powering on"
            );
        }
        if !surface.power.flip_done() {
            return false;
        }
        self.power_off_now(node, crtc);
        true
    }

    /// Clears the CRTCs of `node`'s outputs that are off again, after something re-enabled them
    /// behind Skarn's back: the session's activation (the kernel state the other VT left) and
    /// the output manager's bandwidth fallbacks, which commit a frame on every compositor of the
    /// device (01 §11.1).
    pub(crate) fn reclear_powered_off(&mut self, node: DrmNode) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        for surface in device.surfaces.values().filter(|surface| surface.power.is_off()) {
            let Some(drm_output) = surface.sink.drm() else {
                continue;
            };
            match drm_output.with_compositor(|compositor| compositor.clear()) {
                Ok(()) => debug!(output = surface.output.name(), "cleared the powered-off output again"),
                Err(DrmError::DeviceInactive) => {}
                Err(err) => warn!(output = surface.output.name(), "cannot keep the output off: {err}"),
            }
        }
    }

    fn arm_pacer(&mut self, node: DrmNode, crtc: crtc::Handle) {
        let timer = Timer::from_duration(PACER_INTERVAL);
        let token = self
            .handle
            .insert_source(timer, move |_, _, state| state.pace(node, crtc));
        match token {
            Ok(token) => {
                if let Some(surface) = self
                    .backend
                    .devices
                    .get_mut(&node)
                    .and_then(|device| device.surfaces.get_mut(&crtc))
                {
                    surface.power.pacer = Some(token);
                }
            }
            Err(err) => error!(
                "cannot arm the frame-callback pacer of a powered-off output: {}",
                err.error
            ),
        }
    }

    /// The pacer of an output that is off: the frame callbacks, fifo barriers and commit-timing
    /// deadlines of a repaint, without the render.
    fn pace(&mut self, node: DrmNode, crtc: crtc::Handle) -> TimeoutAction {
        let output = self
            .backend
            .devices
            .get(&node)
            .and_then(|device| device.surfaces.get(&crtc))
            .filter(|surface| surface.power.is_off())
            .map(|surface| surface.output.clone());
        let Some(output) = output else {
            return TimeoutAction::Drop;
        };
        let now = self.clock.now();
        self.pre_repaint(&output, now);
        self.post_repaint(&output, now, None, &RenderElementStates::default());
        TimeoutAction::ToDuration(PACER_INTERVAL)
    }

    /// Input woke the seat (the body of [`Skarn::on_user_activity`]): every output that is off
    /// goes back on if `[idle]` says this input wakes.
    pub(crate) fn power_wake(&mut self, kind: ActivityKind) {
        if !self.any_output_off() {
            return;
        }
        // Called before the key event reaches the keyboard: a key down now is a release (or a
        // press with another key held).
        let keys_held = kind == ActivityKind::Key
            && self
                .seat
                .get_keyboard()
                .is_some_and(|keyboard| !keyboard.pressed_keys().is_empty());
        if wake_due(kind, &self.config.idle, keys_held) {
            self.set_all_outputs_power(OutputPower::On, PowerCause::Wake);
        }
    }

    /// The `set-output-power` action (01 §11.3): `output` names one output, `"*"` every one;
    /// `"toggle"` switches every named output on if any of them is off, else every one off.
    /// Replies with the outputs acted on.
    pub fn set_output_power_action(
        &mut self,
        state: Toggle,
        output: &OutputRef,
        cause: PowerCause,
    ) -> Result<ActionReply, ErrorBody> {
        let outputs = self.powered_outputs();
        let targets: Vec<Output> = match output {
            OutputRef::All => outputs,
            reference => {
                let name = self.resolve_output_ref(reference)?;
                outputs.into_iter().filter(|output| output.name() == name).collect()
            }
        };
        if targets.is_empty() {
            return Err(ErrorBody::new(ErrorCode::NoOutputs, "no output to switch"));
        }
        let mode = match state {
            Toggle::On => OutputPower::On,
            Toggle::Off => OutputPower::Off,
            Toggle::Toggle => toggle_target(
                targets
                    .iter()
                    .any(|output| self.output_power(output) == OutputPower::Off),
            ),
        };
        for target in &targets {
            self.set_output_power(target, mode, cause);
        }
        Ok(ActionReply {
            outputs: Some(targets.iter().map(Output::name).collect()),
            ..ActionReply::default()
        })
    }

    /// `output` went off or on (the body of [`Skarn::on_output_power_changed`]): every
    /// `zwlr_output_power_v1` of it hears the new mode.
    pub(crate) fn output_power_changed(&mut self, output: &Output, on: bool) {
        let mode = wire_mode(if on { OutputPower::On } else { OutputPower::Off });
        for object in &self.output_power.objects {
            if object.data::<OutputPowerData>().is_some_and(|data| data.is_for(output)) {
                object.mode(mode);
            }
        }
    }

    /// `output` is going away: its `zwlr_output_power_v1` objects fail and become inert.
    pub(crate) fn output_power_removed(&mut self, output: &Output) {
        self.output_power.objects.retain(|object| {
            let Some(data) = object.data::<OutputPowerData>() else {
                return false;
            };
            if !data.is_for(output) {
                return true;
            }
            data.forget();
            object.failed();
            false
        });
    }
}

impl GlobalDispatch<ZwlrOutputPowerManagerV1, ()> for Skarn {
    fn bind(
        _state: &mut Skarn,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<ZwlrOutputPowerManagerV1>,
        _data: &(),
        init: &mut DataInit<'_, Skarn>,
    ) {
        init.init(resource, ());
    }

    fn can_view(client: Client, _data: &()) -> bool {
        may_control_output_power(client_class(&client))
    }
}

impl Dispatch<ZwlrOutputPowerManagerV1, ()> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        _manager: &ZwlrOutputPowerManagerV1,
        request: zwlr_output_power_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        init: &mut DataInit<'_, Skarn>,
    ) {
        let zwlr_output_power_manager_v1::Request::GetOutputPower { id, output } = request else {
            return;
        };
        let output = Output::from_resource(&output);
        let data = OutputPowerData {
            output: Mutex::new(output.as_ref().map(Output::downgrade)),
        };
        let object = init.init(id, data);
        match output {
            Some(output) => {
                object.mode(wire_mode(state.output_power(&output)));
                state.output_power.objects.push(object);
            }
            // An inert wl_output: the output is gone.
            None => object.failed(),
        }
    }
}

impl Dispatch<ZwlrOutputPowerV1, OutputPowerData> for Skarn {
    fn request(
        state: &mut Skarn,
        _client: &Client,
        object: &ZwlrOutputPowerV1,
        request: zwlr_output_power_v1::Request,
        data: &OutputPowerData,
        _dh: &DisplayHandle,
        _init: &mut DataInit<'_, Skarn>,
    ) {
        let zwlr_output_power_v1::Request::SetMode { mode } = request else {
            return;
        };
        let mode = match mode {
            WEnum::Value(zwlr_output_power_v1::Mode::On) => OutputPower::On,
            WEnum::Value(zwlr_output_power_v1::Mode::Off) => OutputPower::Off,
            _ => {
                object.post_error(
                    zwlr_output_power_v1::Error::InvalidMode,
                    format!("{mode:?} is not a power mode"),
                );
                return;
            }
        };
        // An inert object (its output went) is ignored.
        if let Some(output) = data.output() {
            state.set_output_power(&output, mode, PowerCause::Protocol);
        }
    }

    fn destroyed(state: &mut Skarn, _client: ClientId, object: &ZwlrOutputPowerV1, _data: &OutputPowerData) {
        state.output_power.objects.retain(|live| live != object);
    }
}

#[cfg(test)]
mod tests;
