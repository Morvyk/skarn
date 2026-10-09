//! Variable refresh rate (adaptive sync).
//!
//! With VRR the display refreshes when the compositor commits a frame instead of on a fixed
//! cadence, so a client that renders at an irregular rate (a game, a video player) is shown
//! without tearing and without waiting for the next fixed vblank. The kernel exposes it as the
//! `VRR_ENABLED` CRTC property, which Smithay drives through
//! [`DrmCompositor::use_vrr`](smithay::backend::drm::compositor::DrmCompositor::use_vrr).
//!
//! Skarn has three modes per output ([`VrrMode`], `vrr` in the config):
//!
//! * `off`: never enable it;
//! * `on`: enable it whenever the connector supports it;
//! * `auto`: enable it while a window is fullscreen on the output, and go back to a fixed
//!   refresh rate otherwise. This is the useful default for a desktop: the cursor and window
//!   animations stay at the display's normal rate (VRR can make them look uneven at low
//!   frame rates) while a fullscreen game or video gets adaptive sync.
//!
//! Switching may require a modeset on some drivers ([`VrrSupport::RequiresModeset`]), which is
//! why the state is only changed when the desired value really differs and never per frame.
//!
//! In `auto`, VRR goes off [`VRR_OFF_DELAY`] after the fullscreen window stopped covering the
//! output, not at once. The window usually goes away because the game quit, and then the
//! game's GPU context is torn down at the moment the switch would happen. A switch is not a
//! plain property change: Smithay tests it with an atomic commit on a full-size dumb buffer.
//! On NVIDIA (GSP firmware, driver 615) that commit, made during the game's teardown, now and
//! then crashes the GPU firmware (Xid 120), which loses the device. Waiting keeps the two
//! apart. Fullscreen again before the delay is over cancels the switch.

use std::{
    fmt,
    time::{Duration, Instant},
};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use smithay::{backend::drm::VrrSupport, reexports::drm::control::connector};
use tracing::{debug, info, warn};

use super::surface::SkarnDrmOutput;

/// How long VRR stays on in `auto` after the fullscreen window stopped covering the output.
pub const VRR_OFF_DELAY: Duration = Duration::from_secs(2);

/// The `vrr` setting of an output.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VrrMode {
    /// Never use a variable refresh rate.
    #[default]
    Off,
    /// Use it whenever the display supports it.
    On,
    /// Use it while a window is fullscreen on the output.
    Auto,
}

impl VrrMode {
    /// Whether VRR should be on, given whether a window is fullscreen on the output.
    pub fn wants(&self, fullscreen: bool) -> bool {
        match self {
            VrrMode::Off => false,
            VrrMode::On => true,
            VrrMode::Auto => fullscreen,
        }
    }

    /// The config spelling.
    pub fn as_str(&self) -> &'static str {
        match self {
            VrrMode::Off => "off",
            VrrMode::On => "on",
            VrrMode::Auto => "auto",
        }
    }
}

