//! Output power (DPMS).
//!
//! For now only the query the rest of Skarn reads, answering as a session that never powers an
//! output off does: the IPC's `Output.power`. It exists before output power itself so that its
//! readers do not wait for it; S1.WM.14 replaces its body and adds switching outputs off and on,
//! wlr-output-power-management and waking on input.

// Read by the IPC, which comes after this; output power fills it in (WM.14).
#![allow(dead_code)]

use smithay::output::Output;

use crate::state::Skarn;

/// Whether an output is lit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputPower {
    /// Lit: the output shows the session.
    #[default]
    On,
    /// Switched off (its CRTC disabled).
    Off,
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
}

impl Skarn {
    /// Whether `output` is lit. Placeholder until WM.14: always on.
    pub fn output_power(&self, _output: &Output) -> OutputPower {
        OutputPower::On
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outputs_are_on_unless_switched_off() {
        assert_eq!(OutputPower::default(), OutputPower::On);
    }
}
