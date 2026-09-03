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

use std::fmt;

use serde::{Deserialize, Deserializer};
use smithay::{backend::drm::VrrSupport, reexports::drm::control::connector};
use tracing::{debug, info, warn};

use super::surface::SkarnDrmOutput;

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
    /// What was last asked of the DRM compositor (`None`: nothing yet).
    applied: Option<bool>,
}

impl VrrState {
    /// The state of an output whose connector reports `support`.
    pub fn new(mode: VrrMode, support: VrrSupport) -> VrrState {
        VrrState {
            mode,
            support,
            applied: None,
        }
    }

    /// Whether the connector can do VRR at all.
    pub fn supported(&self) -> bool {
        !matches!(self.support, VrrSupport::NotSupported)
    }

    /// Whether VRR should be enabled right now.
    pub fn desired(&self, fullscreen: bool) -> bool {
        self.supported() && self.mode.wants(fullscreen)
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
/// because a change can trigger a modeset on the next commit.
pub fn apply(state: &mut VrrState, drm_output: &SkarnDrmOutput, output_name: &str, fullscreen: bool) {
    let wanted = state.desired(fullscreen);
    if state.applied == Some(wanted) {
        return;
    }
    let result = drm_output.with_compositor(|compositor| {
        if compositor.vrr_enabled() == wanted {
            return Ok(());
        }
        compositor.use_vrr(wanted)
    });
    match result {
        Ok(()) => {
            state.applied = Some(wanted);
            info!(
                output = output_name,
                vrr = wanted,
                mode = %state.mode,
                "variable refresh rate changed"
            );
        }
        Err(err) => {
            // Remember the attempt so a display that refuses VRR is not retried every frame.
            state.applied = Some(wanted);
            warn!(output = output_name, vrr = wanted, "cannot change the refresh rate mode: {err}");
        }
    }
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
        let state = VrrState::new(VrrMode::On, VrrSupport::RequiresModeset);
        assert!(state.desired(false));
        assert_eq!(state.support_str(), "supported (needs a modeset to switch)");
    }
}
