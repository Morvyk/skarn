//! Output settings and the compositor-owned trial lease. The unchanged file and the previous
//! override map are the recovery points. Only a successful reload of the acknowledged candidate
//! ends persistence; dropping the settings client never leaves an unconfirmed modeset behind.
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use skarn_ipc::{
    model::{Mode, Power},
    request::{OutputPreviewReply, OutputSettings, OutputSettingsReply, PreviewOutputsParams},
    ErrorBody, ErrorCode,
};
use smithay::reexports::calloop::{
    timer::{TimeoutAction, Timer},
    RegistrationToken,
};

use super::{server::Handled, ConnId, JobId};
use crate::{
    backend::{
        apply::{parse_mode_spec, pick_mode, ModeCandidate, OutputOverrides},
        hdr::ColorChangeReason,
    },
    color::ColorMode,
    config::OutputConfig,
    state::Skarn,
};

const APPLY_TIME: Duration = Duration::from_secs(2);
const PREVIEW_TIME: Duration = Duration::from_secs(15);
const SAVE_TIME: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Applying,
    Previewing,
    Persisting,
    Verifying,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Applying => "applying",
            Self::Previewing => "previewing",
            Self::Persisting => "persisting",
            Self::Verifying => "verifying",
        }
    }
}

#[derive(Debug)]
struct Lease {
    id: u64,
    owner: ConnId,
    phase: Phase,
    deadline: Instant,
    candidate: String,
    previous: OutputOverrides,
    hdr_toggles: BTreeMap<String, Option<ColorMode>>,
    targets: BTreeMap<String, OutputConfig>,
    topology: Vec<String>,
    job: Option<JobId>,
}

impl Lease {
    fn reply(&self) -> OutputPreviewReply {
        OutputPreviewReply {
            lease: self.id,
            state: self.phase.name().into(),
            remaining_ms: self
                .deadline
                .saturating_duration_since(Instant::now())
                .as_millis() as u64,
            message: String::new(),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct OutputPreviews {
    active: Option<Lease>,
    timer: Option<RegistrationToken>,
    next: u64,
    recent: VecDeque<OutputPreviewReply>,
}

fn invalid(message: impl Into<String>) -> ErrorBody {
    ErrorBody::new(ErrorCode::InvalidParams, message)
}
fn encode<T: serde::Serialize>(value: T) -> Result<Value, ErrorBody> {
    serde_json::to_value(value).map_err(|e| ErrorBody::new(ErrorCode::InternalError, e.to_string()))
}

/// Fingerprints exclude focus, content-driven HDR/VRR activity and workspaces: those are not
/// edits to the arrangement. Connector modes, configured policies and actual geometry are.
fn revision(outputs: &[OutputSettings]) -> String {
    let values: Vec<_> = outputs.iter().map(|o| json!({
        "name": o.name, "modes": o.modes, "configuration": o.configuration,
        "hdr_capable": o.hdr_capable, "vrr_capable": o.vrr_capable, "tearing_capable": o.tearing_capable,
        "mirroring": o.mirroring,
        "current": o.current.as_ref().map(|c| json!({"mode": c.mode, "logical": c.logical,
            "scale": c.scale, "transform": c.transform, "hdr_policy": c.hdr.mode, "power": c.power}))
    })).collect();
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&values).expect("output data serializes"))
    )
}

fn selected_mode(modes: &[Mode], config: &OutputConfig) -> Result<Mode, ErrorBody> {
    let candidates: Vec<_> = modes
        .iter()
        .map(|m| ModeCandidate {
            width: m.width as u16,
            height: m.height as u16,
            refresh_mhz: m.refresh_mhz as i32,
            preferred: m.preferred,
        })
        .collect();
    let spec = config
        .mode
        .as_deref()
        .map(|m| parse_mode_spec(m).ok_or_else(|| invalid(format!("invalid mode {m}"))))
        .transpose()?;
    pick_mode(&candidates, spec.as_ref())
        .map(|i| modes[i])
        .ok_or_else(|| invalid("monitor does not offer the requested mode"))
}

