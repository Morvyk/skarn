//! Where the panel's intents become effects, and the UI's once-per-turn look at the panel core
//! (03 §5, contract A2).
//!
//! The panel core (CORE.2) creates this file with an empty [`Skarn::panel_ui_refresh`]; the
//! component framework (CMP.1) fills it with `panel_apply` and the refresh of the components.

use crate::state::Skarn;

impl Skarn {
    /// The UI's turn: called by [`Skarn::panel_refresh`] at most once per main-loop turn, when
    /// the helper's replicas changed or a transient event arrived; it takes them with
    /// [`Skarn::panel_take_changes`] and schedules the repaints they need. Empty until the
    /// components exist (CMP.1).
    pub fn panel_ui_refresh(&mut self) {}
}
