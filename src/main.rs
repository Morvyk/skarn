//! Skarn: a KMS/DRM-only Wayland compositor with a custom Vulkan renderer, built on Smithay.
//!
//! Usage:
//!   skarn                      run the compositor (from a TTY)
//!   skarn --test-renderer [N]  render + read back a test frame on render node N (no KMS needed)
//!
//! Exit the compositor with Super+Shift+E.

mod backend;
mod color;
mod config;
mod cursor;
mod input;
mod render;
mod shell;
mod state;

use std::process::ExitCode;

fn init_logging() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,skarn=debug"));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
}

fn main() -> ExitCode {
    init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--test-renderer") => match render::selftest::run(args.get(1).map(String::as_str)) {
            Ok(()) => {
                eprintln!("renderer self test: PASS");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("renderer self test: FAIL: {err}");
                ExitCode::FAILURE
            }
        },
        Some("--help") | Some("-h") => {
            eprintln!("usage: skarn [--test-renderer [/dev/dri/renderD128]]");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("unknown argument: {other}");
            ExitCode::FAILURE
        }
        None => match backend::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                tracing::error!("skarn exited with error: {err}");
                ExitCode::FAILURE
            }
        },
    }
}
