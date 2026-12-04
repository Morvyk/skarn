//! The laptop lid.
//!
//! libinput tells of the lid's switch. Skarn does two things with it (`[lid]`):
//!
//! - While the lid is closed and another monitor is on, the laptop's own screen (an eDP, LVDS
//!   or DSI connector) is switched off the way `enabled = false` does it: what it showed moves
//!   to the other monitors, and nothing opens behind the closed lid. It comes back when the lid
//!   opens, and also when the last other monitor goes, so that the session is never left
//!   without a screen (`disable_internal`).
//! - An action of the user's when the lid closes, and one when it opens (`on_close`,
//!   `on_open`): anything a key binding can run.
//!
//! Putting the machine to sleep is not Skarn's: logind does that by itself (`HandleLidSwitch`
//! in `logind.conf`; as shipped it suspends unless another monitor is connected), and Skarn
//! locks before the machine sleeps (`[lock] lock_on_sleep`).
//!
//! The switch speaks only when it moves, and libinput tells of a lid that is closed already
//! only for the machines it knows to have a trustworthy switch. A session started behind a
//! closed lid (a docked laptop) therefore asks the kernel once ([`read_acpi`]), at its start
//! and when it gets the screen back from another virtual terminal. No action runs for what was
//! read there: only a lid that moves runs one.

use std::path::Path;

use serde::{de, Deserialize, Deserializer, Serialize};
use tracing::{debug, info, warn};

use crate::{
    config::{Action, OutputConfig},
    ipc::actions::{ActionContext, ActionStart},
    power::{OutputPower, PowerCause},
    state::Skarn,
};

/// Where the kernel says whether a lid is closed: one directory per lid, each with a `state`.
pub const ACPI_LIDS: &str = "/proc/acpi/button/lid";

/// `[lid]`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct LidConfig {
    /// Switch the laptop's own screen off while the lid is closed and another monitor is on.
    pub disable_internal: bool,
    /// Run when the lid closes.
    pub on_close: Option<Action>,
    /// Run when the lid opens.
    pub on_open: Option<Action>,
}

impl Default for LidConfig {
    fn default() -> Self {
        LidConfig {
            disable_internal: true,
            on_close: None,
            on_open: None,
        }
    }
}

/// The checks of the table's actions, as its `deserialize_with` (the error points at it): what
/// a key binding may not run, the lid may not either.
pub fn checked<'de, D: Deserializer<'de>>(deserializer: D) -> Result<LidConfig, D::Error> {
    let config = LidConfig::deserialize(deserializer)?;
    for (key, action) in [("on_close", &config.on_close), ("on_open", &config.on_open)] {
        let Some(action) = action else {
            continue;
        };
        if action.pointer_only() {
            return Err(de::Error::custom(format!(
                "[lid] {key}: `{}` needs a pointer button held; the lid cannot run it",
                action.name()
            )));
        }
        if !action.bindable() {
            return Err(de::Error::custom(format!(
                "[lid] {key}: `{}` is not an action a binding can run",
                action.name()
            )));
        }
    }
    Ok(config)
}

impl LidConfig {
    /// For `--check-config`.
    pub fn describe(&self) -> String {
        let name = |action: &Option<Action>| action.as_ref().map_or("(nothing)", |action| action.name());
        format!(
            "disable_internal={} on_close={} on_open={}",
            self.disable_internal,
            name(&self.on_close),
            name(&self.on_open)
        )
    }
}

/// What Skarn knows of the lid.
#[derive(Debug, Default)]
pub struct Lid {
    /// Whether it is closed. `None` until something said so: a machine without a lid never
    /// does, and is treated as one whose lid is open.
    pub closed: Option<bool>,
    /// [`Skarn::lid_refresh`] is to run once the outputs have settled.
    refresh_queued: bool,
}

/// Whether the connector `name` is a laptop's own screen: the ones a lid covers.
pub fn is_internal(name: &str) -> bool {
    ["eDP-", "LVDS-", "DSI-"].iter().any(|prefix| name.starts_with(prefix))
}

/// Whether a lid is closed, as the kernel says under `dir` ([`ACPI_LIDS`]): closed if any is,
/// open if every one that answers is, `None` on a machine without one.
pub fn read_acpi(dir: &Path) -> Option<bool> {
    let mut closed = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let Ok(state) = std::fs::read_to_string(entry.path().join("state")) else {
            continue;
        };
        if state.contains("closed") {
            return Some(true);
        }
        if state.contains("open") {
            closed = Some(false);
        }
    }
    closed
}

impl Skarn {
    /// Whether the output `name` exists (is on, as far as its configuration goes).
    fn lid_output_present(&self, name: &str) -> bool {
        self.backend
            .devices
            .values()
            .flat_map(|device| device.surfaces.values())
            .any(|surface| surface.output.name() == name)
    }

