//! The command line, parsed by hand like Skarn's.
//!
//! Skarn starts the portal without arguments. `permissions` is for the user: it lists what
//! applications were allowed to keep (remembered screencasts, global shortcuts) and takes it
//! back. Everything else is for development: `--dev` runs it as an ordinary Wayland client,
//! `--allow-any-sender` lets tests on a private bus call it, and the `debug` tools drive the
//! capture engine and PipeWire without D-Bus in between.

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

/// The text of `--help`.
pub const USAGE: &str = "\
usage: xdg-desktop-portal-skarn [--dev] [--allow-any-sender]
       xdg-desktop-portal-skarn debug model
       xdg-desktop-portal-skarn debug capture SOURCE [--frames N] [--out FILE.ppm] [--cursor]
       xdg-desktop-portal-skarn debug stream SOURCE [--cursor hidden|embedded|metadata]
       xdg-desktop-portal-skarn permissions list [APP_ID]
       xdg-desktop-portal-skarn permissions revoke APP_ID
       xdg-desktop-portal-skarn --help | --version

The xdg-desktop-portal backend of the Skarn compositor (ScreenCast, Screenshot with
PickColor, GlobalShortcuts and FileChooser). Skarn starts it itself and hands it a privileged
Wayland connection in WAYLAND_SOCKET; started without one, it exits with status 1.

  --dev               without WAYLAND_SOCKET, connect through WAYLAND_DISPLAY as an ordinary,
                      unprivileged client (Skarn only shows it the portal protocol with
                      SKARN_ALLOW_UNPRIVILEGED_PORTAL=1)
  --allow-any-sender  accept calls from any D-Bus peer, not only from xdg-desktop-portal
                      (tests on a private bus)

Debug tools, without D-Bus (they connect through WAYLAND_SOCKET or WAYLAND_DISPLAY):
  model               print the outputs and windows the portal sees
  capture             capture N frames (default 1) into shm buffers and write the last one
                      to FILE.ppm; --cursor paints the pointer into them
  stream              publish a PipeWire stream, print its node id and run until Ctrl-C;
                      --cursor metadata sends the pointer beside the frames
  SOURCE is one of --output NAME, --all-outputs and --window ID, where ID is a window's
  identifier (see debug model) or an app id only one window has; --workspace is an
  older name of --all-outputs.

What applications may do without asking again (on the session bus; Skarn is not needed):
  permissions list    the screencasts xdg-desktop-portal remembers for this portal (the
                      permission store's screencast table; not those remembered only while an
                      application runs) and the global shortcuts, of every application or of
                      APP_ID; what a screencast shares is named without window titles or
                      monitor serials
  permissions revoke  forget both for APP_ID (\"\" for applications without one): its next
                      screencast asks with the picker, its next shortcuts with the dialog

Environment:
  SKARN_PORTAL_LOG         log filter in RUST_LOG syntax (default
                           info,xdg_desktop_portal_skarn=debug); RUST_LOG is not read
  SKARN_PORTAL_LOG_STDERR  1: log to stderr even when it is not a terminal
  SKARN_PORTAL_MAX_FPS     N: offer streams at most N frames a second (default: the source's
                           refresh, at most 240)
  SKARN_PORTAL_FORCE_SHM   1: never offer dma-bufs; streams go through shm memfds
  SKARN_PORTAL_NO_METADATA 1: never offer the Metadata cursor mode (the pointer beside the
                           frames rather than in them)
  SKARN_PORTAL_TEST_FAIL_IMPORT
                           1: fail every dma-buf import (tests of the fallback to shm)
  SKARN_PORTAL_AUTOPICK    CONNECTOR or first: ScreenCast shares that output without showing
                           the picker (development builds only; release builds ignore it)
  SKARN_PORTAL_NO_ROUTING_INSTALL
                           1: never write skarn.portal and skarn-portals.conf, which
                           xdg-desktop-portal needs to route to the portal, into
                           $XDG_DATA_HOME/xdg-desktop-portal (by default the portal keeps
                           its own copies there unless a system-wide installation provides
                           both; --dev never writes them)
  SKARN_PORTAL_NO_XDP_RESTART
                           1: never restart an xdg-desktop-portal or -gtk started for
                           another session, before the portal claimed its name, or before
                           the routing files changed
  SKARN_FILE_CHOOSER       /ABSOLUTE/PATH: the file chooser to run (default: skarn-file-chooser
                           next to the portal, else in the helper directory; never from PATH)

Exit status: 0 Skarn closed the connection, a signal, or the bus name was lost; 1 a fatal
error; 2 no session bus; 3 the bus name belongs to another running instance. The permissions
tools exit 1 when they could not read or change everything.
";

/// What the command line asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Print [`USAGE`].
    Help,
    /// Print the version.
    Version,
    /// Serve the portal interfaces: the normal run, as Skarn starts it.
    Serve(ServeOptions),
    /// Run a debug tool and exit.
    Debug(DebugTool),
    /// List or revoke what applications were allowed, and exit; no Wayland connection.
    Permissions(PermissionsTool),
}

