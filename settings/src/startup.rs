//! Optional one-shot first-frame tracing. The frame subscription is removed after its first
//! event, so measurement adds no recurring work to an idle settings window.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
    time::Instant,
};
static START: OnceLock<Instant> = OnceLock::new();
static PRESENTED: AtomicBool = AtomicBool::new(false);
pub fn start() {
    if std::env::var_os("SKARN_SETTINGS_TRACE_STARTUP").is_some_and(|v| !v.is_empty() && v != "0") {
        let _ = START.set(Instant::now());
    }
}
pub fn step(name: &str) {
    if let Some(start) = START.get() {
        tracing::info!(
            "startup: {name} at {:.1} ms",
            start.elapsed().as_secs_f64() * 1000.
        );
    }
}
pub fn awaiting_frame() -> bool {
    START.get().is_some() && !PRESENTED.load(Ordering::Relaxed)
}
pub fn first_frame(drawn: Instant) {
    if let Some(start) = START.get() {
        if !PRESENTED.swap(true, Ordering::Relaxed) {
            tracing::info!(
                "startup: first frame at {:.1} ms, drawn from {:.1} ms",
                start.elapsed().as_secs_f64() * 1000.,
                drawn.saturating_duration_since(*start).as_secs_f64() * 1000.
            );
        }
    }
}