    /// Whether the closed lid keeps the output `name` off: it is the laptop's own screen, the
    /// lid is closed, and some other monitor is there to show the session.
    pub(crate) fn lid_hides(&self, name: &str) -> bool {
        self.lid.closed == Some(true)
            && self.config.lid.disable_internal
            && is_internal(name)
            && self
                .backend
                .devices
                .values()
                .flat_map(|device| device.surfaces.values())
                .any(|surface| !is_internal(&surface.output.name()))
    }

    /// [`Skarn::output_config`] as the backends are to apply it now: an output the closed lid
    /// keeps off ([`Skarn::lid_hides`]) is disabled. What the configuration itself says stays
    /// what `output_config` answers (the settings show that one).
    pub(crate) fn output_config_live(&self, name: &str) -> OutputConfig {
        let mut config = self.output_config(name);
        if config.enabled && self.lid_hides(name) {
            config.enabled = false;
        }
        config
    }

    /// The lid's switch moved (libinput).
    pub(crate) fn lid_switch(&mut self, closed: bool) {
        if self.lid.closed == Some(closed) {
            return;
        }
        self.lid.closed = Some(closed);
        info!("the lid {}", if closed { "closed" } else { "opened" });
        self.lid_refresh();
        if !closed {
            // Someone is at the machine: screens that idled off come back.
            self.set_all_outputs_power(OutputPower::On, PowerCause::Wake);
            self.idle_activity();
        }
        let action = if closed {
            self.config.lid.on_close.clone()
        } else {
            self.config.lid.on_open.clone()
        };
        if let Some(action) = action {
            let key = if closed { "on_close" } else { "on_open" };
            debug!(action = action.name(), "[lid] {key}");
            if let ActionStart::Done(Err(err)) = self.run_action(&action, &ActionContext::bind()) {
                warn!(action = action.name(), "[lid] {key}: {err}");
            }
        }
    }

    /// Takes the lid's state from the kernel ([`read_acpi`]), for what no event told: at the
    /// session's start and when it gets the screen back. Runs no action.
    pub(crate) fn lid_sync(&mut self, closed: Option<bool>) {
        let Some(closed) = closed else {
            return;
        };
        if self.lid.closed == Some(closed) {
            return;
        }
        info!("the lid is {}", if closed { "closed" } else { "open" });
        self.lid.closed = Some(closed);
        self.lid_refresh();
    }

    /// An output came or is going: once that is done, the laptop's own screen may have to go
    /// off (another monitor is there now) or come back (the last other one went).
    pub(crate) fn lid_outputs_changed(&mut self) {
        if self.lid.closed != Some(true) || !self.config.lid.disable_internal || self.lid.refresh_queued {
            return;
        }
        self.lid.refresh_queued = true;
        self.handle.insert_idle(|state| {
            state.lid.refresh_queued = false;
            state.lid_refresh();
        });
    }

    /// Whether the laptop's own screen `name` is not as the lid wants it: on while the lid
    /// keeps it off, or off, though its configuration enables it, while the lid does not.
    fn lid_stale(&self, name: &str) -> bool {
        let present = self.lid_output_present(name);
        if self.lid_hides(name) {
            present
        } else {
            !present && self.output_config(name).enabled
        }
    }

    /// Brings the laptop's own screens in line with the lid: off while it is closed and another
    /// monitor is on, on otherwise (if their configuration enables them). Does nothing when
    /// they are already so.
    pub(crate) fn lid_refresh(&mut self) {
        let mut changed = false;
        if let Some(headless) = &self.backend.headless {
            let names: Vec<String> = headless
                .connectors
                .iter()
                .map(|spec| spec.name.clone())
                .filter(|name| is_internal(name))
                .collect();
            for name in names {
                if !self.lid_stale(&name) {
                    continue;
                }
                self.lid_log(&name);
                if let Err(err) = self.apply_headless_output_config(&name) {
                    warn!(output = name, "lid: {err}");
                }
                changed = true;
            }
        } else {
            let mut nodes: Vec<_> = self.backend.devices.keys().copied().collect();
            nodes.sort_by_key(|node| node.dev_id());
            for node in nodes {
                for (connector, crtc) in self.connectors_in_order(node) {
                    let name = crate::backend::apply::output_name(&connector);
                    if !is_internal(&name) || !self.lid_stale(&name) {
                        continue;
                    }
                    self.lid_log(&name);
                    let _ = self.apply_connector_config(node, &connector, crtc);
                    changed = true;
                }
            }
        }
        if changed {
            self.outputs_reconfigured();
        }
    }

    fn lid_log(&self, name: &str) {
        if self.lid_hides(name) {
            info!(output = name, "the lid is closed and another monitor is on: the laptop's screen goes off");
        } else {
            info!(output = name, "the laptop's screen comes back");
        }
    }
}

#[cfg(test)]
mod tests;
