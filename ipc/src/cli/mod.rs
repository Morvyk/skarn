//! `skarn msg` (02 §17, feature `cli`): talk to a running Skarn from a shell.
//!
//! `skarn` calls [`main`] for `skarn msg …` before it sets up logging: a CLI prints its own
//! errors. Everything the command does with the outside world goes through a [`Context`], so the
//! tests drive it with buffers, a fake environment and a fake server.
//!
//! Exit codes: 0 success; 1 Skarn answered with an error (code and message on stderr); 2 usage
//! error; 3 cannot connect (no socket, refused, admission refused, no `hello` reply in time); 4
//! protocol error (a malformed reply, `unsupported-version`, the connection closed or timed out
//! before the reply). SIGINT during `event-stream`, `watch` or `bind` keeps its default action,
//! which ends the process as the shell's status 130.

mod human;
mod parse;
mod watch;

use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::process::ExitCode;
use std::time::Duration;

use serde_json::Value;

pub use parse::{Command, Options, WatchQuery};

use crate::client::{Client, ClientError};
use crate::error::ErrorCode;
use crate::event::Event;
use crate::request::{BindReply, Request};
use crate::wire::ClientMessage;

/// Success.
pub const EXIT_OK: u8 = 0;
/// Skarn answered with an error.
pub const EXIT_ERROR: u8 = 1;
/// The command line is wrong.
pub const EXIT_USAGE: u8 = 2;
/// No connection: no socket, nothing listening, or admission refused.
pub const EXIT_CONNECT: u8 = 3;
/// Skarn's answer was not the protocol.
pub const EXIT_PROTOCOL: u8 = 4;

/// How long a request waits for its reply unless `--timeout` says otherwise; replies that wait for
/// a person or a job, and the streams, have none (02 §17.2, contract A35).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(5000);

/// The name `skarn msg` gives in `hello`.
const CLIENT_NAME: &str = "skarn-msg";

const USAGE: &str = "\
usage: skarn msg [--socket PATH] [--json | -j] [--pretty] [--timeout MS] <command> [args…]

options:
  --socket PATH  the socket (default: SKARN_SOCKET, else $XDG_RUNTIME_DIR/skarn/$WAYLAND_DISPLAY.sock)
  --json, -j     print the reply's `ok` object as JSON (one line); streams print JSON lines
  --pretty       indent the JSON
  --timeout MS   give up after MS milliseconds (default 5000; 0 waits forever; no default for
                 event-stream, watch, bind, and replies that wait for a person or a job:
                 screenshot, pick-color, pick-window, and actions carrying screenshot,
                 send-keys, type or kill-window)

queries:
  version, permissions, windows (clients), window [ID], window-at X Y,
  icon ID [--size N] [--scale S], workspaces [--output NAME], workspace [ID],
  outputs (monitors), output [NAME], focus, layers [--output NAME], keyboard, devices,
  cursor, binds, config [KEY], captures, session, sync

actions:
  ACTION [ARG] [field=value…]           every action is a command: focus-workspace 3
  action ACTION [ARG] [field=value…]    the same; or action '{\"focus-window\":{\"app_id\":\"firefox\"}}'
  batch 'ACTION; ACTION; …' | batch -   several actions in one dispatch (stdin: one per line)
  type TEXT, key CHORD [--press|--release] [--binds], click [BUTTON], move X Y,
  move-by DX DY, scroll DY [DX]

clipboard (the `clipboard` class; the history needs the panel):
  clipboard-history (clips) [--limit N] [--offset N] [--kind KIND] [TEXT…]
  clipboard-entry ID [--mime TYPE] [-o -]   the content: text, or any form to stdout with -o -
  clipboard-copy ID, clipboard-delete ID, clipboard-clear, clipboard-set TEXT|-

capture:
  screenshot [TARGET] [--edit] [--cursor] [-o FILE|-] [--save] [--clipboard] [--notify]
             [--decorations] [--hide-caller]
      TARGET: interactive (default), focused-output, focused-window, all-outputs,
              output NAME, window ID, region X,Y WxH
  pick-window, pick-color