/// Preflight uses the same rounding and connector order as layout_outputs. Coordinates use i64
/// for comparisons so malicious i32 positions cannot wrap an edge into a seemingly valid layout.
fn check_layout(
    outputs: &[OutputSettings],
    targets: &BTreeMap<String, OutputConfig>,
) -> Result<(), ErrorBody> {
    let mut rects = Vec::new();
    let mut next_x = 0i64;
    let mut lit = false;
    // Which output each one asks to mirror, for those that are to be on.
    let asks = |name: &str| targets.get(name).filter(|config| config.enabled).map(|config| config.mirror.clone());
    for output in outputs {
        let config = &targets[&output.name];
        if !config.enabled {
            continue;
        }
        let mode = selected_mode(&output.modes, config)?;
        // A mirror is in no layout: its mode is all that is checked.
        if crate::mirror::source(&output.name, &asks).is_some() {
            continue;
        }
        let scale = config.scale.unwrap_or(1.0);
        if !scale.is_finite() || !(0.5..=8.0).contains(&scale) {
            return Err(invalid("scale must be in 0.5 ..= 8"));
        }
        let rotated = matches!(
            config.transform.as_deref(),
            Some("90" | "270" | "flipped-90" | "flipped-270")
        );
        let (w, h) = if rotated {
            (mode.height, mode.width)
        } else {
            (mode.width, mode.height)
        };
        let (w, h) = (
            (f64::from(w) / scale).round() as i64,
            (f64::from(h) / scale).round() as i64,
        );
        let [x, y] = config
            .position
            .map(|[x, y]| [i64::from(x), i64::from(y)])
            .unwrap_or([next_x, 0]);
        if w <= 0 || h <= 0 || x + w > i64::from(i32::MAX) || y + h > i64::from(i32::MAX) {
            return Err(invalid(
                "output rectangle is outside the supported coordinate range",
            ));
        }
        next_x = next_x.max(x + w);
        rects.push((x, y, x + w, y + h));
        lit |= output
            .current
            .as_ref()
            .map_or(true, |o| o.power == Power::On);
    }
    if !lit {
        return Err(invalid("the last lit monitor cannot be disabled"));
    }
    let adjacent = |a: (i64, i64, i64, i64), b: (i64, i64, i64, i64)| {
        ((a.2 == b.0 || b.2 == a.0) && a.1.max(b.1) < a.3.min(b.3))
            || ((a.3 == b.1 || b.3 == a.1) && a.0.max(b.0) < a.2.min(b.2))
    };
    for (i, a) in rects.iter().enumerate() {
        for b in &rects[i + 1..] {
            if a.0.max(b.0) < a.2.min(b.2) && a.1.max(b.1) < a.3.min(b.3) {
                return Err(invalid("monitor rectangles overlap"));
            }
        }
    }
    let mut connected = BTreeSet::from([0]);
    loop {
        let before = connected.len();
        for (i, a) in rects.iter().enumerate() {
            if connected.iter().any(|j| adjacent(*a, rects[*j])) {
                connected.insert(i);
            }
        }
        if connected.len() == before {
            break;
        }
    }
    if connected.len() != rects.len() {
        return Err(invalid(
            "monitors must share edges in one connected arrangement",
        ));
    }
    Ok(())
}

