//! Workspaces end to end (04 §4.7, "Workspaces"): WS-1…WS-3 are S1.TEST.8's, WS-4 and WS-5
//! S1.QS.6's, WS-6…WS-8 S1.WM.19's (contract A32). Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
//! Keys go through the test socket (`s.ctl().tap("Super+2")`), which is physical input
//! (contract A9).