streams:
  event-stream [TOPIC…] [--no-snapshot]  events as they happen
  watch QUERY [ARGS]                     a query's JSON, again whenever it changes
  bind CHORD [--release|--both]          one line per press of a chord

raw:
  request JSON   send {\"method\": …, \"params\": …}; prints the reply's `ok` object

exit status: 0 ok, 1 error reply, 2 usage, 3 cannot connect, 4 protocol error";

/// What the command talks to: stdio, the environment, and the file descriptor `screenshot -o -`
/// sends.
pub struct Context<'a> {
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
    /// Read by `batch -`.
    pub stdin: &'a mut dyn BufRead,
    /// The environment (`|name| std::env::var_os(name)` in the real CLI), for socket discovery.
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// Sent as the image's destination by `screenshot -o -`: the process's stdout.
    pub stdout_fd: BorrowedFd<'a>,
    /// `screenshot -o -` refuses to send a PNG to a terminal.
    pub stdout_is_terminal: bool,
}

/// `skarn msg ARGS` (the arguments after `msg`) with the process's stdio and environment.
pub fn main(args: &[String]) -> ExitCode {
    let stdout = io::stdout();
    let stdout_fd = stdout.as_fd();
    let stdout_is_terminal = rustix::termios::isatty(stdout_fd);
    let mut out = stdout.lock();
    let mut err = io::stderr().lock();
    let mut input = io::stdin().lock();
    let env = |name: &str| std::env::var_os(name);
    let mut context = Context {
        stdout: &mut out,
        stderr: &mut err,
        stdin: &mut input,
        env: &env,
        stdout_fd,
        stdout_is_terminal,
    };
    ExitCode::from(run(args, &mut context))
}

