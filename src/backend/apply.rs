//! Applying a (re)loaded configuration to the running compositor: outputs (mode, position,
//! scale, transform, enabled, HDR mode and metadata), the screen capture policy, whether the
//! portal runs, and the `toggle-hdr` key binding.
//!
//! [`Skarn::apply_config`] walks every connected connector of every GPU (in connector order)
//! and looks its output configuration up by name, then `"*"`, then the defaults:
//!
//! * `enabled = false` tears the output down (the connector stays known, see
//!   [`crate::backend::device::KmsDevice::disabled_outputs`]); `enabled = true` brings a disabled
//!   output back through [`Skarn::connector_connected`], which applies everything else itself.
//! * `mode` picks the connector mode with the requested size and the nearest refresh rate
//!   (the preferred mode when unset; the current mode stays when nothing matches).
//! * `position` places the output; outputs without one are laid out left to right after the
//!   placed ones.
//! * `scale` and `transform` update the output state.
//! * `hdr` and the SDR/metadata parameters update the output's [`OutputColor`] and request the
//!   resulting colour state.
//!
//! The application is idempotent: nothing is touched when the value already matches.
//!
//! `configure-output` (02 §19.7, I31) keeps a runtime override per output name
//! ([`OutputOverrides`]): the keys it sets are merged over the configured entry by
//! [`Skarn::output_config`], so every path that reads an output's configuration (a reload, a
//! connector plugged in again) sees them, until the next successful config reload forgets them
//! all. The action applies its output alone ([`Skarn::configure_output`]): the other outputs keep
//! their state, a `toggle-hdr` override included.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};
use skarn_ipc::{action::ConfigureOutput, ActionReply, ErrorBody, ErrorCode};
use smithay::{
    backend::drm::{output::DrmOutputRenderElements, DrmNode},
    output::{Mode as WlMode, Output, Scale},
    reexports::drm::control::{connector, crtc, Mode as DrmMode, ModeTypeFlags},
    utils::{Logical, Point, Transform},
};
use tracing::{debug, info, warn};

use super::{device::OutputId, hdr::ColorChangeReason, render_elements::SkarnRenderElement, vrr::VrrMode};
use crate::{
    color::ColorMode,
    config::{Config, OutputConfig},
    render::VulkanRenderer,
    state::Skarn,
};

/// A parsed `mode` value: `"max"`, `"3840x2160"` or `"3840x2160@144"` (the refresh rate may
/// have a fractional part, e.g. `@59.94`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ModeSpec {
    /// Explicit preferred mode, including over an inherited `max`.
    Preferred,
    /// The largest mode (most pixels), at its highest refresh rate.
    Max,
    /// A size, optionally with a refresh rate.
    Exact {
        /// Width in pixels.
        width: u16,
        /// Height in pixels.
        height: u16,
        /// Refresh rate in Hz, if given.
        refresh_hz: Option<f32>,
    },
}

/// Parses a `mode` value; `None` for anything that is not `max`, `WxH` or `WxH@R`.
pub fn parse_mode_spec(spec: &str) -> Option<ModeSpec> {
    let spec = spec.trim();
    if spec.eq_ignore_ascii_case("preferred") { return Some(ModeSpec::Preferred); }
    if spec.eq_ignore_ascii_case("max") || spec.eq_ignore_ascii_case("maximum") {
        return Some(ModeSpec::Max);
    }
    let (size, refresh) = match spec.split_once('@') {
        Some((size, refresh)) => (size, Some(refresh)),
        None => (spec, None),
    };
    let (width, height) = size
        .split_once(['x', 'X'])
        .map(|(w, h)| (w.trim(), h.trim()))?;
    let width: u16 = width.parse().ok().filter(|w| *w > 0)?;
    let height: u16 = height.parse().ok().filter(|h| *h > 0)?;
    let refresh_hz = match refresh {
        Some(refresh) => {
            let hz: f32 = refresh.trim().trim_end_matches("Hz").trim().parse().ok()?;
            if !hz.is_finite() || hz <= 0.0 {
                return None;
            }
            Some(hz)
        }
        None => None,
    };
    Some(ModeSpec::Exact {
        width,
        height,
        refresh_hz,
    })
}

/// The output scale for a config value: integer scales stay integers (clients without
/// `wp_fractional_scale_v1` get exactly that), anything else is fractional. Values outside
/// 0.5..=8 (or non-finite) are rejected with a warning and become 1.
pub fn parse_scale(scale: Option<f64>, output_name: &str) -> Scale {
    match scale {
        None => Scale::Integer(1),
        Some(scale) if scale.is_finite() && (0.5..=8.0).contains(&scale) => {
            if (scale - scale.round()).abs() < 1e-6 {
                Scale::Integer(scale.round() as i32)
            } else {
                Scale::Fractional(scale)
            }
        }
        Some(scale) => {
            warn!(output = output_name, scale, "invalid scale (0.5..=8), using 1");
            Scale::Integer(1)
        }
    }
}

/// The properties of a connector mode that matter for selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeCandidate {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Refresh rate in mHz.
    pub refresh_mhz: i32,
    /// The connector's preferred mode.
    pub preferred: bool,
}

/// Picks the index of the mode to use: the preferred (else first) mode without a spec; `max`
/// takes the mode with the most pixels and, among those, the highest refresh rate; with a
/// size the mode of that size with the nearest refresh rate, or the preferred/fastest mode of
/// that size when the spec has no refresh rate. `None` when no mode has the requested size (or
/// there are no modes).
pub fn pick_mode(candidates: &[ModeCandidate], spec: Option<&ModeSpec>) -> Option<usize> {
    let Some(spec) = spec else {
        return candidates
            .iter()
            .position(|mode| mode.preferred)
            .or((!candidates.is_empty()).then_some(0));
    };
    let (width, height, refresh_hz) = match *spec {
        ModeSpec::Preferred => return pick_mode(candidates, None),
        ModeSpec::Max => {
            return candidates
                .iter()
                .enumerate()
                .max_by_key(|(_, mode)| (mode.width as u64 * mode.height as u64, mode.refresh_mhz, mode.preferred))
                .map(|(index, _)| index);
        }
        ModeSpec::Exact { width, height, refresh_hz } => (width, height, refresh_hz),
    };
    let matching = candidates
        .iter()
        .enumerate()
        .filter(|(_, mode)| mode.width == width && mode.height == height);
    match refresh_hz {
        Some(hz) => {
            let wanted = (hz * 1000.0).round() as i64;
            matching
                .min_by_key(|(_, mode)| ((mode.refresh_mhz as i64 - wanted).abs(), mode.refresh_mhz))
                .map(|(index, _)| index)
        }
        None => {
            let matching: Vec<(usize, &ModeCandidate)> = matching.collect();
            matching
                .iter()
                .find(|(_, mode)| mode.preferred)
                .or_else(|| matching.iter().max_by_key(|(_, mode)| mode.refresh_mhz))
                .map(|(index, _)| *index)
        }
    }
}

/// What [`pick_mode`] knows of a connector mode.
fn mode_candidate(mode: &DrmMode) -> ModeCandidate {
    let (width, height) = mode.size();
    ModeCandidate {
        width,
        height,
        refresh_mhz: WlMode::from(*mode).refresh,
        preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
    }
}

