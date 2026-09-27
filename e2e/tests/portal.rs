//! The portal on a headless session (04 §4.7, "Portal", optional): PO-1, PO-2. Scenarios start
//! their session with `SessionBuilder::new().portal()`, which runs the portal on the session's
//! private bus.
//!
//! Scenarios are written with `skarn_e2e::scenario!` and begin with `gate()?` (contract A32).