/// Runs a `skarn msg` command line; returns the exit code.
pub fn run(args: &[String], ctx: &mut Context<'_>) -> u8 {
    let (options, rest) = match parse::options(args) {
        Ok(parsed) => parsed,
        Err(message) => return usage_error(ctx, &message),
    };
    let command = match parse::command(rest, ctx.stdin) {
        Ok(command) => command,
        Err(message) => return usage_error(ctx, &message),
    };
    let timeout = timeout(&options, &command);
    match command {
        Command::Help => {
            let _ = writeln!(ctx.stdout, "{USAGE}");
            EXIT_OK
        }
        Command::Schema => usage_error(
            ctx,
            "this skarn has no JSON schema: the `schema` feature of skarn-ipc is not built",
        ),
        Command::Call { request, fd } => {
            if fd && ctx.stdout_is_terminal {
                return usage_error(
                    ctx,
                    "-o - writes the content to stdout, which is a terminal; redirect it (or, for a screenshot, give -o FILE)",
                );
            }
            let mut client = match connect(ctx, &options, timeout) {
                Ok(client) => client,
                Err(code) => return code,
            };
            let reply = client.request(&request, fd.then_some(ctx.stdout_fd));
            match reply {
                Ok(ok) => print_reply(ctx, &options, &request, fd, ok),
                Err(err) => failure(ctx, &err, false),
            }
        }
        Command::Raw(object) => {
            let mut client = match connect(ctx, &options, timeout) {
                Ok(client) => client,
                Err(code) => return code,
            };
            match client.request_raw(object) {
                Ok(ok) => print_json(ctx, &options, &ok),
                Err(err) => failure(ctx, &err, false),
            }
        }
        Command::EventStream { topics, snapshot } => {
            let client = match connect(ctx, &options, timeout) {
                Ok(client) => client,
                Err(code) => return code,
            };
            let mut stream = match client.subscribe(topics, snapshot) {
                Ok(stream) => stream,
                Err(err) => return failure(ctx, &err, false),
            };
            while let Some(event) = stream.next_value() {
                let event = match event {
                    Ok(event) => event,
                    Err(err) => return failure(ctx, &err, false),
                };
                let status = if options.json {
                    print_json(ctx, &options, &event)
                } else {
                    match serde_json::from_value::<Event>(event) {
                        Ok(event) => match human::event_line(&event) {
                            Some(line) => print_line(ctx, &line),
                            None => EXIT_OK,
                        },
                        Err(err) => return protocol_error(ctx, &format!("malformed event: {err}")),
                    }
                };
                if status != EXIT_OK {
                    return status;
                }
            }
            EXIT_OK
        }
        Command::Watch(query) => {
            let client = match connect(ctx, &options, timeout) {
                Ok(client) => client,
                Err(code) => return code,
            };
            let mut stream = match client.subscribe(Some(query.topics()), true) {
                Ok(stream) => stream,
                Err(err) => return failure(ctx, &err, false),
            };
            let mut watcher = watch::Watcher::new(query);
            for event in stream.by_ref() {
                let event = match event {
                    Ok(event) => event,
                    Err(err) => return failure(ctx, &err, false),
                };
                if let Some(projection) = watcher.apply(&event) {
                    let status = print_json(ctx, &options, &projection);
                    if status != EXIT_OK {
                        return status;
                    }
                }
            }
            EXIT_OK
        }
        Command::Bind(params) => {
            let mut client = match connect(ctx, &options, timeout) {
                Ok(client) => client,
                Err(code) => return code,
            };
            let bind = match client.call(&params) {
                Ok(BindReply { bind }) => bind,
                Err(err) => return failure(ctx, &err, false),
            };
            let _ = writeln!(
                ctx.stderr,
                "Listening for {} (bind {}); Ctrl+C ends",
                bind.chord, bind.id
            );
            let mut stream = client.events();
            while let Some(value) = stream.next_value() {
                let value = match value {
                    Ok(value) => value,
                    Err(err) => return failure(ctx, &err, false),
                };
                let event = match serde_json::from_value::<Event>(value.clone()) {
                    Ok(event) => event,
                    Err(err) => return protocol_error(ctx, &format!("malformed event: {err}")),
                };
                match &event {
                    Event::BindTriggered { id, state } if *id == bind.id => {
                        let status = if options.json {
                            print_json(ctx, &options, &value)
                        } else {
                            print_line(ctx, &format!("{} {state}", bind.chord))
                        };
                        if status != EXIT_OK {
                            return status;
                        }
                    }
                    Event::BindRevoked { id, reason } if *id == bind.id => {
                        let _ = writeln!(ctx.stderr, "Error: the bind was taken away ({reason})");
                        return EXIT_ERROR;
                    }
                    _ => {}
                }
            }
            EXIT_OK
        }
    }
}

/// The timeout a command's requests get.
fn timeout(options: &Options, command: &Command) -> Option<Duration> {
    if let Some(given) = options.timeout {
        return given;
    }
    let waits = match command {
        Command::Call { request, .. } => waits_for_user(request),
        // What Skarn will make of it decides; one it cannot read gets an answer at once.
        Command::Raw(object) => ClientMessage::from_object(object.clone())
            .map(|message| waits_for_user(&message.request))
            .unwrap_or(false),
        Command::EventStream { .. } | Command::Watch(_) | Command::Bind(_) => true,
        Command::Help | Command::Schema => false,
    };
    (!waits).then_some(DEFAULT_TIMEOUT)
}

/// The request's reply comes after a person or a job acted (contract A35): the screenshot tool,
/// the pickers, typed text and an X11 kill, alone or in a batch.
pub fn waits_for_user(request: &Request) -> bool {
    use crate::action::Action;
    let action_waits = |action: &Action| {
        matches!(
            action,
            Action::Screenshot(_) | Action::SendKeys { .. } | Action::Type { .. } | Action::KillWindow { .. }
        )
    };
    match request {
        Request::Screenshot(_) | Request::PickColor(_) | Request::PickWindow(_) => true,
        Request::Action(action) => action_waits(action),
        Request::Batch(batch) => batch.actions.iter().any(action_waits),
        _ => false,
    }
}