/// Selects the connector mode for `spec` (see [`pick_mode`]); a spec that matches nothing is
/// logged and the preferred mode is used. `None` only when the connector has no modes.
pub fn select_mode(modes: &[DrmMode], spec: Option<&str>, output_name: &str) -> Option<DrmMode> {
    let candidates: Vec<ModeCandidate> = modes.iter().map(mode_candidate).collect();
    let parsed = match spec {
        Some(spec) => match parse_mode_spec(spec) {
            Some(parsed) => Some(parsed),
            None => {
                warn!(output = output_name, mode = spec, "cannot parse the configured mode, using the preferred one");
                None
            }
        },
        None => None,
    };
    let index = match pick_mode(&candidates, parsed.as_ref()) {
        Some(index) => index,
        None if parsed.is_some() => {
            warn!(
                output = output_name,
                mode = spec.unwrap_or_default(),
                "no connector mode has the configured size, using the preferred one"
            );
            pick_mode(&candidates, None)?
        }
        None => return None,
    };
    modes.get(index).copied()
}

/// Parses a `transform` value: `normal`, `90`, `180`, `270`, `flipped`, `flipped-90`,
/// `flipped-180`, `flipped-270`.
pub fn parse_transform(name: &str) -> Option<Transform> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "normal" | "0" => Transform::Normal,
        "90" => Transform::_90,
        "180" => Transform::_180,
        "270" => Transform::_270,
        "flipped" | "flipped-0" => Transform::Flipped,
        "flipped-90" => Transform::Flipped90,
        "flipped-180" => Transform::Flipped180,
        "flipped-270" => Transform::Flipped270,
        _ => return None,
    })
}

/// A `configure-output` override of one output: the keys of `[outputs.NAME]` the action set,
/// each checked as the action arrived; an unset key falls through to the configured entry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutputConfigPatch {
    pub enabled: Option<bool>,
    pub mode: Option<String>,
    pub position: Option<[i32; 2]>,
    pub scale: Option<f64>,
    pub transform: Option<String>,
    pub hdr: Option<ColorMode>,
    pub sdr_white: Option<f32>,
    pub brightness: Option<f32>,
    pub sdr_transfer: Option<crate::color::SdrTransfer>,
    pub sdr_saturation: Option<f32>,
    pub auto_hdr_timeout: Option<f32>,
    pub max_luminance: Option<f32>,
    pub min_luminance: Option<f32>,
    pub max_fall: Option<f32>,
    pub clear: std::collections::BTreeSet<String>,
    pub vrr: Option<VrrMode>,
    pub tearing: Option<bool>,
    pub mirror: Option<String>,
    pub icc_profile: Option<String>,
}

