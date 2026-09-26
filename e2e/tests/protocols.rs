//! The window-management protocols end to end (04 §4.7, "Protocols"): PR-1 and PR-3 are
//! S1.QS.6's, PR-2, PR-6, PR-7 and PR-9 S1.TEST.8's, PR-4 S1.WM.13's, PR-5 S1.WM.15's, PR-8
//! S1.WM.9's (contract A32). Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! The protocol clients are `e2e-probe`'s subcommands (`skarn_e2e::probes`): `wlr-toplevels`,
//! `ext-workspaces`, `lock`, `idle`, `export-frame`.