impl Skarn {
    /// Includes disabled connectors without manufacturing a wl_output for them. Keeping this
    /// separate from `outputs` preserves existing clients' assumption that outputs are enabled.
    pub(crate) fn ipc_output_settings(&self) -> OutputSettingsReply {
        let current = self.ipc_outputs();
        let mut outputs = Vec::new();
        if let Some(headless) = &self.backend.headless {
            for spec in &headless.connectors {
                let caps = crate::backend::headless::hdr_capabilities(spec.hdr);
                outputs.push(OutputSettings {
                    name: spec.name.clone(),
                    modes: spec
                        .modes()
                        .iter()
                        .enumerate()
                        .map(|(i, m)| Mode {
                            width: m.size.w,
                            height: m.size.h,
                            refresh_mhz: m.refresh as u32,
                            preferred: i == 0,
                        })
                        .collect(),
                    hdr_capable: Some(spec.hdr && !self.backend.options.disable_hdr),
                    vrr_capable: Some(false),
                    tearing_capable: Some(false),
                    edid_max_luminance: caps.max_luminance,
                    edid_min_luminance: caps.min_luminance,
                    edid_max_fall: caps.max_fall,
                    ..OutputSettings::default()
                });
            }
        } else {
            let mut nodes: Vec<_> = self.backend.devices.keys().copied().collect();
            nodes.sort_by_key(|n| n.dev_id());
            for node in nodes {
                for (connector, _) in self.connectors_in_order(node) {
                    let modes = connector
                        .modes()
                        .iter()
                        .map(|m| {
                            let mode = smithay::output::Mode::from(*m);
                            Mode {
                                width: mode.size.w,
                                height: mode.size.h,
                                refresh_mhz: mode.refresh as u32,
                                preferred: m.mode_type().contains(
                                    smithay::reexports::drm::control::ModeTypeFlags::PREFERRED,
                                ),
                            }
                        })
                        .collect();
                    outputs.push(OutputSettings {
                        name: self.backend.output_name(node, &connector),
                        modes,
                        ..OutputSettings::default()
                    });
                }
            }
        }
        for entry in &mut outputs {
            entry.current = current.iter().find(|o| o.name == entry.name).cloned();
            entry.configuration = serde_json::to_value(self.output_config(&entry.name))
                .expect("output config serializes");
            if let Some(surface) = self
                .backend
                .devices
                .values()
                .flat_map(|d| d.surfaces.values())
                .find(|s| s.output.name() == entry.name)
            {
                entry.hdr_capable = Some(surface.color.hdr_capable);
                entry.vrr_capable = Some(surface.vrr.supported());
                entry.tearing_capable = Some(surface.tearing.supported);
                entry.mirroring = surface.mirror.clone();
                let caps = surface.color.capabilities;
                entry.edid_max_luminance = caps.max_luminance;
                entry.edid_min_luminance = caps.min_luminance;
                entry.edid_max_fall = caps.max_fall;
            }
        }
        OutputSettingsReply {
            revision: revision(&outputs),
            outputs,
            config_reloads: self.ipc.config_info.reloads,
        }
    }