/// Finds the socket, connects and says `hello`; on failure, the error is printed and its exit
/// code returned.
fn connect(ctx: &mut Context<'_>, options: &Options, timeout: Option<Duration>) -> Result<Client, u8> {
    let path = match &options.socket {
        Some(path) => path.clone(),
        None => match crate::socket::discover(ctx.env) {
            Ok(path) => path,
            Err(err) => return Err(failure(ctx, &ClientError::Discover(err), true)),
        },
    };
    Client::connect_with(&path, CLIENT_NAME, timeout).map_err(|err| failure(ctx, &err, true))
}

/// Prints an error and returns its exit code. `connecting`: it happened before `hello` was
/// answered, when anything but a protocol mismatch means Skarn cannot be reached.
fn failure(ctx: &mut Context<'_>, err: &ClientError, connecting: bool) -> u8 {
    let _ = writeln!(ctx.stderr, "Error: {err}");
    match err {
        ClientError::Discover(_) | ClientError::Connect(..) => EXIT_CONNECT,
        ClientError::Server(body) => match body.code {
            ErrorCode::UnsupportedVersion => EXIT_PROTOCOL,
            ErrorCode::Sandboxed | ErrorCode::TooManyConnections | ErrorCode::ShuttingDown if connecting => {
                EXIT_CONNECT
            }
            _ => EXIT_ERROR,
        },
        ClientError::Protocol(_) => EXIT_PROTOCOL,
        ClientError::Io(_) | ClientError::Closed | ClientError::Timeout if connecting => EXIT_CONNECT,
        ClientError::Io(_) | ClientError::Closed | ClientError::Timeout => EXIT_PROTOCOL,
    }
}

fn usage_error(ctx: &mut Context<'_>, message: &str) -> u8 {
    let _ = writeln!(ctx.stderr, "skarn msg: {message}");
    EXIT_USAGE
}

fn protocol_error(ctx: &mut Context<'_>, message: &str) -> u8 {
    let _ = writeln!(ctx.stderr, "Error: protocol error: {message}");
    EXIT_PROTOCOL
}

/// Prints a named command's reply, as JSON or for people. A batch with a failed action exits 1.
fn print_reply(ctx: &mut Context<'_>, options: &Options, request: &Request, fd: bool, ok: Value) -> u8 {
    let failed = matches!(request, Request::Batch(_))
        && ok["results"]
            .as_array()
            .is_some_and(|results| results.iter().any(|result| result.get("error").is_some()));
    let status = if options.json {
        if fd {
            // The image went to stdout: the reply must not follow it there.
            let text = json_text(options, &ok);
            let _ = writeln!(ctx.stderr, "{text}");
            EXIT_OK
        } else {
            print_json(ctx, options, &ok)
        }
    } else {
        match human::reply(request, ok) {
            Ok(text) if text.is_empty() => EXIT_OK,
            Ok(text) => print_line(ctx, &text),
            Err(message) => return protocol_error(ctx, &message),
        }
    };
    if status == EXIT_OK && failed {
        EXIT_ERROR
    } else {
        status
    }
}

fn json_text(options: &Options, value: &Value) -> String {
    let text = if options.pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    };
    text.expect("JSON values always serialise")
}

fn print_json(ctx: &mut Context<'_>, options: &Options, value: &Value) -> u8 {
    let text = json_text(options, value);
    print_line(ctx, &text)
}