impl fmt::Display for VrrMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The config spelling ([`VrrMode::as_str`]).
impl Serialize for VrrMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Accepts `"off"`, `"on"`, `"auto"` and, for compatibility with the older boolean setting,
/// `false` and `true`.
impl<'de> Deserialize<'de> for VrrMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = VrrMode;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(r#""off", "on", "auto", or a boolean"#)
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<VrrMode, E> {
                Ok(if value { VrrMode::On } else { VrrMode::Off })
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<VrrMode, E> {
                match value.trim().to_ascii_lowercase().as_str() {
                    "off" | "false" | "no" => Ok(VrrMode::Off),
                    "on" | "true" | "yes" => Ok(VrrMode::On),
                    "auto" => Ok(VrrMode::Auto),
                    other => Err(E::custom(format!(
                        r#"unknown vrr mode {other:?} (expected "off", "on" or "auto")"#
                    ))),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// The VRR state of one output.
#[derive(Debug)]
pub struct VrrState {
    /// The configured mode.
    pub mode: VrrMode,
    /// What the connector reported at initialisation.
    pub support: VrrSupport,
    /// What the DRM compositor last accepted (`None`: nothing yet).
    applied: Option<bool>,
    /// The value whose last attempt failed; retried once anything else changes so a single
    /// transient error (a commit while the session is paused) cannot wedge VRR off.
    failed: Option<bool>,
    /// When VRR, on, goes off because nothing covers the output any more ([`VRR_OFF_DELAY`]).
    off_at: Option<Instant>,
}

/// What [`VrrState::step`] decided for the frame about to be rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The DRM compositor already has the wanted value, or the last attempt at it failed.
    Keep,
    /// Ask the DRM compositor for this value.
    Switch(bool),
    /// VRR stays on until the delay is over; `Some` the first time, the wait before a frame
    /// should come back to switch it off.
    Wait(Option<Duration>),
}

impl VrrState {
    /// The state of an output whose connector reports `support`.
    pub fn new(mode: VrrMode, support: VrrSupport) -> VrrState {
        VrrState {
            mode,
            support,
            applied: None,
            failed: None,
            off_at: None,
        }
    }

    /// Forgets what was applied, so the next frame asks for the current state again. Called
    /// when the session comes back (the kernel state may have been reset behind our back) and
    /// when the configured mode changes.
    pub fn reset(&mut self) {
        self.applied = None;
        self.failed = None;
        self.off_at = None;
    }

    /// What to do for a frame rendered at `now`, `fullscreen` saying whether a window covers the
    /// output. Only switching VRR off after it was on is delayed: a mode change or a session
    /// activation went through [`VrrState::reset`] and applies at once.
    fn step(&mut self, fullscreen: bool, now: Instant) -> Step {
        let wanted = self.desired(fullscreen);
        if wanted || self.applied != Some(true) {
            self.off_at = None;
        } else {
            match self.off_at {
                None => {
                    self.off_at = Some(now + VRR_OFF_DELAY);
                    return Step::Wait(Some(VRR_OFF_DELAY));
                }
                Some(at) if now < at => return Step::Wait(None),
                Some(_) => self.off_at = None,
            }
        }
        if self.applied == Some(wanted) || self.failed == Some(wanted) {
            Step::Keep
        } else {
            Step::Switch(wanted)
        }
    }

    /// Whether the connector can do VRR at all.
    pub fn supported(&self) -> bool {
        !matches!(self.support, VrrSupport::NotSupported)
    }

    /// Whether VRR should be enabled right now.
    ///
    /// `auto` only switches on connectors where the driver reports a clean switch: on HDMI
    /// the kernel flickers the display when `VRR_ENABLED` changes, which is the opposite of
    /// what an automatic mode should do. `on` is an explicit choice and accepts it.
    pub fn desired(&self, fullscreen: bool) -> bool {
        match self.mode {
            VrrMode::Off => false,
            VrrMode::On => self.supported(),
            VrrMode::Auto => matches!(self.support, VrrSupport::Supported) && fullscreen,
        }
    }

    /// Whether the configured mode can ever turn VRR on for this connector.
    pub fn usable(&self) -> bool {
        self.desired(true)
    }

    /// Human-readable description of the connector's support, for the log.
    pub fn support_str(&self) -> &'static str {
        match self.support {
            VrrSupport::NotSupported => "not supported",
            VrrSupport::RequiresModeset => "supported (needs a modeset to switch)",
            VrrSupport::Supported => "supported",
        }
    }
}

/// Queries the connector's VRR support; anything that goes wrong is logged as unsupported.
pub fn query_support(drm_output: &SkarnDrmOutput, connector: connector::Handle, output_name: &str) -> VrrSupport {
    match drm_output.with_compositor(|compositor| compositor.vrr_supported(connector)) {
        Ok(support) => support,
        Err(err) => {
            debug!(output = output_name, "cannot query VRR support ({err}), assuming none");
            VrrSupport::NotSupported
        }
    }
}

/// Brings the output's VRR state in line with `state` for the frame about to be rendered.
///
/// Called once per frame; the DRM compositor is only touched when the value really changes,
/// because a change can trigger a modeset on the next commit. Returns how long to wait
/// before a frame that switches VRR off, when one was just put off ([`VRR_OFF_DELAY`]): the
/// caller makes sure a frame comes then, since an idle output renders none.
pub fn apply(
    state: &mut VrrState,
    drm_output: &SkarnDrmOutput,
    output_name: &str,
    fullscreen: bool,
    now: Instant,
) -> Option<Duration> {
    let wanted = match state.step(fullscreen, now) {
        Step::Keep => return None,
        Step::Wait(wake) => {
            if wake.is_some() {
                debug!(output = output_name, delay = ?VRR_OFF_DELAY, "variable refresh rate goes off after a delay");
            }
            return wake;
        }
        Step::Switch(wanted) => wanted,
    };
    let result = drm_output.with_compositor(|compositor| {
        if compositor.vrr_enabled() == wanted {
            return Ok(());
        }
        compositor.use_vrr(wanted)
    });
    match result {
        Ok(()) => {
            state.applied = Some(wanted);
            state.failed = None;
            info!(
                output = output_name,
                vrr = wanted,
                mode = %state.mode,
                "variable refresh rate changed"
            );
        }
        Err(err) => {
            // Not retried every frame, but remembered separately from `applied` so the next
            // mode change or session activation tries again (see `VrrState::reset`).
            state.failed = Some(wanted);
            warn!(output = output_name, vrr = wanted, "cannot change the refresh rate mode: {err}");
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Wrapper {
        vrr: VrrMode,
    }

    fn parse(text: &str) -> Result<VrrMode, String> {
        toml::from_str::<Wrapper>(text)
            .map(|wrapper| wrapper.vrr)
            .map_err(|err| err.message().to_string())
    }

    #[test]
    fn parses_modes_and_booleans() {
        assert_eq!(parse("vrr = \"off\"").unwrap(), VrrMode::Off);
        assert_eq!(parse("vrr = \"on\"").unwrap(), VrrMode::On);
        assert_eq!(parse("vrr = \"AUTO\"").unwrap(), VrrMode::Auto);
        assert_eq!(parse("vrr = false").unwrap(), VrrMode::Off);
        assert_eq!(parse("vrr = true").unwrap(), VrrMode::On);
        assert!(parse("vrr = \"sometimes\"").is_err());
        assert!(parse("vrr = 3").is_err());
        assert_eq!(VrrMode::default(), VrrMode::Off);
    }

    #[test]
    fn auto_switches_off_after_the_delay() {
        let start = Instant::now();
        let mut state = VrrState::new(VrrMode::Auto, VrrSupport::Supported);
        // Nothing applied yet: whatever is wanted goes at once.
        assert_eq!(state.step(false, start), Step::Switch(false));
        state.applied = Some(false);
        assert_eq!(state.step(false, start), Step::Keep);
        // Fullscreen: on at once.
        assert_eq!(state.step(true, start), Step::Switch(true));
        state.applied = Some(true);
        // The window went away: on for the delay, one wake-up asked for.
        assert_eq!(state.step(false, start), Step::Wait(Some(VRR_OFF_DELAY)));
        assert_eq!(state.step(false, start + VRR_OFF_DELAY / 2), Step::Wait(None));
        assert_eq!(state.step(false, start + VRR_OFF_DELAY), Step::Switch(false));
    }

    #[test]
    fn fullscreen_again_cancels_the_delayed_switch() {
        let start = Instant::now();
        let mut state = VrrState::new(VrrMode::Auto, VrrSupport::Supported);
        state.applied = Some(true);
        assert_eq!(state.step(false, start), Step::Wait(Some(VRR_OFF_DELAY)));
        assert_eq!(state.step(true, start + Duration::from_millis(500)), Step::Keep);
        // A later exit waits the whole delay again.
        let later = start + Duration::from_secs(5);
        assert_eq!(state.step(false, later), Step::Wait(Some(VRR_OFF_DELAY)));
        assert_eq!(state.step(false, later + VRR_OFF_DELAY), Step::Switch(false));
    }

    #[test]
    fn a_reset_switches_off_at_once() {
        let start = Instant::now();
        let mut state = VrrState::new(VrrMode::On, VrrSupport::Supported);
        state.applied = Some(true);
        // The mode changed to off: the reset makes it immediate.
        state.mode = VrrMode::Off;
        state.reset();
        assert_eq!(state.step(false, start), Step::Switch(false));
        // A delay in progress is forgotten by a reset.
        let mut state = VrrState::new(VrrMode::Auto, VrrSupport::Supported);
        state.applied = Some(true);
        assert_eq!(state.step(false, start), Step::Wait(Some(VRR_OFF_DELAY)));
        state.reset();
        assert_eq!(state.step(false, start), Step::Switch(false));
    }

    #[test]
    fn a_failed_attempt_is_retried_after_a_reset() {
        let mut state = VrrState::new(VrrMode::On, VrrSupport::Supported);
        state.failed = Some(true);
        assert!(state.desired(false));
        state.reset();
        assert_eq!(state.failed, None);
        assert_eq!(state.applied, None);
    }

    #[test]
    fn auto_follows_fullscreen_and_support() {
        assert!(!VrrMode::Off.wants(true));
        assert!(VrrMode::On.wants(false));
        assert!(VrrMode::Auto.wants(true));
        assert!(!VrrMode::Auto.wants(false));

        let state = VrrState::new(VrrMode::On, VrrSupport::NotSupported);
        assert!(!state.supported());
        assert!(!state.desired(true), "an unsupported connector never turns it on");
        let state = VrrState::new(VrrMode::Auto, VrrSupport::Supported);
        assert!(state.desired(true));
        assert!(!state.desired(false));
        // `on` is an explicit choice and accepts a connector that flickers when switching;
        // `auto` does not, because it would flicker on every fullscreen toggle.
        let state = VrrState::new(VrrMode::On, VrrSupport::RequiresModeset);
        assert!(state.desired(false));
        assert!(state.usable());
        assert_eq!(state.support_str(), "supported (needs a modeset to switch)");
        let state = VrrState::new(VrrMode::Auto, VrrSupport::RequiresModeset);
        assert!(!state.desired(true));
        assert!(!state.usable());
    }
}