impl Command {
    /// Whether the connection must be the one Skarn hands down in `WAYLAND_SOCKET`. `--dev` and
    /// the debug tools fall back to `WAYLAND_DISPLAY` without it.
    pub fn needs_skarn(&self) -> bool {
        matches!(self, Command::Serve(ServeOptions { dev: false, .. }))
    }
}

/// A permissions tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionsTool {
    /// `permissions list [APP_ID]`: what every application, or `app_id`, may do without asking.
    List { app_id: Option<String> },
    /// `permissions revoke APP_ID`: forget it all for `app_id` ("" for host applications).
    Revoke { app_id: String },
}

/// Options of the normal run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServeOptions {
    /// `--dev`: without `WAYLAND_SOCKET`, connect through `WAYLAND_DISPLAY` (unprivileged).
    pub dev: bool,
    /// `--allow-any-sender`: skip the check that calls come from the owner of
    /// `org.freedesktop.portal.Desktop`, for tests on a private bus where there is none.
    pub allow_any_sender: bool,
}

/// A debug tool. From a terminal or a bind these are ordinary clients like `--dev`: outputs and
/// windows need `[capture] clients = "unsandboxed"`, output identities and `--all-outputs` need
/// `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DebugTool {
    /// `debug model`: print the outputs (identity, logical geometry, refresh) and the windows.
    Model,
    /// `debug capture`: capture `frames` frames of `source` into shm buffers and write the last
    /// one to `out`, with the pointer painted in if `cursor`.
    Capture {
        source: Source,
        frames: u32,
        out: Option<PathBuf>,
        cursor: bool,
    },
    /// `debug stream`: publish `source` as a PipeWire stream until interrupted.
    Stream { source: Source, cursor: CursorMode },
}

impl DebugTool {
    /// The tool's name on the command line.
    pub fn name(&self) -> &'static str {
        match self {
            DebugTool::Model => "model",
            DebugTool::Capture { .. } => "capture",
            DebugTool::Stream { .. } => "stream",
        }
    }
}

/// What a debug tool captures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    /// `--output NAME`: an output by its `wl_output` name (the connector, `DP-1`).
    Output(String),
    /// `--all-outputs`: all outputs together, as the "All monitors" stream. `--workspace`, its
    /// name before "workspace" came to mean a virtual desktop, is kept as an alias.
    AllOutputs,
    /// `--window ID`: a window by its toplevel identifier, or by an app id only one window has.
    Window(String),
}

/// How a debug stream shows the pointer: the ScreenCast cursor modes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorMode {
    /// Not at all (ScreenCast's default).
    #[default]
    Hidden,
    /// Painted into the frames.
    Embedded,
    /// Sent as stream metadata beside the frames.
    Metadata,
}

/// The error for a debug tool without exactly one source.
const ONE_SOURCE: &str = "give exactly one of --output NAME, --all-outputs and --window ID";

/// Parses the arguments after the program name.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let mut options = ServeOptions::default();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(Command::Help),
            Some("--version" | "-V") => return Ok(Command::Version),
            Some("--dev") => options.dev = true,
            Some("--allow-any-sender") => options.allow_any_sender = true,
            // `--dev` may come first; the debug tools connect that way anyway.
            Some("debug") if options.allow_any_sender => {
                return Err("--allow-any-sender does not apply to the debug tools".into());
            }
            Some("debug") => return parse_debug(args),
            // They connect to nothing but the session bus.
            Some("permissions") if options != ServeOptions::default() => {
                return Err("--dev and --allow-any-sender do not apply to the permissions tools".into());
            }
            Some("permissions") => return parse_permissions(args),
            _ => return Err(unknown(&arg)),
        }
    }
    Ok(Command::Serve(options))
}