    /// Several `configure-output` overrides as one arrangement (wlr-output-management's
    /// `apply`, and its `test` when `apply` is false): each is checked as `configure-output`
    /// checks it, against the outputs as the others leave them, so one output may take over
    /// from another; then all are applied, the outputs that come on first. If the driver
    /// refuses any of it, every override is put back as it was. Positions are taken as given:
    /// unlike the settings app's preview, gaps and overlaps are the caller's business.
    pub(crate) fn arrange_outputs(
        &mut self,
        actions: &[skarn_ipc::action::ConfigureOutput],
        apply: bool,
    ) -> Result<(), ErrorBody> {
        self.output_preview_writer_allowed()?;
        let snapshot = self.ipc_output_settings();
        let mut overrides = self.backend.output_overrides.clone();
        let mut seen = BTreeSet::new();
        for action in actions {
            let name = action.output.as_str();
            if !seen.insert(name) {
                return Err(invalid(format!("{name} is named twice")));
            }
            let entry = snapshot
                .outputs
                .iter()
                .find(|output| output.name == name)
                .ok_or_else(|| ErrorBody::new(ErrorCode::NoSuchOutput, format!("no output `{name}`")))?;
            let patch = overrides.next(name, action).map_err(invalid)?;
            overrides.set(name, patch);
            let wanted = overrides.effective(&self.config, name);
            if wanted.enabled {
                selected_mode(&entry.modes, &wanted).map_err(|err| invalid(format!("{name}: {}", err.message)))?;
                let scale = wanted.scale.unwrap_or(1.0);
                if !scale.is_finite() || !(0.5..=8.0).contains(&scale) {
                    return Err(invalid(format!("{name}: scale must be in 0.5 ..= 8")));
                }
            }
        }
        // Something must be left to show the session: an output that is to be on and is not
        // powered off now.
        let lit = snapshot.outputs.iter().any(|output| {
            overrides.effective(&self.config, &output.name).enabled
                && output.current.as_ref().map_or(true, |current| current.power == Power::On)
        });
        if !lit {
            return Err(invalid("the last lit monitor cannot be disabled"));
        }
        if !apply {
            return Ok(());
        }
        let previous = std::mem::replace(&mut self.backend.output_overrides, overrides);
        if let Err(error) = self.apply_output_preview_map() {
            tracing::warn!("arranging the outputs failed: {error}; the previous overrides are back");
            self.backend.output_overrides = previous;
            let _ = self.apply_output_preview_map();
            return Err(ErrorBody::new(ErrorCode::IoError, error));
        }
        Ok(())
    }

    pub(crate) fn output_preview_writer_allowed(&self) -> Result<(), ErrorBody> {
        if self.ipc.output_previews.active.is_some() {
            Err(ErrorBody::new(
                ErrorCode::Busy,
                "an output preview owns the arrangement",
            ))
        } else {
            Ok(())
        }
    }

    pub(crate) fn ipc_preview_outputs(
        &mut self,
        owner: ConnId,
        params: &PreviewOutputsParams,
    ) -> Handled {
        match self.begin_output_preview(owner, params) {
            Ok(job) => Handled::Pending(job),
            Err(err) => Handled::Done(Err(err)),
        }
    }

    fn begin_output_preview(
        &mut self,
        owner: ConnId,
        params: &PreviewOutputsParams,
    ) -> Result<JobId, ErrorBody> {
        self.output_preview_writer_allowed()?;
        if self.is_locked() {
            return Err(ErrorBody::new(
                ErrorCode::Busy,
                "unlock before testing a monitor arrangement",
            ));
        }
        if params.outputs.is_empty() || params.outputs.len() > 32 {
            return Err(invalid("preview needs 1 ..= 32 output patches"));
        }
        if params.candidate_sha256.len() != 64
            || !params
                .candidate_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
        {
            return Err(invalid("candidate_sha256 must be a SHA-256 hex digest"));
        }
        let snapshot = self.ipc_output_settings();
        if params.revision != snapshot.revision || params.config_reloads != snapshot.config_reloads
        {
            return Err(invalid(
                "outputs or configuration changed; refresh before testing",
            ));
        }
        let mut overrides = self.backend.output_overrides.clone();
        let mut seen = BTreeSet::new();
        for action in &params.outputs {
            if !seen.insert(&action.output) {
                return Err(invalid("a preview names an output twice"));
            }
            if !action.reset {
                return Err(invalid(
                    "preview patches must replace previous overrides (reset = true)",
                ));
            }
            let entry = snapshot
                .outputs
                .iter()
                .find(|o| o.name == action.output)
                .ok_or_else(|| ErrorBody::new(ErrorCode::NoSuchOutput, &action.output))?;
            let patch = overrides.next(&action.output, action).map_err(invalid)?;
            overrides.set(&action.output, patch);
            let wanted = overrides.effective(&self.config, &action.output);
            if wanted.enabled {
                selected_mode(&entry.modes, &wanted)?;
            }
            if wanted.hdr == ColorMode::Hdr && entry.hdr_capable == Some(false) {
                return Err(invalid(format!("{} does not support HDR", action.output)));
            }
        }
        let targets: BTreeMap<_, _> = snapshot
            .outputs
            .iter()
            .map(|o| (o.name.clone(), overrides.effective(&self.config, &o.name)))
            .collect();
        check_layout(&snapshot.outputs, &targets)?;
        let hdr_toggles = self
            .backend
            .devices
            .values()
            .flat_map(|d| d.surfaces.values())
            .map(|s| (s.output.name(), s.color.override_mode))
            .collect();
        self.ipc.output_previews.next += 1;
        let id = self.ipc.output_previews.next;
        let job = self.ipc.new_job(owner);
        self.ipc.output_previews.active = Some(Lease {
            id,
            owner,
            phase: Phase::Applying,
            deadline: Instant::now() + APPLY_TIME,
            candidate: params.candidate_sha256.to_ascii_lowercase(),
            previous: self.backend.output_overrides.clone(),
            hdr_toggles,
            targets,
            topology: snapshot.outputs.iter().map(|o| o.name.clone()).collect(),
            job: Some(job),
        });
        // Install the whole map first. Enabling before disabling keeps the last-lit guard valid
        // when one output replaces another; no other request can interleave this loop turn.
        self.backend.output_overrides = overrides;
        if let Err(error) = self.apply_output_preview_map() {
            self.end_output_preview("failed", &error, true);
        } else {
            self.output_preview_refresh();
            self.arm_output_preview_timer();
        }
        Ok(job)
    }

