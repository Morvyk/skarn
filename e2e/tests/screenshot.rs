//! The native screenshot end to end (04 §4.7, "Screenshot"): SH-1 and SH-4 are S1.SHOT.10's,
//! SH-2, SH-3, SH-5, SH-6 and SH-8 S1.SHOT.7's, SH-7 S1.IPC.15's (contract A32). Each owner
//! appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! `Session::still(output)` takes a still through the bind the harness generates for each
//! output (`Super+Ctrl+Alt+Shift+<n>`, contract A32); stills land in the session's private
//! pictures directory.