/// Writes a line and flushes it, so a stream reaches a reader at once. A reader that went away
/// (`skarn msg event-stream | head`) ends the command quietly.
fn print_line(ctx: &mut Context<'_>, line: &str) -> u8 {
    match writeln!(ctx.stdout, "{line}").and_then(|()| ctx.stdout.flush()) {
        Ok(()) => EXIT_OK,
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => EXIT_OK,
        Err(err) => {
            let _ = writeln!(ctx.stderr, "Error: cannot write to stdout: {err}");
            EXIT_ERROR
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::action::Action;

    fn command(line: &[&str]) -> Command {
        let args: Vec<String> = line.iter().map(|arg| arg.to_string()).collect();
        parse::command(&args, &mut io::empty()).unwrap()
    }

    fn timeout_of(line: &[&str]) -> Option<Duration> {
        timeout(&Options::default(), &command(line))
    }

    #[test]
    fn replies_that_wait_for_the_user_have_no_default_timeout() {
        // The port's screenshot forwarder: the action through `request` (contract A35).
        let port = r#"{"method":"action","params":{"screenshot":{"target":"interactive"}}}"#;
        assert_eq!(timeout_of(&["request", port]), None);
        let method = r#"{"method":"screenshot","params":{"target":"focused-output"}}"#;
        assert_eq!(timeout_of(&["request", method]), None);
        assert_eq!(timeout_of(&["request", r#"{"method":"pick-color"}"#]), None);
        assert_eq!(timeout_of(&["screenshot", "interactive"]), None);
        assert_eq!(timeout_of(&["screenshot", "focused-output", "--save"]), None);
        assert_eq!(timeout_of(&["pick-window"]), None);
        assert_eq!(timeout_of(&["type", "hello"]), None);
        assert_eq!(timeout_of(&["send-keys", "ctrl+t"]), None);
        assert_eq!(timeout_of(&["kill-window"]), None);
        assert_eq!(
            timeout_of(&["batch", "focus-workspace 2; screenshot focused-output"]),
            None
        );
        assert_eq!(timeout_of(&["event-stream"]), None);
        assert_eq!(timeout_of(&["watch", "workspaces"]), None);
        assert_eq!(timeout_of(&["bind", "Super+F9"]), None);

        assert_eq!(timeout_of(&["windows"]), Some(DEFAULT_TIMEOUT));
        assert_eq!(timeout_of(&["focus-workspace", "3"]), Some(DEFAULT_TIMEOUT));
        assert_eq!(
            timeout_of(&["request", r#"{"method":"windows"}"#]),
            Some(DEFAULT_TIMEOUT)
        );
        assert_eq!(timeout_of(&["request", r#"{"method":"nope"}"#]), Some(DEFAULT_TIMEOUT));

        // `--timeout` applies when given, and 0 waits forever.
        let given = |ms: &str, line: &[&str]| {
            let mut args: Vec<String> = vec!["--timeout".into(), ms.into()];
            args.extend(line.iter().map(|arg| arg.to_string()));
            let (options, rest) = parse::options(&args).unwrap();
            timeout(&options, &parse::command(rest, &mut io::empty()).unwrap())
        };
        assert_eq!(given("250", &["screenshot"]), Some(Duration::from_millis(250)));
        assert_eq!(given("0", &["windows"]), None);
    }

    #[test]
    fn action_arguments_take_positional_field_and_json_forms() {
        let action = |line: &[&str]| {
            let words: Vec<String> = line.iter().map(|arg| arg.to_string()).collect();
            parse::action(&words)
        };
        let json = |value: Value| Action::from_value(value).unwrap();
        assert_eq!(
            action(&["focus-workspace", "3"]),
            Ok(json(json!({"focus-workspace": 3})))
        );
        assert_eq!(
            action(&["focus-workspace", "special:magic", "output=DP-2"]),
            Ok(json(
                json!({"focus-workspace": {"workspace": "special:magic", "output": "DP-2"}})
            ))
        );
        assert_eq!(
            action(&["move-window-to-workspace", "4", "follow=false"]),
            Ok(json(
                json!({"move-window-to-workspace": {"workspace": 4, "follow": false}})
            ))
        );
        assert_eq!(
            action(&["focus-window", "app-id=firefox"]),
            Ok(json(json!({"focus-window": {"app_id": "firefox"}})))
        );
        assert_eq!(
            action(&["focus-window", "title=Mozilla Firefox"]),
            Ok(json(json!({"focus-window": {"title": "Mozilla Firefox"}})))
        );
        assert_eq!(action(&["close-window"]), Ok(json(json!("close-window"))));
        assert_eq!(action(&["center-window"]), Ok(json(json!("centre-window"))));
        assert_eq!(
            action(&["spawn", "FOO=1 kitty"]),
            Ok(json(json!({"spawn": "FOO=1 kitty"})))
        );
        assert_eq!(
            action(&[r#"{"focus-window":{"app_id":"firefox"}}"#]),
            Ok(json(json!({"focus-window": {"app_id": "firefox"}})))
        );
        // A bare word that reads as JSON but is meant as a string.
        assert_eq!(
            action(&["rename-workspace", "2024"]),
            Ok(json(json!({"rename-workspace": "2024"})))
        );
        assert_eq!(
            action(&["rename-workspace", "null"]),
            Ok(json(json!({"rename-workspace": null})))
        );
        assert!(action(&["focus-workspace", "3", "4"]).is_err());
        assert!(action(&["toggle-maximize", "3", "x=1"]).is_err());
        assert!(action(&["focus-workspace", "3", "workspace=4"]).is_err());
        assert!(action(&["focus-workspace", "bogus"]).is_err());
        assert!(action(&["frobnicate"]).is_err());
        assert!(action(&["spawn", "kitty", "bogus=1"]).is_err());
    }

    #[test]
    fn the_clipboard_commands_build_their_requests() {
        use crate::model::ClipboardKind;
        use crate::request::{ClipboardEntryParams, ClipboardHistoryParams};

        let Command::Call { request, fd } = command(&[
            "clipboard-history", "--limit", "5", "--offset", "10", "--kind", "image", "some", "words",
        ]) else {
            panic!("a call");
        };
        assert!(!fd);
        assert_eq!(
            request,
            Request::ClipboardHistory(ClipboardHistoryParams {
                limit: 5,
                offset: 10,
                kind: Some(ClipboardKind::Image),
                text: Some("some words".into()),
            })
        );
        assert!(matches!(command(&["clips"]), Command::Call { request: Request::ClipboardHistory(_), .. }));
        let bad = |line: &[&str]| {
            let args: Vec<String> = line.iter().map(|arg| arg.to_string()).collect();
            parse::command(&args, &mut io::empty()).unwrap_err()
        };
        assert!(bad(&["clipboard-history", "--limit", "0"]).contains("limit"));
        assert!(bad(&["clipboard-history", "--kind", "video"]).contains("unknown kind"));
        assert!(bad(&["clipboard-copy", "abc"]).contains("not a clipboard entry id"));
        assert!(bad(&["clipboard-copy"]).contains("ID"));

        // `-o -` sends stdout as the descriptor; a file is the shell's business.
        let Command::Call { request, fd } = command(&["clipboard-entry", "7", "--mime", "image/png", "-o", "-"]) else {
            panic!("a call");
        };
        assert!(fd);
        assert_eq!(
            request,
            Request::ClipboardEntry(ClipboardEntryParams {
                id: 7,
                mime: Some("image/png".into()),
                fd: true
            })
        );
        let Command::Call { request, fd } = command(&["clipboard-entry", "7"]) else {
            panic!("a call");
        };
        assert!(!fd && matches!(request, Request::ClipboardEntry(ClipboardEntryParams { fd: false, .. })));
        assert!(bad(&["clipboard-entry", "7", "-o", "out.png"]).contains("-o -"));

        assert!(matches!(command(&["clipboard-clear"]), Command::Call { request: Request::ClipboardClear(_), .. }));
        assert!(matches!(command(&["clipboard-delete", "3"]), Command::Call { request: Request::ClipboardDelete(_), .. }));
        let Command::Call { request, .. } = command(&["clipboard-set", "hello"]) else {
            panic!("a call");
        };
        assert_eq!(request.params(), json!({"text": "hello"}));
        // `-` reads stdin.
        let args: Vec<String> = ["clipboard-set", "-"].iter().map(|arg| arg.to_string()).collect();
        let Command::Call { request, .. } = parse::command(&args, &mut io::Cursor::new(b"from stdin\nline two")).unwrap() else {
            panic!("a call");
        };
        assert_eq!(request.params(), json!({"text": "from stdin\nline two"}));
        // They need no `fd`-less timeout exception: the helper answers within seconds.
        assert_eq!(timeout_of(&["clipboard-entry", "1"]), Some(DEFAULT_TIMEOUT));
    }

    #[test]
    fn the_clipboard_history_reads_as_lines() {
        let reply = json!({
            "entries": [
                {"id": 9, "kind": "text", "mime": "text/plain;charset=utf-8", "bytes": 2048, "app_id": "firefox",
                 "preview": "two\nlines"},
                {"id": 8, "kind": "image", "mime": "image/png", "bytes": 3_000_000, "width": 640, "height": 480},
                {"id": 7, "kind": "files", "mime": "text/uri-list", "count": 3, "files": ["/home/u/a.txt"]},
            ],
            "total": 9,
            "offset": 0,
        });
        let request = Request::ClipboardHistory(Default::default());
        let text = human::reply(&request, reply).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "9  text (2.0 KiB)  firefox  two ⏎ lines");
        assert_eq!(lines[1], "8  image 640x480 (2.9 MiB)");
        assert_eq!(lines[2], "7  files (3)  /home/u/a.txt");
        assert_eq!(lines[3], "(3 of 9; --offset 3 for more)");
        let empty = human::reply(&request, json!({"entries": [], "total": 0, "offset": 0})).unwrap();
        assert_eq!(empty, "No clipboard entries");
        // With `-o -` the content went to stdout, and nothing may follow it.
        let entry = Request::ClipboardEntry(crate::request::ClipboardEntryParams { id: 1, mime: None, fd: true });
        assert_eq!(human::reply(&entry, json!({"entry": {"id": 1}, "mime": "image/png", "bytes": 3})).unwrap(), "");
        let entry = Request::ClipboardEntry(crate::request::ClipboardEntryParams { id: 1, mime: None, fd: false });
        assert_eq!(human::reply(&entry, json!({"entry": {"id": 1}, "text": "the text"})).unwrap(), "the text");
        let event = Event::ClipboardChanged {
            change: crate::event::ClipboardChange::Cleared,
            id: 0,
            entry: None,
        };
        assert_eq!(human::event_line(&event).unwrap(), "Clipboard history cleared");
    }

    #[test]
    fn batches_split_on_unquoted_semicolons() {
        let actions = parse::split_actions(r#"focus-window id=Qb3k; move-window-to-workspace 4 follow=true"#).unwrap();
        assert_eq!(
            actions,
            vec![
                vec!["focus-window".to_owned(), "id=Qb3k".into()],
                vec!["move-window-to-workspace".to_owned(), "4".into(), "follow=true".into()],
            ]
        );
        let quoted = parse::split_actions(r#"spawn 'notify-send "a; b"'; focus-window "title=a b""#).unwrap();
        assert_eq!(quoted[0], vec!["spawn".to_owned(), r#"notify-send "a; b""#.into()]);
        assert_eq!(quoted[1], vec!["focus-window".to_owned(), "title=a b".into()]);
        assert!(parse::split_actions("spawn 'kitty").is_err());
        assert_eq!(parse::split_actions(" ; ;").unwrap(), Vec::<Vec<String>>::new());
    }

    #[test]
    fn options_come_before_the_command() {
        let args: Vec<String> = ["--socket", "/tmp/s.sock", "-j", "--timeout", "10", "windows", "-j"]
            .iter()
            .map(|arg| arg.to_string())
            .collect();
        let (options, rest) = parse::options(&args).unwrap();
        assert_eq!(options.socket.as_deref(), Some(std::path::Path::new("/tmp/s.sock")));
        assert!(options.json && !options.pretty);
        assert_eq!(options.timeout, Some(Some(Duration::from_millis(10))));
        assert_eq!(rest, ["windows".to_owned(), "-j".into()]);
        assert!(parse::options(&["--bogus".to_owned()]).is_err());
        assert!(parse::options(&["--timeout".to_owned(), "soon".into()]).is_err());
    }
}