/// Parses `debug TOOL [OPTION…]`, after `debug`.
fn parse_debug(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let Some(tool) = args.next() else {
        return Err("debug needs a tool: model, capture or stream".into());
    };
    let tool = match tool.to_str() {
        Some("--help" | "-h") => return Ok(Command::Help),
        Some("model") => {
            if let Some(arg) = args.next() {
                return match arg.to_str() {
                    Some("--help" | "-h") => Ok(Command::Help),
                    _ => Err(unknown(&arg)),
                };
            }
            DebugTool::Model
        }
        Some("capture") => {
            let mut source = None;
            let mut frames = 1;
            let mut out = None;
            let mut cursor = false;
            while let Some(arg) = args.next() {
                if let Some(new) = source_option(&arg, &mut args)? {
                    if source.replace(new).is_some() {
                        return Err(ONE_SOURCE.into());
                    }
                    continue;
                }
                match arg.to_str() {
                    Some("--help" | "-h") => return Ok(Command::Help),
                    Some("--frames") => {
                        let value = string_value(&mut args, "--frames")?;
                        frames = value
                            .parse()
                            .ok()
                            .filter(|&frames: &u32| frames > 0)
                            .ok_or_else(|| format!("--frames {value}: not a positive number"))?;
                    }
                    Some("--out") => out = Some(PathBuf::from(value(&mut args, "--out")?)),
                    Some("--cursor") => cursor = true,
                    _ => return Err(unknown(&arg)),
                }
            }
            DebugTool::Capture {
                source: source.ok_or(ONE_SOURCE)?,
                frames,
                out,
                cursor,
            }
        }
        Some("stream") => {
            let mut source = None;
            let mut cursor = CursorMode::default();
            while let Some(arg) = args.next() {
                if let Some(new) = source_option(&arg, &mut args)? {
                    if source.replace(new).is_some() {
                        return Err(ONE_SOURCE.into());
                    }
                    continue;
                }
                match arg.to_str() {
                    Some("--help" | "-h") => return Ok(Command::Help),
                    Some("--cursor") => {
                        cursor = match string_value(&mut args, "--cursor")?.as_str() {
                            "hidden" => CursorMode::Hidden,
                            "embedded" => CursorMode::Embedded,
                            "metadata" => CursorMode::Metadata,
                            other => {
                                return Err(format!("--cursor {other}: expected hidden, embedded or metadata"));
                            }
                        };
                    }
                    _ => return Err(unknown(&arg)),
                }
            }
            DebugTool::Stream {
                source: source.ok_or(ONE_SOURCE)?,
                cursor,
            }
        }
        _ => {
            return Err(format!(
                "unknown debug tool {} (model, capture or stream)",
                tool.to_string_lossy()
            ));
        }
    };
    Ok(Command::Debug(tool))
}

/// Parses `permissions TOOL [APP_ID]`, after `permissions`. An app id is any UTF-8 string, the
/// empty one included (host applications have none); one that starts with `-` would be taken
/// for an option, and no application id does.
fn parse_permissions(mut args: impl Iterator<Item = OsString>) -> Result<Command, String> {
    let Some(tool) = args.next() else {
        return Err("permissions needs a tool: list or revoke".into());
    };
    let mut app_id = None;
    for arg in args {
        match arg.to_str() {
            Some("--help" | "-h") => return Ok(Command::Help),
            Some(option) if option.starts_with('-') => return Err(unknown(&arg)),
            Some(_) if app_id.is_some() => return Err(unknown(&arg)),
            Some(id) => app_id = Some(id.to_owned()),
            None => return Err(format!("{}: not UTF-8", arg.to_string_lossy())),
        }
    }
    let tool = match tool.to_str() {
        Some("--help" | "-h") => return Ok(Command::Help),
        Some("list") => PermissionsTool::List { app_id },
        Some("revoke") => PermissionsTool::Revoke {
            app_id: app_id.ok_or("permissions revoke needs the APP_ID of the application")?,
        },
        _ => {
            return Err(format!(
                "unknown permissions tool {} (list or revoke)",
                tool.to_string_lossy()
            ));
        }
    };
    Ok(Command::Permissions(tool))
}

/// The source `arg` names, reading its value from `args`; `None` if `arg` is no source option.
fn source_option(arg: &OsStr, args: &mut impl Iterator<Item = OsString>) -> Result<Option<Source>, String> {
    Ok(Some(match arg.to_str() {
        Some("--output") => Source::Output(string_value(args, "--output")?),
        Some("--all-outputs" | "--workspace") => Source::AllOutputs,
        Some("--window") => Source::Window(string_value(args, "--window")?),
        _ => return Ok(None),
    }))
}

