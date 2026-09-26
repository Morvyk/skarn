//! The Quickshell port end to end (04 §4.7, "The port"): QS-1…QS-15 and QS-19 are S1.QS.6's,
//! QS-16 and QS-17 S1.QS.7's, QS-18 S1.QS.8's (contract A32). Each owner appends its scenarios
//! here.
//!
//! Scenarios are written with `skarn_e2e::scenario!`, begin with `gate()?` (contract A32) and
//! start their session with `SessionBuilder::new().quickshell()`, which copies the port from
//! `$SKARN_E2E_QS_CONFIG` (`make e2e`: the port's `main`, contract A30) and skips without `qs`
//! (`SKARN_E2E_STRICT=1` fails instead). The copy's lock screen accepts
//! `skarn_e2e::quickshell::TEST_PASSWORD`.