    fn apply_output_preview_map(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Some(h) = &self.backend.headless {
            let mut names: Vec<_> = h.connectors.iter().map(|s| s.name.clone()).collect();
            names.sort_by_key(|n| !self.output_config(n).enabled);
            for name in names {
                if let Err(e) = self.apply_headless_output_config(&name) {
                    errors.push(format!("{name}: {e}"));
                }
            }
        } else {
            let mut connectors: Vec<_> = self
                .backend
                .devices
                .keys()
                .flat_map(|node| {
                    self.connectors_in_order(*node)
                        .into_iter()
                        .map(move |(c, crtc)| (*node, c, crtc))
                })
                .collect();
            connectors.sort_by_key(|(node, c, _)| !self.output_config(&self.backend.output_name(*node, c)).enabled);
            for (node, c, crtc) in connectors {
                if let Err(e) = self.apply_connector_config(node, &c, crtc) {
                    errors.push(format!("{}: {e}", self.backend.output_name(node, &c)));
                }
            }
        }
        self.outputs_reconfigured();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn arm_output_preview_timer(&mut self) {
        if let Some(token) = self.ipc.output_previews.timer.take() {
            self.handle.remove(token);
        }
        let Some(lease) = &self.ipc.output_previews.active else {
            return;
        };
        let at = if matches!(lease.phase, Phase::Applying | Phase::Verifying) {
            lease
                .deadline
                .min(Instant::now() + Duration::from_millis(25))
        } else {
            lease.deadline
        };
        match self
            .handle
            .insert_source(Timer::from_deadline(at), |_, _, state| {
                state.ipc.output_previews.timer = None;
                state.output_preview_refresh();
                state.arm_output_preview_timer();
                TimeoutAction::Drop
            }) {
            Ok(token) => self.ipc.output_previews.timer = Some(token),
            Err(e) => {
                self.end_output_preview("failed", &format!("cannot arm rollback timer: {e}"), true)
            }
        }
    }

    /// Called by loop turns and the one bounded lease timer, never by idle polling. Checking the
    /// physical connector registry distinguishes a deliberate disable from an unplug.
    pub(crate) fn output_preview_refresh(&mut self) {
        let Some(lease) = &self.ipc.output_previews.active else {
            return;
        };
        let topology: Vec<_> = if let Some(h) = &self.backend.headless {
            h.connectors.iter().map(|s| s.name.clone()).collect()
        } else {
            let mut nodes: Vec<_> = self.backend.devices.keys().copied().collect();
            nodes.sort_by_key(|n| n.dev_id());
            nodes
                .into_iter()
                .flat_map(|n| {
                    self.connectors_in_order(n)
                        .into_iter()
                        .map(|(c, _)| self.backend.output_name(n, &c))
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        if topology != lease.topology {
            self.end_output_preview("reverted", "connected monitors changed", true);
            return;
        }
        if Instant::now() >= lease.deadline {
            self.end_output_preview("reverted", "preview deadline expired", true);
            return;
        }
        if !matches!(lease.phase, Phase::Applying | Phase::Verifying) {
            return;
        }
        let mut ready = true;
        let mut failure = None;
        for (name, config) in &lease.targets {
            if serde_json::to_value(self.output_config(name)).ok()
                != serde_json::to_value(config).ok()
            {
                failure = Some(format!(
                    "{name}: the saved configuration differs from the approved target"
                ));
                break;
            }
            let surface = self
                .backend
                .devices
                .values()
                .flat_map(|d| d.surfaces.values())
                .find(|s| s.output.name() == *name);
            if !config.enabled {
                ready &= surface.is_none();
                continue;
            }
            let Some(s) = surface else {
                failure = Some(format!("{name} could not be enabled"));
                break;
            };
            let desired = s.color.desired_state();
            if config.hdr == ColorMode::Hdr && !s.color.hdr_capable {
                failure = Some(format!("{name} cannot enable HDR"));
                break;
            }
            ready &= s.color.mode == config.hdr
                && s.color.sdr_white == config.sdr_white
                && s.color.sdr_transfer == config.sdr_transfer
                && s.color.sdr_saturation == config.sdr_saturation
                && s.color.max_luminance == config.max_luminance
                && s.color.min_luminance == config.min_luminance
                && s.color.max_fall == config.max_fall;
            if s.color.is_failed(&desired) {
                failure = Some(format!("{name} rejected the colour state"));
                break;
            }
            ready &= s.color.pending.is_none() && s.color.state == desired;
            let scale = config.scale.unwrap_or(1.0);
            ready &= s.output.current_scale().fractional_scale() == scale;
            if let Some(transform) = config
                .transform
                .as_deref()
                .and_then(crate::backend::apply::parse_transform)
            {
                ready &= s.output.current_transform() == transform;
            }
            let modes: Vec<_> = s
                .output
                .modes()
                .iter()
                .map(|m| Mode {
                    width: m.size.w,
                    height: m.size.h,
                    refresh_mhz: m.refresh as u32,
                    preferred: s.output.preferred_mode() == Some(*m),
                })
                .collect();
            if let Ok(wanted) = selected_mode(&modes, config) {
                ready &= s.output.current_mode().is_some_and(|m| {
                    m.size.w == wanted.width
                        && m.size.h == wanted.height
                        && m.refresh as u32 == wanted.refresh_mhz
                });
            }
            // A mirror is in no layout: it has no place to be at.
            if let Some([x, y]) = config.position.filter(|_| s.mirror.is_none()) {
                ready &= self
                    .space
                    .output_geometry(&s.output)
                    .is_some_and(|g| g.loc.x == x && g.loc.y == y);
            }
            ready &= s.color.brightness == config.brightness;
        }
        if let Some(failure) = failure {
            self.end_output_preview("failed", &failure, true);
            return;
        }
        if ready {
            let lease = self.ipc.output_previews.active.as_mut().unwrap();
            if lease.phase == Phase::Verifying {
                self.end_output_preview("kept", "configuration saved and applied", false);
            } else {
                lease.phase = Phase::Previewing;
                lease.deadline = Instant::now() + PREVIEW_TIME;
                let reply = lease.reply();
                if let Some(job) = lease.job.take() {
                    self.ipc.complete(job, Ok(reply));
                }
                self.arm_output_preview_timer();
            }
        }
    }

    pub(crate) fn ipc_keep_output_preview(
        &mut self,
        owner: ConnId,
        id: u64,
    ) -> Result<Value, ErrorBody> {
        self.output_preview_refresh();
        let lease = self
            .ipc
            .output_previews
            .active
            .as_mut()
            .filter(|l| l.id == id && l.owner == owner)
            .ok_or_else(|| invalid("this connection has no such active preview"))?;
        if lease.phase != Phase::Previewing {
            return Err(invalid("preview is not awaiting confirmation"));
        }
        lease.phase = Phase::Persisting;
        lease.deadline = Instant::now() + SAVE_TIME;
        let reply = lease.reply();
        self.arm_output_preview_timer();
        encode(reply)
    }

    pub(crate) fn ipc_revert_output_preview(
        &mut self,
        owner: ConnId,
        id: u64,
    ) -> Result<Value, ErrorBody> {
        let lease = self
            .ipc
            .output_previews
            .active
            .as_ref()
            .filter(|l| l.id == id && l.owner == owner)
            .ok_or_else(|| invalid("this connection has no such active preview"))?;
        if lease.phase == Phase::Verifying {
            return Err(invalid("the file is already saved"));
        }
        self.end_output_preview("reverted", "reverted by the editor", true);
        self.ipc_output_preview_status(id)
    }

    pub(crate) fn ipc_output_preview_status(&mut self, id: u64) -> Result<Value, ErrorBody> {
        self.output_preview_refresh();
        if let Some(lease) = self
            .ipc
            .output_previews
            .active
            .as_ref()
            .filter(|l| l.id == id)
        {
            return encode(lease.reply());
        }
        self.ipc
            .output_previews
            .recent
            .iter()
            .find(|r| r.lease == id)
            .cloned()
            .ok_or_else(|| invalid("unknown or expired preview record"))
            .and_then(encode)
    }

    pub(crate) fn output_preview_connection_closed(&mut self, owner: ConnId) {
        if self
            .ipc
            .output_previews
            .active
            .as_ref()
            .is_some_and(|l| l.owner == owner && l.phase != Phase::Verifying)
        {
            self.end_output_preview("reverted", "settings connection closed", true);
        }
    }

    pub(crate) fn output_preview_locked(&mut self) {
        self.end_output_preview("reverted", "session locked", true);
    }

    /// Runs with the fingerprint of the exact bytes parsed by the reloader, before it clears
    /// overrides. A different file wins; rollback must never reapply an obsolete baseline.
    pub(crate) fn output_preview_config_loaded(&mut self, digest: &str) {
        let Some(lease) = self.ipc.output_previews.active.as_mut() else {
            return;
        };
        if lease.phase == Phase::Verifying && lease.candidate == digest {
            return;
        }
        if lease.phase == Phase::Persisting
            && lease.candidate == digest
            && Instant::now() < lease.deadline
        {
            lease.phase = Phase::Verifying;
            lease.deadline = Instant::now() + APPLY_TIME;
            self.arm_output_preview_timer();
        } else {
            self.end_output_preview(
                "superseded",
                "configuration was reloaded outside the confirmed preview",
                false,
            );
        }
    }

    fn end_output_preview(&mut self, state: &str, message: &str, restore: bool) {
        let Some(mut lease) = self.ipc.output_previews.active.take() else {
            return;
        };
        if let Some(token) = self.ipc.output_previews.timer.take() {
            self.handle.remove(token);
        }
        let mut message = message.to_owned();
        let mut state = state;
        if restore && lease.phase != Phase::Verifying {
            self.backend.output_overrides = lease.previous;
            if let Err(e) = self.apply_output_preview_map() {
                message.push_str(&format!("; rollback failed: {e}"));
                state = "failed";
            }
            let mut color_requests = Vec::new();
            for (node, device) in &mut self.backend.devices {
                for (crtc, surface) in &mut device.surfaces {
                    if let Some(previous) = lease.hdr_toggles.get(&surface.output.name()) {
                        surface.color.override_mode = *previous;
                        color_requests.push((*node, *crtc, surface.color.desired_state()));
                    }
                }
            }
            for (node, crtc, desired) in color_requests {
                self.request_color_state(node, crtc, desired, ColorChangeReason::Config);
            }
        } else if restore {
            state = "failed";
            message
                .push_str("; the file was saved but the backend did not reach the approved state");
        }
        if let Some(job) = lease.job.take() {
            self.ipc.complete::<OutputPreviewReply>(
                job,
                Err(ErrorBody::new(ErrorCode::IoError, &message)),
            );
        }
        self.ipc
            .output_previews
            .recent
            .push_front(OutputPreviewReply {
                lease: lease.id,
                state: state.into(),
                remaining_ms: 0,
                message,
            });
        self.ipc.output_previews.recent.truncate(32);
        self.ipc.touch(skarn_ipc::Topic::Outputs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> (Vec<OutputSettings>, BTreeMap<String, OutputConfig>) {
        let outputs = ["A", "B", "C"]
            .into_iter()
            .map(|name| OutputSettings {
                name: name.into(),
                modes: vec![Mode {
                    width: 100,
                    height: 100,
                    refresh_mhz: 59940,
                    preferred: true,
                }],
                ..OutputSettings::default()
            })
            .collect::<Vec<_>>();
        let configs = outputs
            .iter()
            .map(|o| (o.name.clone(), OutputConfig::default()))
            .collect();
        (outputs, configs)
    }

    #[test]
    fn preflight_checks_the_whole_graph_and_last_lit_output() {
        let (mut outputs, mut configs) = fixtures();
        assert!(
            check_layout(&outputs, &configs).is_ok(),
            "automatic placement shares edges"
        );
        configs.get_mut("B").unwrap().position = Some([0, 0]);
        assert!(check_layout(&outputs, &configs)
            .unwrap_err()
            .message
            .contains("overlap"));
        configs.get_mut("B").unwrap().position = Some([100, 100]);
        assert!(
            check_layout(&outputs, &configs)
                .unwrap_err()
                .message
                .contains("connected"),
            "corners do not join outputs"
        );
        configs.get_mut("B").unwrap().position = Some([100, 50]);
        assert!(
            check_layout(&outputs, &configs).is_ok(),
            "a concave arrangement is connected"
        );
        configs.get_mut("B").unwrap().enabled = false;
        configs.get_mut("C").unwrap().enabled = false;
        outputs[0].current = Some(skarn_ipc::model::Output {
            power: Power::Off,
            ..Default::default()
        });
        assert!(check_layout(&outputs, &configs)
            .unwrap_err()
            .message
            .contains("last lit"));
        configs.get_mut("B").unwrap().enabled = true;
        assert!(
            check_layout(&outputs, &configs).is_ok(),
            "enabling a new connector lights it"
        );
    }

    #[test]
    fn revision_ignores_focus_but_tracks_modes_policies_and_power() {
        let (mut outputs, _) = fixtures();
        outputs[0].current = Some(skarn_ipc::model::Output::default());
        let first = revision(&outputs);
        let o = outputs[0].current.as_mut().unwrap();
        o.focused = true;
        o.hdr.active = true;
        o.vrr.active = true;
        o.workspaces.push("2".into());
        assert_eq!(first, revision(&outputs));
        outputs[0].current.as_mut().unwrap().scale = 1.5;
        assert_ne!(first, revision(&outputs));
        outputs[0].current.as_mut().unwrap().scale = 0.0;
        outputs[0].modes[0].refresh_mhz = 60000;
        assert_ne!(
            first,
            revision(&outputs),
            "fractional refresh is not rounded"
        );
    }
}
