//! The IPC end to end (04 §4.7, "IPC"): IPC-1…IPC-8 are S1.TEST.8's (contract A32), IPC-9 is
//! S1.IPC.14's. Each owner appends its scenarios here.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32). A
//! scenario that needs the event stream calls `s.ipc().require_events()?` (it skips with
//! `SKIP: ipc` on a Skarn without one, A25).