/// The value following `flag`.
fn value(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<OsString, String> {
    args.next().ok_or_else(|| format!("{flag} needs a value"))
}

/// The value following `flag`, which must be UTF-8 (output names and app ids are strings on
/// the wire).
fn string_value(args: &mut impl Iterator<Item = OsString>, flag: &str) -> Result<String, String> {
    value(args, flag)?
        .into_string()
        .map_err(|value| format!("{flag} {}: not UTF-8", value.to_string_lossy()))
}

fn unknown(arg: &OsStr) -> String {
    format!("unknown argument {}", arg.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn no_arguments_serve_as_skarn_starts_the_portal() {
        let command = parse_str(&[]).unwrap();
        assert_eq!(command, Command::Serve(ServeOptions::default()));
        assert!(command.needs_skarn());
    }

    #[test]
    fn serve_flags() {
        let command = parse_str(&["--dev"]).unwrap();
        assert_eq!(
            command,
            Command::Serve(ServeOptions {
                dev: true,
                allow_any_sender: false
            })
        );
        assert!(!command.needs_skarn(), "--dev may fall back to WAYLAND_DISPLAY");
        let command = parse_str(&["--allow-any-sender"]).unwrap();
        assert_eq!(
            command,
            Command::Serve(ServeOptions {
                dev: false,
                allow_any_sender: true
            })
        );
        assert!(command.needs_skarn());
        assert_eq!(
            parse_str(&["--allow-any-sender", "--dev"]).unwrap(),
            Command::Serve(ServeOptions {
                dev: true,
                allow_any_sender: true
            })
        );
    }

    #[test]
    fn help_and_version_win_wherever_they_stand() {
        for args in [
            &["--help"][..],
            &["-h"],
            &["--dev", "--help"],
            &["debug", "--help"],
            &["debug", "model", "--help"],
            &["debug", "capture", "--output", "DP-1", "-h"],
            &["debug", "stream", "--help"],
        ] {
            assert_eq!(parse_str(args), Ok(Command::Help), "{args:?}");
        }
        assert_eq!(parse_str(&["--version"]), Ok(Command::Version));
        assert_eq!(parse_str(&["-V"]), Ok(Command::Version));
    }

    #[test]
    fn unknown_arguments_are_errors() {
        for args in [
            &["--frobnicate"][..],
            &["serve"],
            &["--dev", "x"],
            &["debug"],
            &["debug", "screenshot"],
            &["debug", "model", "--output", "DP-1"],
            &["debug", "capture", "--all-outputs", "--bogus"],
            &["debug", "stream", "--all-outputs", "--frames", "3"],
        ] {
            assert!(parse_str(args).is_err(), "{args:?}");
        }
        let err = parse_str(&["--frobnicate"]).unwrap_err();
        assert!(err.contains("--frobnicate"), "{err}");
    }

    #[test]
    fn debug_tools() {
        let command = parse_str(&["debug", "model"]).unwrap();
        assert_eq!(command, Command::Debug(DebugTool::Model));
        assert!(
            !command.needs_skarn(),
            "the debug tools may connect through WAYLAND_DISPLAY"
        );
        assert_eq!(
            parse_str(&["--dev", "debug", "model"]),
            Ok(Command::Debug(DebugTool::Model))
        );

        assert_eq!(
            parse_str(&[
                "debug", "capture", "--output", "DP-1", "--frames", "5", "--out", "f.ppm"
            ]),
            Ok(Command::Debug(DebugTool::Capture {
                source: Source::Output("DP-1".into()),
                frames: 5,
                out: Some(PathBuf::from("f.ppm")),
                cursor: false,
            }))
        );
        assert_eq!(
            parse_str(&["debug", "capture", "--cursor", "--window", "org.gnome.Nautilus"]),
            Ok(Command::Debug(DebugTool::Capture {
                source: Source::Window("org.gnome.Nautilus".into()),
                frames: 1,
                out: None,
                cursor: true,
            }))
        );

        assert_eq!(
            parse_str(&["debug", "stream", "--all-outputs"]),
            Ok(Command::Debug(DebugTool::Stream {
                source: Source::AllOutputs,
                cursor: CursorMode::Hidden,
            }))
        );
        assert_eq!(
            parse_str(&["debug", "stream", "--workspace"]),
            parse_str(&["debug", "stream", "--all-outputs"]),
            "the old name is an alias"
        );
        for (name, mode) in [
            ("hidden", CursorMode::Hidden),
            ("embedded", CursorMode::Embedded),
            ("metadata", CursorMode::Metadata),
        ] {
            assert_eq!(
                parse_str(&["debug", "stream", "--cursor", name, "--output", "HDMI-A-1"]),
                Ok(Command::Debug(DebugTool::Stream {
                    source: Source::Output("HDMI-A-1".into()),
                    cursor: mode,
                }))
            );
        }
    }

    #[test]
    fn debug_tools_need_exactly_one_source() {
        for args in [
            &["debug", "capture"][..],
            &["debug", "capture", "--frames", "2"],
            &["debug", "capture", "--all-outputs", "--output", "DP-1"],
            &["debug", "stream"],
            &["debug", "stream", "--window", "a", "--window", "b"],
        ] {
            assert_eq!(parse_str(args), Err(ONE_SOURCE.to_string()), "{args:?}");
        }
    }

    #[test]
    fn bad_values() {
        for args in [
            &["debug", "capture", "--output"][..],
            &["debug", "capture", "--all-outputs", "--frames"],
            &["debug", "capture", "--all-outputs", "--frames", "0"],
            &["debug", "capture", "--all-outputs", "--frames", "-1"],
            &["debug", "capture", "--all-outputs", "--frames", "many"],
            &["debug", "capture", "--all-outputs", "--out"],
            &["debug", "stream", "--all-outputs", "--cursor"],
            &["debug", "stream", "--all-outputs", "--cursor", "visible"],
            &["debug", "stream", "--window"],
        ] {
            assert!(parse_str(args).is_err(), "{args:?}");
        }
        let err = parse_str(&["debug", "capture", "--all-outputs", "--frames", "0"]).unwrap_err();
        assert!(err.contains("--frames 0"), "{err}");
    }

    #[test]
    fn allow_any_sender_does_not_apply_to_debug_tools() {
        let err = parse_str(&["--allow-any-sender", "debug", "model"]).unwrap_err();
        assert!(err.contains("--allow-any-sender"), "{err}");
    }

    #[test]
    fn paths_may_be_any_bytes_but_names_must_be_utf8() {
        use std::os::unix::ffi::OsStringExt;

        let path = OsString::from_vec(b"/tmp/\xff.ppm".to_vec());
        let args = ["debug", "capture", "--all-outputs", "--out"]
            .map(OsString::from)
            .into_iter();
        let command = parse(args.chain([path.clone()])).unwrap();
        assert_eq!(
            command,
            Command::Debug(DebugTool::Capture {
                source: Source::AllOutputs,
                frames: 1,
                out: Some(PathBuf::from(path.clone())),
                cursor: false,
            })
        );

        let args = ["debug", "capture", "--output"].map(OsString::from).into_iter();
        let err = parse(args.chain([OsString::from_vec(b"DP-\xff".to_vec())])).unwrap_err();
        assert!(err.contains("not UTF-8"), "{err}");
    }

    #[test]
    fn permissions_tools() {
        let command = parse_str(&["permissions", "list"]).unwrap();
        assert_eq!(command, Command::Permissions(PermissionsTool::List { app_id: None }));
        assert!(!command.needs_skarn());
        assert_eq!(
            parse_str(&["permissions", "list", "org.mozilla.firefox"]),
            Ok(Command::Permissions(PermissionsTool::List {
                app_id: Some("org.mozilla.firefox".into())
            }))
        );
        assert_eq!(
            parse_str(&["permissions", "revoke", "com.obsproject.Studio"]),
            Ok(Command::Permissions(PermissionsTool::Revoke {
                app_id: "com.obsproject.Studio".into()
            }))
        );
        // Host applications have no app id.
        assert_eq!(
            parse_str(&["permissions", "revoke", ""]),
            Ok(Command::Permissions(PermissionsTool::Revoke { app_id: String::new() }))
        );
        assert_eq!(parse_str(&["permissions", "revoke", "--help"]), Ok(Command::Help));
        assert_eq!(parse_str(&["permissions", "-h"]), Ok(Command::Help));

        for args in [
            &["permissions"][..],
            &["permissions", "grant", "org.example.App"],
            &["permissions", "revoke"],
            &["permissions", "revoke", "a", "b"],
            &["permissions", "list", "--all"],
            &["--dev", "permissions", "list"],
            &["--allow-any-sender", "permissions", "list"],
        ] {
            assert!(parse_str(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn debug_tool_names() {
        assert_eq!(DebugTool::Model.name(), "model");
        let source = Source::AllOutputs;
        let capture = DebugTool::Capture {
            source: source.clone(),
            frames: 1,
            out: None,
            cursor: false,
        };
        assert_eq!(capture.name(), "capture");
        let stream = DebugTool::Stream {
            source,
            cursor: CursorMode::default(),
        };
        assert_eq!(stream.name(), "stream");
    }
}
