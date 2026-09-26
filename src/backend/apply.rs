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

use smithay::{
    backend::drm::{output::DrmOutputRenderElements, DrmNode},
    output::{Mode as WlMode, Output, Scale},
    reexports::drm::control::{connector, crtc, Mode as DrmMode, ModeTypeFlags},
    utils::{Logical, Point, Transform},
};
use tracing::{debug, info, warn};

use super::{device::OutputId, hdr::ColorChangeReason, render_elements::SkarnRenderElement};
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

/// Selects the connector mode for `spec` (see [`pick_mode`]); a spec that matches nothing is
/// logged and the preferred mode is used. `None` only when the connector has no modes.
pub fn select_mode(modes: &[DrmMode], spec: Option<&str>, output_name: &str) -> Option<DrmMode> {
    let candidates: Vec<ModeCandidate> = modes
        .iter()
        .map(|mode| {
            let (width, height) = mode.size();
            ModeCandidate {
                width,
                height,
                refresh_mhz: WlMode::from(*mode).refresh,
                preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
            }
        })
        .collect();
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

/// The output name of a connector (`DP-1`, `HDMI-A-2`, ...).
pub fn output_name(connector: &connector::Info) -> String {
    format!("{}-{}", connector.interface().as_str(), connector.interface_id())
}

impl Skarn {
    /// The configuration of the output called `name`: the exact entry, else `"*"`, else the
    /// defaults.
    pub fn output_config(&self, name: &str) -> OutputConfig {
        self.config
            .outputs
            .get(name)
            .or_else(|| self.config.outputs.get("*"))
            .cloned()
            .unwrap_or_default()
    }

    /// Applies `config` to every output and device. Called at startup and on every successful
    /// config reload; must be idempotent and must never panic on a bad value (log and skip).
    pub fn apply_config(&mut self, config: &Config) {
        if self.config != *config {
            self.config = config.clone();
        }
        self.apply_decorations_config(&config.decorations);
        self.capture.set_policy(config.capture.clients);
        self.screenshot.apply_config(&config.screenshot);
        self.apply_env_config(&config.general);
        self.set_portal_enabled(config.general.portal);
        // `[workspaces]` before the outputs change, so that an output enabled below already
        // knows the rules.
        self.sync_workspaces_config();
        let mut nodes: Vec<DrmNode> = self.backend.devices.keys().copied().collect();
        nodes.sort_by_key(|node| node.dev_id());
        for node in nodes {
            self.apply_output_config(node);
        }
        self.layout_outputs();
        // What an output that moved shows moves with it; only windows really left on no output
        // are placed again below.
        self.workspace_outputs_moved();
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
    fn connectors_in_order(&self, node: DrmNode) -> Vec<(connector::Info, crtc::Handle)> {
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

    /// Applies the output configuration to every connector of `node`.
    fn apply_output_config(&mut self, node: DrmNode) {
        for (connector, crtc) in self.connectors_in_order(node) {
            let name = output_name(&connector);
            let config = self.output_config(&name);
            let Some(device) = self.backend.devices.get_mut(&node) else {
                return;
            };
            let has_surface = device.surfaces.contains_key(&crtc);
            let Some(kms) = device.kms.as_mut() else {
                return;
            };
            let was_disabled = kms.disabled_outputs.contains(&connector.handle());

            if !config.enabled {
                if has_surface {
                    self.disable_output(node, &connector, crtc);
                } else {
                    kms.disabled_outputs.insert(connector.handle());
                }
                continue;
            }
            if !has_surface {
                if was_disabled {
                    info!(output = name, "output enabled by the configuration");
                    self.connector_connected(node, connector, crtc);
                } else {
                    debug!(output = name, "connector has no output (initialisation failed earlier), skipping");
                }
                continue;
            }
            self.apply_surface_config(node, crtc, &connector, &config);
        }
    }

    /// Applies mode, scale, transform and colour settings to an existing output.
    fn apply_surface_config(&mut self, node: DrmNode, crtc: crtc::Handle, connector: &connector::Info, config: &OutputConfig) {
        let Some(device) = self.backend.devices.get_mut(&node) else {
            return;
        };
        let Some(surface) = device.surfaces.get_mut(&crtc) else {
            return;
        };
        let output = surface.output.clone();
        let name = output.name();

        // Mode.
        let mut mode_changed = false;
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
                    Err(err) => warn!(output = name, "cannot switch to the configured mode: {err}"),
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
                let position = self.output_config(&output_name(&connector)).position;
                outputs.push((surface.output.clone(), position));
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
