//! A normal Wayland settings window. No session or service is started by the CLI.

mod app;
mod startup;
mod rule_view;
mod rule_match;
mod choices;
mod controls;
mod pages;
mod file_dialog;
mod previews;
mod action_catalog;
mod hotkeys;
mod programs;
mod hotkey_view;
mod chord_capture;
mod hardware_client;
mod live;
mod monitor_canvas;
mod monitor_options;
mod output_editor;
mod process;
mod theme;
mod validate;
mod style;
mod view;
#[cfg(test)]
mod preview_pages;
mod watch;

use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Clone, Debug)]
pub struct Options {
    pub config: PathBuf,
    pub socket: Option<PathBuf>,
    pub offline: bool,
    pub validator: PathBuf,
}

fn config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".config")))
        .unwrap_or_else(|| PathBuf::from(".config"));
    base.join("skarn/config.toml")
}

fn main() -> ExitCode {
    startup::start();
    let mut options = Options {
        config: config_path(),
        socket: None,
        offline: false,
        validator: std::env::var_os("SKARN_EXE")
            .map(PathBuf::from)
            .unwrap_or_else(|| "skarn".into()),
    };
    let mut check = false;
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--config" | "--socket" | "--validator") => {
                let Some(value) = args.next() else {
                    eprintln!("{} needs a path", arg.to_string_lossy());
                    return ExitCode::FAILURE;
                };
                match arg.to_str() {
                    Some("--config") => options.config = value.into(),
                    Some("--socket") => options.socket = Some(value.into()),
                    _ => options.validator = value.into(),
                }
            }
            Some("--offline") => options.offline = true,
            Some("--check") => check = true,
            Some("--version") => {
                println!("skarn-settings {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            Some("--help" | "-h") => {
                println!("skarn-settings [--config PATH] [--socket PATH | --offline] [--validator SKARN]\n               [--check | --version | --help]");
                return ExitCode::SUCCESS;
            }
            _ => {
                eprintln!("unknown argument: {}", arg.to_string_lossy());
                return ExitCode::FAILURE;
            }
        }
    }
    if options.offline && options.socket.is_some() {
        eprintln!("--offline and --socket cannot be combined");
        return ExitCode::FAILURE;
    }
    let filter =
        std::env::var("SKARN_SETTINGS_LOG").unwrap_or_else(|_| "warn,skarn_settings=info".into());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
    if check {
        return match validate::run(&options.validator, &options.config) {
            Ok(report) => {
                eprintln!("{report}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    match app::run(options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("skarn-settings: {error}");
            ExitCode::from(2)
        }
    }
}