impl OutputConfigPatch {
    /// The override `action` asks for, in the config's own spellings. Unlike the file, whose bad
    /// output values are logged and skipped when applied, a bad value here is refused outright:
    /// the caller is there to be told.
    pub fn from_action(action: &ConfigureOutput) -> Result<OutputConfigPatch, String> {
        if let Some(mode) = &action.mode {
            if parse_mode_spec(mode).is_none() {
                return Err(format!(r#"mode {mode:?}: expected "max", "WxH" or "WxH@Hz""#));
            }
        }
        if let Some(scale) = action.scale {
            if !(scale.is_finite() && (0.5..=8.0).contains(&scale)) {
                return Err(format!("scale {scale} is outside 0.5 ..= 8"));
            }
        }
        if let Some(transform) = &action.transform {
            if parse_transform(transform).is_none() {
                return Err(format!(
                    r#"transform {transform:?}: expected "normal", "90", "180", "270", "flipped" or "flipped-90/180/270""#
                ));
            }
        }
        if let Some(value) = action.brightness {
            if !value.is_finite() || !(0.05..=1.0).contains(&value) {
                return Err("brightness must be a finite number in 0.05 ..= 1.0".into());
            }
        }
        if let Some(sdr_white) = action.sdr_white {
            if !(sdr_white.is_finite() && sdr_white > 0.0) {
                return Err(format!("sdr_white {sdr_white} must be a positive number of cd/m²"));
            }
        }
        if let Some(value) = action.sdr_saturation {
            if !value.is_finite() || !(0.0..=crate::color::OutputColorState::MAX_SDR_SATURATION).contains(&value) {
                return Err("sdr_saturation must be a finite number in 0.0 ..= 2.0".into());
            }
        }
        if let Some(value) = action.auto_hdr_timeout {
            if !value.is_finite() || !(0.0..=3600.0).contains(&value) { return Err("auto_hdr_timeout must be in 0 ..= 3600 seconds".into()); }
        }
        for (key, value, zero) in [("max_luminance", action.max_luminance, false), ("min_luminance", action.min_luminance, true), ("max_fall", action.max_fall, false)] {
            if value.is_some_and(|v| !v.is_finite() || v < 0.0 || (!zero && v == 0.0)) { return Err(format!("{key} must be a finite {}luminance", if zero { "nonnegative " } else { "positive " })); }
        }
        if let Some(mirror) = &action.mirror {
            if mirror.is_empty() || mirror == "*" {
                return Err(r#"mirror: expected the name of an output (clear = ["mirror"] ends it)"#.into());
            }
            if mirror.as_str() == action.output.as_str() {
                return Err(format!("mirror: {mirror} cannot show its own picture"));
            }
        }
        if let Some(profile) = &action.icc_profile {
            let path = crate::color::icc::path_of(profile)
                .ok_or_else(|| r#"icc_profile: expected an absolute path or one under ~/ (clear = ["icc_profile"] ends it)"#.to_owned())?;
            crate::color::icc::load(&path).map_err(|err| format!("icc_profile: {}: {err}", path.display()))?;
        }
        for key in &action.clear {
            let set = match key.as_str() {
                "mode" => action.mode.is_some(), "scale" => action.scale.is_some(), "position" => action.position.is_some(),
                "transform" => action.transform.is_some(), "max_luminance" => action.max_luminance.is_some(),
                "min_luminance" => action.min_luminance.is_some(), "max_fall" => action.max_fall.is_some(),
                "mirror" => action.mirror.is_some(),
                "icc_profile" => action.icc_profile.is_some(),
                _ => return Err(format!("{key} cannot be cleared")),
            };
            if set { return Err(format!("{key} cannot be both set and cleared")); }
        }
        let sdr_transfer = action.sdr_transfer.as_ref().map(|value| crate::color::SdrTransfer::deserialize(Value::String(value.clone())).map_err(|e| format!("sdr_transfer: {e}"))).transpose()?;
        // The file's own deserialisers, so the spellings (and their aliases) agree.
        let hdr = match &action.hdr {
            Some(hdr) => Some(
                ColorMode::deserialize(Value::String(hdr.clone()))
                    .map_err(|_| format!(r#"hdr {hdr:?}: expected "off", "on" or "auto""#))?,
            ),
            None => None,
        };
        let vrr = match &action.vrr {
            Some(vrr) => Some(VrrMode::deserialize(Value::String(vrr.clone())).map_err(|err| format!("vrr: {err}"))?),
            None => None,
        };
        Ok(OutputConfigPatch {
            enabled: action.enabled,
            mode: action.mode.clone(),
            position: action.position,
            scale: action.scale,
            transform: action.transform.clone(),
            hdr,
            sdr_white: action.sdr_white,
            brightness: action.brightness,
            sdr_transfer, sdr_saturation: action.sdr_saturation, auto_hdr_timeout: action.auto_hdr_timeout,
            max_luminance: action.max_luminance, min_luminance: action.min_luminance, max_fall: action.max_fall,
            clear: action.clear.iter().cloned().collect(),
            vrr,
            tearing: action.tearing,
            mirror: action.mirror.clone(),
            icc_profile: action.icc_profile.clone(),
        })
    }

    /// Whether the patch sets nothing.
    pub fn is_empty(&self) -> bool {
        *self == OutputConfigPatch::default()
    }

    /// Takes every key `newer` sets; the others keep their earlier override.
    pub fn merge(&mut self, newer: OutputConfigPatch) {
        fn take<T>(slot: &mut Option<T>, value: Option<T>) {
            if value.is_some() {
                *slot = value;
            }
        }
        for key in &newer.clear {
            match key.as_str() {
                "mode" => self.mode = None, "scale" => self.scale = None, "position" => self.position = None,
                "transform" => self.transform = None, "max_luminance" => self.max_luminance = None,
                "min_luminance" => self.min_luminance = None, "max_fall" => self.max_fall = None,
                "mirror" => self.mirror = None,
                "icc_profile" => self.icc_profile = None,
                _ => {},
            }
        }
        self.clear.extend(newer.clear.iter().cloned());
        for (key, set) in [("mode", newer.mode.is_some()), ("scale", newer.scale.is_some()), ("position", newer.position.is_some()), ("transform", newer.transform.is_some()), ("max_luminance", newer.max_luminance.is_some()), ("min_luminance", newer.min_luminance.is_some()), ("max_fall", newer.max_fall.is_some()), ("mirror", newer.mirror.is_some()), ("icc_profile", newer.icc_profile.is_some())] {
            if set { self.clear.remove(key); }
        }
        take(&mut self.sdr_transfer, newer.sdr_transfer);
        take(&mut self.sdr_saturation, newer.sdr_saturation);
        take(&mut self.auto_hdr_timeout, newer.auto_hdr_timeout);
        take(&mut self.max_luminance, newer.max_luminance);
        take(&mut self.min_luminance, newer.min_luminance);
        take(&mut self.max_fall, newer.max_fall);
        take(&mut self.enabled, newer.enabled);
        take(&mut self.mode, newer.mode);
        take(&mut self.position, newer.position);
        take(&mut self.scale, newer.scale);
        take(&mut self.transform, newer.transform);
        take(&mut self.hdr, newer.hdr);
        take(&mut self.sdr_white, newer.sdr_white);
        take(&mut self.brightness, newer.brightness);
        take(&mut self.vrr, newer.vrr);
        take(&mut self.tearing, newer.tearing);
        take(&mut self.mirror, newer.mirror);
        take(&mut self.icc_profile, newer.icc_profile);
    }

    /// Writes the keys the patch sets into `config`.
    pub fn apply_to(&self, config: &mut OutputConfig) {
        if let Some(value) = self.sdr_transfer { config.sdr_transfer = value; }
        if let Some(value) = self.sdr_saturation { config.sdr_saturation = value; }
        if let Some(value) = self.auto_hdr_timeout { config.auto_hdr_timeout = value; }
        if let Some(value) = self.max_luminance { config.max_luminance = Some(value); }
        if let Some(value) = self.min_luminance { config.min_luminance = Some(value); }
        if let Some(value) = self.max_fall { config.max_fall = Some(value); }
        for key in &self.clear {
            match key.as_str() {
                "mode" => config.mode = None, "scale" => config.scale = None, "position" => config.position = None,
                "transform" => config.transform = None, "max_luminance" => config.max_luminance = None,
                "min_luminance" => config.min_luminance = None, "max_fall" => config.max_fall = None,
                "mirror" => config.mirror = None,
                "icc_profile" => config.icc_profile = None,
                _ => {},
            }
        }

        if let Some(enabled) = self.enabled {
            config.enabled = enabled;
        }
        if let Some(mode) = &self.mode {
            config.mode = Some(mode.clone());
        }
        if let Some(position) = self.position {
            config.position = Some(position);
        }
        if let Some(scale) = self.scale {
            config.scale = Some(scale);
        }
        if let Some(transform) = &self.transform {
            config.transform = Some(transform.clone());
        }
        if let Some(hdr) = self.hdr {
            config.hdr = hdr;
        }
        if let Some(brightness) = self.brightness {
            config.brightness = brightness;
        }
        if let Some(sdr_white) = self.sdr_white {
            config.sdr_white = sdr_white;
        }
        if let Some(vrr) = self.vrr {
            config.vrr = vrr;
        }
        if let Some(tearing) = self.tearing {
            config.tearing = tearing;
        }
        if let Some(mirror) = &self.mirror {
            config.mirror = Some(mirror.clone());
        }
        if let Some(profile) = &self.icc_profile {
            config.icc_profile = Some(profile.clone());
        }
    }
}

/// Every `configure-output` override, by output name
/// ([`crate::backend::Backend::output_overrides`]).
#[derive(Clone, Debug, Default)]
pub struct OutputOverrides(BTreeMap<String, OutputConfigPatch>);

impl OutputOverrides {
    /// The override of `name`, if any.
    pub fn get(&self, name: &str) -> Option<&OutputConfigPatch> {
        self.0.get(name)
    }

    /// Whether `name` has an override (`Output.overridden`).
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    /// The override that `action` leaves on `name`: its keys merged over the current one, or
    /// alone with `reset` (so `reset` and nothing else drops the override).
    pub fn next(&self, name: &str, action: &ConfigureOutput) -> Result<OutputConfigPatch, String> {
        let patch = OutputConfigPatch::from_action(action)?;
        if action.reset {
            return Ok(patch);
        }
        let mut next = self.get(name).cloned().unwrap_or_default();
        next.merge(patch);
        Ok(next)
    }

    /// Makes `patch` the override of `name` (none when it is empty), answering the one it
    /// replaced, which [`OutputOverrides::restore`] puts back.
    pub fn set(&mut self, name: &str, patch: OutputConfigPatch) -> Option<OutputConfigPatch> {
        if patch.is_empty() {
            self.0.remove(name)
        } else {
            self.0.insert(name.to_owned(), patch)
        }
    }

    /// Puts back what [`OutputOverrides::set`] replaced.
    pub fn restore(&mut self, name: &str, previous: Option<OutputConfigPatch>) {
        match previous {
            Some(patch) => self.0.insert(name.to_owned(), patch),
            None => self.0.remove(name),
        };
    }

    /// Forgets every override (a config reload).
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// The configuration of `name`: each specified connector field over `"*"`,
    /// then built-ins, with the output's runtime override over it.
    pub fn effective(&self, config: &Config, name: &str) -> OutputConfig {
        let defaults = config.outputs.get("*").cloned().unwrap_or_default();
        let mut output = config.outputs.get(name).map(|entry| entry.inherit(&defaults)).unwrap_or(defaults);
        if let Some(patch) = self.get(name) {
            patch.apply_to(&mut output);
        }
        output
    }
}

/// The kernel's name of a connector (`DP-1`, `HDMI-A-2`, ...): its output's name on the first
/// GPU, and on another one unless a GPU before it has the name ([`Backend::output_name`],
/// which is what names an output).
///
/// [`Backend::output_name`]: super::Backend::output_name
pub fn output_name(connector: &connector::Info) -> String {
    format!("{}-{}", connector.interface().as_str(), connector.interface_id())
}

impl Skarn {
    /// The configuration of `name`: per-field connector overrides over `"*"` and built-ins, with its `configure-output` override over it ([`OutputOverrides::effective`]).
    pub fn output_config(&self, name: &str) -> OutputConfig {
        self.backend.output_overrides.effective(&self.config, name)
    }

    /// Applies `config` to every output and device. Called at startup and on every successful
    /// config reload; must be idempotent and must never panic on a bad value (log and skip).
    pub fn apply_config(&mut self, config: &Config) {
        if self.config != *config {
            self.config = config.clone();
        }
        self.apply_decorations_config(&config.decorations);
        // `[shadows] windows`: the elements come, go or change by themselves; a frame shows it.
        if self.decorations.set_window_shadow(config.shadows.windows_look()) {
            self.schedule_repaint_all();
        }
        self.anim_apply_config();
        self.effects_apply_config(config);
        self.capture.set_policy(config.capture.clients);
        self.screenshot.apply_config(&config.screenshot);
        self.apply_env_config(&config.general);
        self.apply_gtk_config(&config.general);
        // The real session's main thread only: nothing headless or in a test (`priority::start`
        // never ran there).
        crate::priority::reload(config.general.priority);
        self.set_portal_enabled(config.general.portal);
        // `[workspaces]` before the outputs change, so that an output enabled below already
        // knows the rules.
        self.sync_workspaces_config();
        let mut nodes: Vec<DrmNode> = self.backend.devices.keys().copied().collect();
        nodes.sort_by_key(|node| node.dev_id());
        for node in nodes {
            self.apply_output_config(node);
        }
        if let Some(headless) = &self.backend.headless {
            let names: Vec<_> = headless.connectors.iter().map(|spec| spec.name.clone()).collect();
            for name in names { if let Err(err) = self.apply_headless_output_config(&name) { warn!(output = name, "config: {err}"); } }
        }
        // Each output above was decided as the others stood then: now that all are, once more
        // for the laptop's own screen (`[lid] disable_internal`, or another monitor's `enabled`).
        self.lid_refresh();
        // And for the mirrors: the output one names may be on or off now.
        self.mirror_refresh();
        self.outputs_reconfigured();
        self.refresh_covering_all();
    }

    /// What follows a change of the outputs' configuration: the layout, what the outputs show,
    /// the windows, XWayland's scale and the pointer.
    pub(crate) fn outputs_reconfigured(&mut self) {
        self.layout_outputs();
        // What an output that moved shows moves with it; only windows really left on no output
        // are placed again below.
        self.workspace_outputs_moved();
        // A fullscreen window is as large as its output, whose mode, scale or turn may be others
        // now (the maximized ones follow the work area, through the layers).
        self.refit_fullscreen_all();
        self.fixup_window_positions();
        // X11 clients render at the output scale as a DPI (see `crate::xwayland`).
        self.update_xwayland_scale();
        let pointer_location = self.clamp_to_outputs(self.pointer.current_location());
        self.pointer.set_location(pointer_location);
        self.schedule_repaint_all();
        // Frames, positions and outputs may all have changed.
        self.ipc.touch(skarn_ipc::Topic::Outputs);
        self.ipc.touch_windows();
    }

    /// `configure-output` (02 §19.7): checks the values, stores the output's override (or
    /// drops it with `reset`) and applies that output alone, then the layout. A mode the
    /// connector does not have is refused before anything changes; a modeset the driver refuses
    /// puts the previous override back and answers `io-error`. Disabling the last output that is
    /// on is refused, as nothing would be left to show the session. Headless connectors use
    /// the same validation and their advertised offscreen modes.
    pub fn configure_output(&mut self, action: &ConfigureOutput) -> Result<ActionReply, ErrorBody> {
        self.output_preview_writer_allowed()?;
        self.configure_output_unleased(action)
    }

    pub(crate) fn configure_output_unleased(&mut self, action: &ConfigureOutput) -> Result<ActionReply, ErrorBody> {
        let name = action.output.as_str();
        if self.backend.headless.is_some() { return self.configure_headless_output(action); }
        let mut nodes: Vec<DrmNode> = self.backend.devices.keys().copied().collect();
        nodes.sort_by_key(|node| node.dev_id());
        let found = nodes.into_iter().find_map(|node| {
            self.connectors_in_order(node)
                .into_iter()
                .find(|(connector, _)| self.backend.output_name(node, connector) == name)
                .map(|(connector, crtc)| (node, connector, crtc))
        });
        let Some((node, connector, crtc)) = found else {
            return Err(ErrorBody::new(ErrorCode::NoSuchOutput, format!("no output `{name}`"))
                .with_data(json!({ "output": name })));
        };
        let invalid =
            |message: String| ErrorBody::new(ErrorCode::InvalidParams, format!("configure-output: {message}"));
        let next = self.backend.output_overrides.next(name, action).map_err(invalid)?;
        if let Some(spec) = next.mode.as_deref().and_then(parse_mode_spec) {
            let candidates: Vec<ModeCandidate> = connector.modes().iter().map(mode_candidate).collect();
            if pick_mode(&candidates, Some(&spec)).is_none() {
                let mode = next.mode.as_deref().unwrap_or_default();
                return Err(invalid(format!("{name} has no mode {mode}")));
            }
        }
        let mut wanted = OutputOverrides::default().effective(&self.config, name);
        next.apply_to(&mut wanted);
        if !wanted.enabled && !self.space.outputs().any(|output| output.name() != name && self.output_power(output) == crate::power::OutputPower::On) {
            return Err(invalid(format!("{name} is the only output on; it cannot be disabled")));
        }

        info!(output = name, patch = ?next, "configure-output");
        let previous = self.backend.output_overrides.set(name, next);
        let applied = self.apply_connector_config(node, &connector, crtc);
        if let Err(err) = &applied {
            warn!(output = name, "configure-output: {err}; the previous override is back");
            self.backend.output_overrides.restore(name, previous);
            let _ = self.apply_connector_config(node, &connector, crtc);
        }
        self.outputs_reconfigured();
        match applied {
            Ok(()) => Ok(ActionReply {
                output: Some(name.to_owned()),
                ..ActionReply::default()
            }),
            Err(err) => Err(ErrorBody::new(
                ErrorCode::IoError,
                format!("configure-output: {name}: {err}"),
            )),
        }
    }

    fn configure_headless_output(&mut self, action: &ConfigureOutput) -> Result<ActionReply, ErrorBody> {
        let name = &action.output;
        let spec = self.backend.headless.as_ref().and_then(|h| h.connectors.iter().find(|s| &s.name == name)).cloned()
            .ok_or_else(|| ErrorBody::new(ErrorCode::NoSuchOutput, format!("no output `{name}`")))?;
        let invalid = |message: String| ErrorBody::new(ErrorCode::InvalidParams, message);
        let next = self.backend.output_overrides.next(name, action).map_err(invalid)?;
        let mut wanted = OutputOverrides::default().effective(&self.config, name);
        next.apply_to(&mut wanted);
        if let Some(mode) = wanted.mode.as_deref() {
            if spec.selected_mode(Some(mode)).is_none() { return Err(invalid(format!("{name} has no mode {mode}"))); }
        }
        if !wanted.enabled && !self.space.outputs().any(|output| output.name() != *name && self.output_power(output) == crate::power::OutputPower::On) { return Err(invalid(format!("{name} is the only output on; it cannot be disabled"))); }
        if wanted.hdr == ColorMode::Hdr && !spec.hdr { return Err(invalid(format!("{name} does not support HDR"))); }
        let previous = self.backend.output_overrides.set(name, next);
        if let Err(err) = self.apply_headless_output_config(name) {
            self.backend.output_overrides.restore(name, previous);
            let _ = self.apply_headless_output_config(name);
            self.outputs_reconfigured();
            return Err(ErrorBody::new(ErrorCode::IoError, err));
        }
        self.outputs_reconfigured();
        Ok(ActionReply { output: Some(name.clone()), ..ActionReply::default() })
    }

    /// Toggles HDR on the named output (`"*"` = the output under the pointer): SDR becomes HDR
    /// (when the output supports it) and HDR becomes SDR, overriding the config until the next
    /// reload. Bound to a key through `{ toggle-hdr = "DP-1" }`.
    pub fn toggle_hdr(&mut self, output_name: &str) {
        let output = if output_name == "*" {
            self.space
                .output_under(self.pointer.current_location())
                .next()
                .or_else(|| self.space.outputs().next())
                .cloned()
        } else {
            self.space.outputs().find(|output| output.name() == output_name).cloned()
        };
        let Some(output) = output else {
            warn!(output = output_name, "toggle-hdr: no such output");
            return;
        };
        let Some(id) = output.user_data().get::<OutputId>().copied() else {
            return;
        };
        let Some(surface) = self
            .backend
            .devices
            .get_mut(&id.node)
            .and_then(|device| device.surfaces.get_mut(&id.crtc))
        else {
            return;
        };
        let color = &mut surface.color;
        if !color.hdr_capable {
            warn!(
                output = output.name(),
                "toggle-hdr: the output cannot do HDR ({})",
                color.describe_capabilities()
            );
            return;
        }
        let to_hdr = !color.wants_hdr();
        color.override_mode = Some(if to_hdr { ColorMode::Hdr } else { ColorMode::Sdr });
        color.failed = None;
        if let Some(token) = color.auto_timer.take() {
            self.handle.remove(token);
        }
        let target = color.desired_state();
        info!(output = output.name(), "toggle-hdr: switching to {}", if to_hdr { "HDR" } else { "SDR" });
        self.request_color_state(id.node, id.crtc, target, ColorChangeReason::Toggle);
    }

    /// The connected connectors of `node` in connector order, with their CRTCs.
    pub(crate) fn connectors_in_order(&self, node: DrmNode) -> Vec<(connector::Info, crtc::Handle)> {
        let Some(kms) = self.backend.devices.get(&node).and_then(|device| device.kms.as_ref()) else {
            return Vec::new();
        };
        let mut connectors: Vec<(connector::Info, crtc::Handle)> = kms
            .scanner
            .crtcs()
            .filter(|(info, _)| info.state() == connector::State::Connected)
            .map(|(info, crtc)| (info.clone(), crtc))
            .collect();
        connectors.sort_by_key(|(info, _)| u32::from(info.handle()));
        connectors
    }

    /// Applies the output configuration to every connector of `node`. A mode the driver refuses
    /// is logged, and the output keeps its mode.
    fn apply_output_config(&mut self, node: DrmNode) {
        for (connector, crtc) in self.connectors_in_order(node) {
            let _ = self.apply_connector_config(node, &connector, crtc);
        }
    }

    /// Applies the output configuration to one connector of `node`: disables, enables or
    /// updates its output. `Err` describes a mode the driver refused (already logged).
    pub(crate) fn apply_connector_config(
        &mut self,
        node: DrmNode,
        connector: &connector::Info,
        crtc: crtc::Handle,
    ) -> Result<(), String> {
        let name = self.backend.output_name(node, connector);
        // With the closed lid's say ([`crate::lid`]).
        let config = self.output_config_live(&name);
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return Ok(());
        };
        let has_surface = device.surfaces.contains_key(&crtc);
        let Some(kms) = device.kms.as_mut() else {
            return Ok(());
        };
        let was_disabled = kms.disabled_outputs.contains(&connector.handle());

        if !config.enabled {
            if has_surface {
                self.disable_output(node, connector, crtc);
            } else {
                kms.disabled_outputs.insert(connector.handle());
            }
            return Ok(());
        }
        if !has_surface {
            if was_disabled {
                info!(output = name, "output enabled by the configuration");
                self.connector_connected(node, connector.clone(), crtc);
            } else {
                debug!(
                    output = name,
                    "connector has no output (initialisation failed earlier), skipping"
                );
            }
            return Ok(());
        }
        // A screen that is to mirror, or a mirror that is to be a screen or to show another
        // output: taken down and set up again ([`crate::mirror`]).
        if self.mirror_of(&name) != self.mirror_source(&name) {
            info!(output = name, "the output's part changes (mirror)");
            self.remove_output(node, crtc);
            self.after_output_removed(node);
            self.connector_connected(node, connector.clone(), crtc);
            return Ok(());
        }
        self.apply_surface_config(node, crtc, connector, &config)
    }

    /// Applies mode, scale, transform and colour settings to an existing output. `Err`
    /// describes a mode the driver refused; everything else is applied all the same.
    fn apply_surface_config(
        &mut self,
        node: DrmNode,
        crtc: crtc::Handle,
        connector: &connector::Info,
        config: &OutputConfig,
    ) -> Result<(), String> {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return Ok(());
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            return Ok(());
        };
        let output = surface.output.clone();
        let name = output.name();

        // Mode.
        let mut mode_changed = false;
        let mut refused = Ok(());
        if let Some(wanted) = select_mode(connector.modes(), config.mode.as_deref(), &name) {
            let wanted_wl = WlMode::from(wanted);
            if let Some(drm_output) = surface.sink.drm_mut().filter(|_| output.current_mode() != Some(wanted_wl)) {
                let result = drm_output.use_mode(
                    wanted,
                    &mut device.renderer,
                    &DrmOutputRenderElements::<VulkanRenderer, SkarnRenderElement>::default(),
                );
                match result {
                    Ok(()) => {
                        mode_changed = true;
                        output.change_current_state(Some(wanted_wl), None, None, None);
                        info!(
                            output = name,
                            width = wanted_wl.size.w,
                            height = wanted_wl.size.h,
                            refresh_mhz = wanted_wl.refresh,
                            "mode changed (config)"
                        );
                    }
                    Err(err) => {
                        warn!(output = name, "cannot switch to the configured mode: {err}");
                        let (width, height) = (wanted_wl.size.w, wanted_wl.size.h);
                        refused = Err(format!("cannot switch to {width}x{height}: {err}"));
                    }
                }
            }
        }

        // Scale and transform.
        let scale = parse_scale(config.scale, &name);
        let transform = match config.transform.as_deref() {
            None => Transform::Normal,
            Some(transform_name) => parse_transform(transform_name).unwrap_or_else(|| {
                warn!(output = name, transform = transform_name, "unknown transform, using normal");
                Transform::Normal
            }),
        };
        let new_scale = (output.current_scale().fractional_scale() != scale.fractional_scale()).then_some(scale);
        let new_transform = (output.current_transform() != transform).then_some(transform);
        if new_scale.is_some() || new_transform.is_some() {
            output.change_current_state(None, new_transform, new_scale, None);
            info!(output = name, scale = scale.fractional_scale(), ?transform, "scale/transform changed (config)");
        }

        // Variable refresh rate (applied with the next frame).
        if surface.vrr.mode != config.vrr {
            info!(output = name, vrr = %config.vrr, "vrr mode changed (config)");
            surface.vrr.mode = config.vrr;
            surface.vrr.reset();
        }

        // Tearing (the next frame asks for it, or no longer).
        if surface.tearing.allowed != config.tearing {
            info!(
                output = name,
                tearing = config.tearing,
                supported = surface.tearing.supported,
                "tearing allowed changed (config)"
            );
            surface.tearing.allowed = config.tearing;
        }

        // Brightness changes final presentation even when the colour encoding stays the same.
        if surface.color.brightness != config.brightness {
            surface.sink.reset_buffers();
        }
        // Colour.
        surface.color.apply_config(config);
        if surface.color.effective_mode() != ColorMode::Auto {
            if let Some(token) = surface.color.auto_timer.take() {
                self.handle.remove(token);
            }
        }
        let desired = surface.color.desired_state();
        if desired != surface.color.current_target() {
            self.request_color_state(node, crtc, desired, ColorChangeReason::Config);
        }
        if mode_changed {
            // `use_mode`'s bandwidth fallback may have rendered empty frames on the sibling
            // outputs with whatever colour state the shared renderer had: redraw them all.
            self.backend.reset_device_buffers(Some(node));
            self.schedule_repaint_device_outputs(node);
            self.reclear_powered_off(node);
        }
        refused
    }

    /// Requests a repaint of every output of `node` (through the normal scheduling, unlike
    /// [`Skarn::schedule_repaint_device`] which also forgets in-flight frames).
    pub(crate) fn schedule_repaint_device_outputs(&mut self, node: DrmNode) {
        let outputs: Vec<Output> = self
            .backend
            .devices
            .get(&node)
            .map(|device| device.surfaces.values().map(|surface| surface.output.clone()).collect())
            .unwrap_or_default();
        for output in outputs {
            self.schedule_repaint_output(&output);
        }
    }

    /// Places every output: configured positions as given, the others left to right (in
    /// connector order) after everything placed so far.
    fn layout_outputs(&mut self) {
        let mut nodes: Vec<DrmNode> = self.backend.devices.keys().copied().collect();
        nodes.sort_by_key(|node| node.dev_id());
        let mut outputs: Vec<(Output, Option<[i32; 2]>)> = Vec::new();
        for node in nodes {
            for (connector, crtc) in self.connectors_in_order(node) {
                let Some(surface) = self
                    .backend
                    .devices
                    .get(&node)
                    .and_then(|device| device.surfaces.get(&crtc))
                else {
                    continue;
                };
                let position = self.output_config(&self.backend.output_name(node, &connector)).position;
                outputs.push((surface.output.clone(), position));
            }
        }

        if let Some(headless) = &self.backend.headless {
            for spec in &headless.connectors {
                if let Some(output) = self.space.outputs().find(|output| output.name() == spec.name) {
                    outputs.push((output.clone(), self.output_config(&spec.name).position));
                }
            }
        }
        let mut next_x = 0;
        for (output, configured) in outputs {
            let Some(geometry) = self.space.output_geometry(&output) else {
                continue;
            };
            let location: Point<i32, Logical> = match configured {
                Some([x, y]) => (x, y).into(),
                None => (next_x, 0).into(),
            };
            if geometry.loc != location {
                self.space.map_output(&output, location);
                output.change_current_state(None, None, None, Some(location));
                info!(output = output.name(), ?location, "position changed (config)");
            }
            next_x = next_x.max(location.x + geometry.size.w);
        }
        // The panels are laid out against the output's size, which a mode or scale change
        // moves; the windows follow the work area that comes out of it.
        let outputs: Vec<Output> = self.space.outputs().cloned().collect();
        for output in outputs {
            self.arrange_layers(&output);
        }
        // Lock surfaces are as large as their outputs.
        self.lock_outputs_changed();
        // Windows name the outputs they are on.
        self.ipc.touch(skarn_ipc::Topic::Outputs);
        self.ipc.touch_windows();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(width: u16, height: u16, hz: f32, preferred: bool) -> ModeCandidate {
        ModeCandidate {
            width,
            height,
            refresh_mhz: (hz * 1000.0).round() as i32,
            preferred,
        }
    }

    #[test]
    fn parses_mode_specs() {
        assert_eq!(
            parse_mode_spec("3840x2160@144"),
            Some(ModeSpec::Exact {
                width: 3840,
                height: 2160,
                refresh_hz: Some(144.0)
            })
        );
        assert_eq!(
            parse_mode_spec(" 1920X1080 "),
            Some(ModeSpec::Exact {
                width: 1920,
                height: 1080,
                refresh_hz: None
            })
        );
        assert_eq!(parse_mode_spec(" MAX "), Some(ModeSpec::Max));
        assert!(matches!(
            parse_mode_spec("2560x1440@59.94Hz"),
            Some(ModeSpec::Exact {
                refresh_hz: Some(hz),
                ..
            }) if hz == 59.94
        ));
        assert_eq!(parse_mode_spec("1920"), None);
        assert_eq!(parse_mode_spec("0x1080"), None);
        assert_eq!(parse_mode_spec("1920x1080@-5"), None);
        assert_eq!(parse_mode_spec("1920x1080@abc"), None);
    }

    #[test]
    fn picks_modes() {
        let modes = [
            mode(3840, 2160, 60.0, false),
            mode(3840, 2160, 144.0, true),
            mode(3840, 2160, 120.0, false),
            mode(2560, 1440, 165.0, false),
            mode(1920, 1080, 60.0, false),
        ];
        // No spec: the preferred mode.
        assert_eq!(pick_mode(&modes, None), Some(1));
        // Size only: preferred among that size, else the fastest.
        assert_eq!(pick_mode(&modes, parse_mode_spec("3840x2160").as_ref()), Some(1));
        assert_eq!(pick_mode(&modes, parse_mode_spec("2560x1440").as_ref()), Some(3));
        // Nearest refresh.
        assert_eq!(pick_mode(&modes, parse_mode_spec("3840x2160@119").as_ref()), Some(2));
        assert_eq!(pick_mode(&modes, parse_mode_spec("3840x2160@75").as_ref()), Some(0));
        // No such size.
        assert_eq!(pick_mode(&modes, parse_mode_spec("1280x720").as_ref()), None);
        // Max: most pixels, then the fastest (not the preferred one).
        assert_eq!(pick_mode(&modes, Some(&ModeSpec::Max)), Some(1));
        let with_240 = [
            mode(3840, 2160, 60.0, true),
            mode(3840, 2160, 240.0, false),
            mode(3840, 2160, 120.0, false),
            mode(5120, 1440, 60.0, false),
        ];
        assert_eq!(pick_mode(&with_240, Some(&ModeSpec::Max)), Some(1));
        assert_eq!(pick_mode(&with_240, None), Some(0));
        // No preferred flag: the first mode.
        let plain = [mode(1920, 1080, 60.0, false), mode(1280, 720, 60.0, false)];
        assert_eq!(pick_mode(&plain, None), Some(0));
        assert_eq!(pick_mode(&[], None), None);
    }

    #[test]
    fn parses_scales() {
        // `Scale` has no `PartialEq`: compare the integer and fractional views.
        let view = |scale: Scale| (scale.integer_scale(), scale.fractional_scale());
        assert_eq!(view(parse_scale(None, "x")), (1, 1.0));
        assert_eq!(view(parse_scale(Some(2.0), "x")), (2, 2.0));
        assert_eq!(view(parse_scale(Some(1.5), "x")), (2, 1.5));
        assert_eq!(view(parse_scale(Some(0.0), "x")), (1, 1.0));
        assert_eq!(view(parse_scale(Some(f64::NAN), "x")), (1, 1.0));
        assert_eq!(view(parse_scale(Some(9.0), "x")), (1, 1.0));
    }

    fn configure(output: &str) -> ConfigureOutput {
        ConfigureOutput {
            output: output.into(),
            ..ConfigureOutput::default()
        }
    }

    #[test]
    fn overrides_merge_over_the_configured_entry() {
        let config = crate::config::parse(
            "[outputs.\"DP-1\"]\nscale = 1.5\nmode = \"3840x2160@144\"\nhdr = \"on\"\n\
             [outputs.\"*\"]\nvrr = \"on\"\n",
        )
        .unwrap();
        let mut overrides = OutputOverrides::default();
        assert_eq!(overrides.effective(&config, "DP-1"), config.outputs["DP-1"].inherit(&config.outputs.get("*").cloned().unwrap_or_default()));
        assert_eq!(overrides.effective(&config, "HDMI-A-1"), config.outputs["*"]);
        assert_eq!(
            overrides.effective(&config, "DP-1").vrr,
            VrrMode::On,
            "unspecified settings inherit from \"*\""
        );

        // One key: the others stay as configured.
        let action = ConfigureOutput {
            scale: Some(1.25),
            ..configure("DP-1")
        };
        let next = overrides.next("DP-1", &action).unwrap();
        assert_eq!(overrides.set("DP-1", next), None);
        assert!(overrides.contains("DP-1") && !overrides.contains("HDMI-A-1"));
        let effective = overrides.effective(&config, "DP-1");
        assert_eq!(effective.scale, Some(1.25));
        assert_eq!(effective.mode.as_deref(), Some("3840x2160@144"));
        assert_eq!(effective.hdr, ColorMode::Hdr);
        assert!(!effective.tearing, "tearing stays off until it is asked for");

        // A second action merges over the first, in the config's spellings.
        let action = ConfigureOutput {
            transform: Some("flipped-90".into()),
            position: Some([-1920, 0]),
            vrr: Some("auto".into()),
            tearing: Some(true),
            hdr: Some("off".into()),
            sdr_white: Some(250.0),
            enabled: Some(true),
            ..configure("DP-1")
        };
        let next = overrides.next("DP-1", &action).unwrap();
        let previous = overrides.set("DP-1", next);
        assert_eq!(previous.as_ref().and_then(|patch| patch.scale), Some(1.25));
        let effective = overrides.effective(&config, "DP-1");
        assert_eq!(effective.scale, Some(1.25), "kept from the first override");
        assert_eq!(effective.transform.as_deref(), Some("flipped-90"));
        assert_eq!(effective.position, Some([-1920, 0]));
        assert_eq!(effective.vrr, VrrMode::Auto);
        assert!(effective.tearing);
        assert_eq!(effective.hdr, ColorMode::Sdr);
        assert_eq!(effective.sdr_white, 250.0);
        // Other outputs are untouched.
        assert_eq!(overrides.effective(&config, "HDMI-A-1"), config.outputs["*"]);
        assert!(!overrides.effective(&config, "HDMI-A-1").tearing);

        // A refused modeset puts the previous override back.
        overrides.restore("DP-1", previous);
        assert_eq!(overrides.effective(&config, "DP-1").transform, None);
        assert_eq!(overrides.effective(&config, "DP-1").scale, Some(1.25));
    }

    #[test]
    fn reset_and_a_reload_go_back_to_the_file() {
        let config = crate::config::parse("[outputs.\"DP-1\"]\nscale = 1.5\n").unwrap();
        let mut overrides = OutputOverrides::default();
        let action = ConfigureOutput {
            scale: Some(1.25),
            transform: Some("90".into()),
            ..configure("DP-1")
        };
        overrides.set("DP-1", overrides.next("DP-1", &action).unwrap());

        // `reset` with keys: those keys alone, the earlier ones dropped.
        let action = ConfigureOutput {
            transform: Some("180".into()),
            reset: true,
            ..configure("DP-1")
        };
        overrides.set("DP-1", overrides.next("DP-1", &action).unwrap());
        let effective = overrides.effective(&config, "DP-1");
        assert_eq!(effective.scale, Some(1.5));
        assert_eq!(effective.transform.as_deref(), Some("180"));

        // `reset` alone drops the override.
        let action = ConfigureOutput {
            reset: true,
            ..configure("DP-1")
        };
        overrides.set("DP-1", overrides.next("DP-1", &action).unwrap());
        assert!(!overrides.contains("DP-1"));
        assert_eq!(overrides.effective(&config, "DP-1"), config.outputs["DP-1"].inherit(&config.outputs.get("*").cloned().unwrap_or_default()));

        // A reload forgets every override (`try_reload_config` clears them).
        let action = ConfigureOutput {
            scale: Some(2.0),
            ..configure("DP-1")
        };
        overrides.set("DP-1", overrides.next("DP-1", &action).unwrap());
        overrides.set("HDMI-A-1", overrides.next("HDMI-A-1", &action).unwrap());
        overrides.clear();
        assert!(!overrides.contains("DP-1") && !overrides.contains("HDMI-A-1"));
        assert_eq!(overrides.effective(&config, "DP-1").scale, Some(1.5));
        assert_eq!(overrides.effective(&config, "HDMI-A-1").scale, None);
    }

    #[test]
    fn bad_override_values_are_refused() {
        let refused = |action: ConfigureOutput| OutputConfigPatch::from_action(&action).unwrap_err();
        assert!(refused(ConfigureOutput {
            mode: Some("big".into()),
            ..configure("DP-1")
        })
        .contains("mode"));
        for scale in [0.0, 0.25, 9.0, f64::NAN, f64::INFINITY] {
            assert!(refused(ConfigureOutput {
                scale: Some(scale),
                ..configure("DP-1")
            })
            .contains("scale"));
        }
        assert!(refused(ConfigureOutput {
            transform: Some("45".into()),
            ..configure("DP-1")
        })
        .contains("transform"));
        assert!(refused(ConfigureOutput {
            hdr: Some("bright".into()),
            ..configure("DP-1")
        })
        .contains("hdr"));
        assert!(refused(ConfigureOutput {
            vrr: Some("sometimes".into()),
            ..configure("DP-1")
        })
        .contains("vrr"));
        for sdr_white in [0.0, -10.0, f32::NAN] {
            assert!(refused(ConfigureOutput {
                sdr_white: Some(sdr_white),
                ..configure("DP-1")
            })
            .contains("sdr_white"));
        }
        for brightness in [0.0, 0.049, 1.01, f32::NAN, f32::INFINITY] {
            assert!(refused(ConfigureOutput { brightness: Some(brightness), ..configure("DP-1") }).contains("brightness"));
        }
        let mut config = OutputConfig::default();
        OutputConfigPatch::from_action(&ConfigureOutput { brightness: Some(0.5), ..configure("DP-1") }).unwrap().apply_to(&mut config);
        assert_eq!(config.brightness, 0.5);
        // The saturation of SDR content in HDR mode: 0 to 2, the ends included.
        for saturation in [-0.01, 2.01, f32::NAN, f32::INFINITY] {
            assert!(refused(ConfigureOutput { sdr_saturation: Some(saturation), ..configure("DP-1") }).contains("sdr_saturation"));
        }
        for saturation in [0.0, 1.3, 2.0] {
            let mut config = OutputConfig::default();
            OutputConfigPatch::from_action(&ConfigureOutput { sdr_saturation: Some(saturation), ..configure("DP-1") }).unwrap().apply_to(&mut config);
            assert_eq!(config.sdr_saturation, saturation);
        }
        // A later patch takes the saturation over and leaves what it does not name.
        let mut patch = OutputConfigPatch::from_action(&ConfigureOutput { sdr_saturation: Some(1.4), sdr_white: Some(250.0), ..configure("DP-1") }).unwrap();
        patch.merge(OutputConfigPatch::from_action(&ConfigureOutput { sdr_saturation: Some(0.8), ..configure("DP-1") }).unwrap());
        assert_eq!((patch.sdr_saturation, patch.sdr_white), (Some(0.8), Some(250.0)));
        // The file's aliases are accepted.
        let patch = OutputConfigPatch::from_action(&ConfigureOutput {
            mode: Some("max".into()),
            hdr: Some("hdr".into()),
            vrr: Some("true".into()),
            scale: Some(2.0),
            ..configure("DP-1")
        })
        .unwrap();
        assert_eq!(patch.hdr, Some(ColorMode::Hdr));
        assert_eq!(patch.vrr, Some(VrrMode::On));
        // Nothing set is no override.
        assert!(OutputConfigPatch::from_action(&configure("DP-1")).unwrap().is_empty());
    }

    #[test]
    fn parses_transforms() {
        assert_eq!(parse_transform("normal"), Some(Transform::Normal));
        assert_eq!(parse_transform(" 90 "), Some(Transform::_90));
        assert_eq!(parse_transform("180"), Some(Transform::_180));
        assert_eq!(parse_transform("270"), Some(Transform::_270));
        assert_eq!(parse_transform("Flipped"), Some(Transform::Flipped));
        assert_eq!(parse_transform("flipped-90"), Some(Transform::Flipped90));
        assert_eq!(parse_transform("flipped-180"), Some(Transform::Flipped180));
        assert_eq!(parse_transform("flipped-270"), Some(Transform::Flipped270));
        assert_eq!(parse_transform("45"), None);
    }
}

#[cfg(test)]
mod settings_patch_tests {
    use super::*;

    #[test]
    fn every_colour_field_and_nullable_reset_survives_patch_merging() {
        let config = crate::config::parse("[outputs.\"*\"]\nmax_luminance = 1500.0\nscale = 1.5\n").unwrap();
        let mut overrides = OutputOverrides::default();
        let initial = ConfigureOutput { output: "DP-1".into(), sdr_transfer: Some("srgb".into()), auto_hdr_timeout: Some(0.0), min_luminance: Some(0.0), max_fall: Some(250.0), clear: vec!["max_luminance".into(), "scale".into()], ..Default::default() };
        overrides.set("DP-1", overrides.next("DP-1", &initial).unwrap());
        let resolved = overrides.effective(&config, "DP-1");
        assert_eq!(resolved.sdr_transfer, crate::color::SdrTransfer::Srgb);
        assert_eq!(resolved.auto_hdr_timeout, 0.0);
        assert_eq!(resolved.min_luminance, Some(0.0));
        assert_eq!(resolved.max_fall, Some(250.0));
        assert_eq!(resolved.max_luminance, None);
        assert_eq!(resolved.scale, None);
        let later = ConfigureOutput { output: "DP-1".into(), scale: Some(2.0), clear: vec!["max_fall".into()], ..Default::default() };
        overrides.set("DP-1", overrides.next("DP-1", &later).unwrap());
        let resolved = overrides.effective(&config, "DP-1");
        assert_eq!(resolved.scale, Some(2.0));
        assert_eq!(resolved.max_fall, None);
        assert_eq!(resolved.max_luminance, None);
        for action in [
            ConfigureOutput { scale: Some(1.0), clear: vec!["scale".into()], ..Default::default() },
            ConfigureOutput { clear: vec!["brightness".into()], ..Default::default() },
            ConfigureOutput { max_luminance: Some(0.0), ..Default::default() },
            ConfigureOutput { auto_hdr_timeout: Some(f32::NAN), ..Default::default() },
        ] { assert!(OutputConfigPatch::from_action(&action).is_err()); }
    }

    /// `icc_profile` names a file that is a display profile: set, kept by other changes and
    /// cleared, and refused before anything changes when the file is none.
    #[test]
    fn an_icc_profile_is_set_and_cleared_and_what_is_no_profile_is_refused() {
        let file = crate::color::icc::tests::written("patch", &crate::color::Primaries::DISPLAY_P3, 2.2);
        let path = file.to_string_lossy().into_owned();
        let config = crate::config::parse("").unwrap();
        let mut overrides = OutputOverrides::default();
        let set = ConfigureOutput { output: "DP-1".into(), icc_profile: Some(path.clone()), ..Default::default() };
        overrides.set("DP-1", overrides.next("DP-1", &set).unwrap());
        assert_eq!(overrides.effective(&config, "DP-1").icc_profile.as_deref(), Some(path.as_str()));
        let other = ConfigureOutput { output: "DP-1".into(), scale: Some(2.0), ..Default::default() };
        overrides.set("DP-1", overrides.next("DP-1", &other).unwrap());
        assert_eq!(overrides.effective(&config, "DP-1").icc_profile.as_deref(), Some(path.as_str()));
        assert_eq!(overrides.effective(&config, "DP-2").icc_profile, None);

        // Cleared: the file's own too.
        let with = crate::config::parse(&format!("[outputs.\"DP-1\"]\nicc_profile = \"{path}\"\n")).unwrap();
        assert_eq!(OutputOverrides::default().effective(&with, "DP-1").icc_profile.as_deref(), Some(path.as_str()));
        let clear = ConfigureOutput { output: "DP-1".into(), clear: vec!["icc_profile".into()], ..Default::default() };
        overrides.set("DP-1", overrides.next("DP-1", &clear).unwrap());
        assert_eq!(overrides.effective(&with, "DP-1").icc_profile, None);

        // No profile: a path that is not absolute, a file that is not there, one that is no
        // profile, and both set and cleared.
        let other = file.with_file_name("something-else.icc");
        std::fs::write(&other, b"nothing of the kind").unwrap();
        for bad in ["", "monitor.icc", "/nowhere/monitor.icc", &other.to_string_lossy()] {
            let action = ConfigureOutput { icc_profile: Some(bad.to_owned()), ..Default::default() };
            let refused = OutputConfigPatch::from_action(&action).unwrap_err();
            assert!(refused.contains("icc_profile"), "{bad}: {refused}");
        }
        let both = ConfigureOutput { icc_profile: Some(path), clear: vec!["icc_profile".into()], ..Default::default() };
        assert!(OutputConfigPatch::from_action(&both).is_err());
    }
}
