//! `portal-probe`: a stand-in for xdg-desktop-portal-skarn, for trying `skarn_portal_v1` against
//! a running Skarn by hand.
//!
//! # Starting it
//!
//! In the portal's place: build it (`cargo build --workspace --examples`) and start Skarn with
//! `SKARN_PORTAL=target/debug/examples/portal-probe`. Skarn spawns the probe instead of the
//! portal and hands it the privileged connection in `WAYLAND_SOCKET`; what the probe prints lands
//! in Skarn's log, as the portal writes to Skarn's stderr. Next to the portal: run it from a
//! terminal in a Skarn session started with `SKARN_ALLOW_UNPRIVILEGED_PORTAL=1`. It then connects
//! through `WAYLAND_DISPLAY` as an ordinary client, which sees the manager only with that switch
//! (and Skarn logs an error for the bind).
//!
//! The probe prints every event it receives, one line each, on stderr and to every control
//! connection. Once the first export batch arrived it runs its startup commands: its arguments
//! (one command each), else those in `SKARN_PORTAL_PROBE` (separated by `;`), else `ready`, which
//! is what the portal does. An empty `SKARN_PORTAL_PROBE` runs none, so Skarn's startup commands
//! wait for their timeout instead.
//!
//! When Skarn advertises `skarn_notifier_v1`, the probe binds it as the portal does: every
//! notification Skarn sends (a screenshot's, with `notify` on) is printed as a `notify` line and
//! answered with `sent` at once, unless the `notifier` command says otherwise. Nothing is shown
//! on the desktop: the probe has no D-Bus connection.
//!
//! # Commands
//!
//! Commands are read line by line from stdin and from the control socket
//! `$XDG_RUNTIME_DIR/skarn-portal-probe.sock` (`SKARN_PORTAL_PROBE_SOCKET` names another), for
//! instance with `socat - UNIX-CONNECT:$XDG_RUNTIME_DIR/skarn-portal-probe.sock`. Words are
//! separated by spaces, `"..."` groups words (`""` is an empty argument), and `%N` stands for a
//! string of N bytes (`query %5000`). Every object a command creates gets a name (`p1`, `g1`,
//! ...), which its events are printed with and `destroy` takes. The commands are [`HELP`].

use std::{
    collections::HashMap,
    fmt::Debug,
    io::{self, ErrorKind, Read, Write},
    os::{
        fd::{AsFd, AsRawFd},
        unix::{
            fs::FileTypeExt,
            net::{UnixListener, UnixStream},
        },
    },
    path::PathBuf,
    process::{Child, Command, ExitCode, Stdio},
};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use skarn_protocols::portal::v1::client::{
    skarn_notifier_v1::{self, SkarnNotifierV1},
    skarn_portal_dialog_v1::{self, SkarnPortalDialogV1},
    skarn_portal_manager_v1::{self, DialogFlags, SkarnPortalManagerV1},
    skarn_screencast_picker_v1::{self, PersistMode, SkarnScreencastPickerV1, SourceType},
    skarn_shortcut_v1::{self, SkarnShortcutV1},
    skarn_shortcuts_dialog_v1::{self, Mode, RowFlags, SkarnShortcutsDialogV1},
};
use wayland_client::{
    backend::WaylandError,
    protocol::wl_registry::{self, WlRegistry},
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
        ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
    },
    image_capture_source::v1::client::ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    image_copy_capture::v1::client::{
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
        ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
    },
};

/// The commands, as `help` prints them.
const HELP: &str = "\
ready                               skarn_portal_manager_v1.ready (a second one is an error)
pick [monitor] [window] [all-outputs] [types=N] [multiple] [cursor]
     [persist=none|transient|persistent] [remember] [app=ID] [name=NAME] [parent=WINDOW]
     [preselect-output=NAME]... [preselect-toplevel=ID]... [preselect-all-outputs]
                                    a screencast picker pN: the setters given, then show
all-outputs                         an all-outputs capture source wN and a capture session on it
shortcut APP ID TRIGGER             register_shortcut: a grab gN
shortcuts-dialog bind|configure APP [name=NAME] [parent=WINDOW]
     [row ID DESCRIPTION [preferred=TRIGGER] [current=TRIGGER] [new] [flags=N]]...
                                    a shortcuts dialog dN: its rows, then show
dialog [flags=N] PARENT COMMAND [ARG]...
                                    create_dialog_client cN (flags default to modal); COMMAND
                                    runs on the dialog socket (WAYLAND_SOCKET) once Skarn has
                                    answered with parent
query IDENTIFIER                    query_toplevel
toplevels                           the windows of ext_foreign_toplevel_list_v1
notifier sent|failed [REASON]|manual
                                    how notify events of skarn_notifier_v1 are answered: at
                                    once with sent (the default) or failed, or by hand
sent SERIAL                         skarn_notifier_v1.sent
failed SERIAL [REASON]              skarn_notifier_v1.failed
destroy NAME                        destroys pN, gN, dN, cN or wN, or `manager` or `notifier`
help                                this
quit                                exits";

/// The variable holding the startup commands.
const SCRIPT_ENV: &str = "SKARN_PORTAL_PROBE";

/// The variable naming the control socket.
const SOCKET_ENV: &str = "SKARN_PORTAL_PROBE_SOCKET";

/// How often the probe looks for dialog processes that exited while nothing else happens.
const REAP_INTERVAL: Timespec = Timespec { tv_sec: 1, tv_nsec: 0 };

fn main() -> ExitCode {
    // `connect_to_env` takes WAYLAND_SOCKET (and removes it) before it tries WAYLAND_DISPLAY.
    let spawned = std::env::var_os("WAYLAND_SOCKET").is_some();
    let conn = match Connection::connect_to_env() {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("portal-probe: cannot connect to the compositor: {err}");
            return ExitCode::FAILURE;
        }
    };
    let mut probe = Probe::new(startup_commands());
    probe.say(if spawned {
        "connected through WAYLAND_SOCKET: started by Skarn as its portal"
    } else {
        "connected through WAYLAND_DISPLAY: an ordinary client"
    });
    let control = ControlSocket::open(&mut probe);

    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    // The globals, then what binding them sent.
    for _ in 0..2 {
        if let Err(err) = queue.roundtrip(&mut probe) {
            return probe.connection_lost(&conn, err);
        }
    }
    if probe.manager.is_none() {
        probe.say(
            "skarn_portal_manager_v1 is not advertised to this client: Skarn shows it to the portal it \
             spawned, and to other clients only with SKARN_ALLOW_UNPRIVILEGED_PORTAL=1",
        );
        return ExitCode::FAILURE;
    }
    run(&conn, &mut queue, &qh, &mut probe, control.as_ref())
}

/// The commands to run after the first export batch.
fn startup_commands() -> Vec<String> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if !arguments.is_empty() {
        return arguments;
    }
    match std::env::var(SCRIPT_ENV) {
        Ok(script) => script_commands(&script),
        Err(_) => vec!["ready".into()],
    }
}

/// The commands of a script: separated by `;` outside double quotes.
fn script_commands(script: &str) -> Vec<String> {
    let mut commands = vec![String::new()];
    let mut quoted = false;
    for c in script.chars() {
        match c {
            ';' if !quoted => commands.push(String::new()),
            c => {
                quoted ^= c == '"';
                commands.last_mut().unwrap().push(c);
            }
        }
    }
    commands
        .iter()
        .map(|command| command.trim())
        .filter(|command| !command.is_empty())
        .map(String::from)
        .collect()
}

/// Serves the connection and the command sources until `quit` or the end of the connection.
fn run(
    conn: &Connection,
    queue: &mut EventQueue<Probe>,
    qh: &QueueHandle<Probe>,
    probe: &mut Probe,
    control: Option<&ControlSocket>,
) -> ExitCode {
    let stdin = io::stdin();
    let mut stdin_input = Some(Vec::new());
    loop {
        if let Err(err) = queue.dispatch_pending(probe) {
            return probe.connection_lost(conn, err);
        }
        probe.reap();
        if probe.quit {
            return ExitCode::SUCCESS;
        }
        match conn.flush() {
            Err(WaylandError::Io(err)) if err.kind() == ErrorKind::WouldBlock => {}
            Err(err) => return probe.connection_lost(conn, err),
            Ok(()) => {}
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };

        // What became readable: the connection, stdin, the control socket, its connections.
        let ready: Vec<bool> = {
            let wayland = guard.connection_fd();
            let mut fds = vec![PollFd::new(&wayland, PollFlags::IN | PollFlags::ERR)];
            if stdin_input.is_some() {
                fds.push(PollFd::new(&stdin, PollFlags::IN));
            }
            if let Some(control) = control {
                fds.push(PollFd::new(&control.listener, PollFlags::IN));
            }
            fds.extend(
                probe
                    .controls
                    .iter()
                    .map(|client| PollFd::new(&client.stream, PollFlags::IN)),
            );
            match poll(&mut fds, Some(&REAP_INTERVAL)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(err) => {
                    probe.say(format!("poll failed: {err}"));
                    return ExitCode::FAILURE;
                }
            }
            fds.iter().map(|fd| !fd.revents().is_empty()).collect()
        };
        let mut ready = ready.into_iter();
        if ready.next() == Some(true) {
            match guard.read() {
                Err(WaylandError::Io(err)) if err.kind() == ErrorKind::WouldBlock => {}
                Err(err) => return probe.connection_lost(conn, err),
                Ok(_) => {}
            }
        } else {
            drop(guard);
        }

        let mut lines = Vec::new();
        if stdin_input.is_some() && ready.next() == Some(true) {
            let mut chunk = [0; 4096];
            // Read around std's buffer, which poll cannot see into.
            match rustix::io::read(stdin.as_fd(), &mut chunk) {
                Ok(0) | Err(_) => {
                    // End of input (/dev/null when Skarn started the probe): the last line counts.
                    let rest = stdin_input.take().unwrap_or_default();
                    lines.push(String::from_utf8_lossy(&rest).into_owned());
                }
                Ok(len) => lines.extend(take_lines(stdin_input.as_mut().unwrap(), &chunk[..len])),
            }
        }
        if let Some(control) = control {
            if ready.next() == Some(true) {
                probe.accept(&control.listener);
            }
        }
        let ready: Vec<bool> = ready.collect();
        let mut index = 0;
        probe.controls.retain_mut(|client| {
            let readable = ready.get(index).copied().unwrap_or(false);
            index += 1;
            !readable || client.read_lines(&mut lines)
        });
        for line in lines {
            probe.command(&line, qh);
        }
    }
}

/// The complete lines of `input` after `chunk` was appended; the rest stays for later.
fn take_lines(input: &mut Vec<u8>, chunk: &[u8]) -> Vec<String> {
    input.extend_from_slice(chunk);
    let mut lines = Vec::new();
    while let Some(end) = input.iter().position(|&byte| byte == b'\n') {
        let line: Vec<u8> = input.drain(..=end).collect();
        lines.push(String::from_utf8_lossy(&line[..end]).into_owned());
    }
    lines
}

/// The listening control socket; its file goes when the probe exits normally.
struct ControlSocket {
    listener: UnixListener,
    path: PathBuf,
}

impl ControlSocket {
    /// Listens on `$SKARN_PORTAL_PROBE_SOCKET` or `$XDG_RUNTIME_DIR/skarn-portal-probe.sock`,
    /// replacing a socket an earlier probe left there (Skarn restarts its portal). Without
    /// either variable, or when the socket cannot be created, commands come from stdin only.
    fn open(probe: &mut Probe) -> Option<ControlSocket> {
        let path = std::env::var_os(SOCKET_ENV).map(PathBuf::from).or_else(|| {
            std::env::var_os("XDG_RUNTIME_DIR").map(|dir| PathBuf::from(dir).join("skarn-portal-probe.sock"))
        })?;
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_socket()) {
            let _ = std::fs::remove_file(&path);
        }
        let listener = UnixListener::bind(&path).and_then(|listener| {
            listener.set_nonblocking(true)?;
            Ok(listener)
        });
        match listener {
            Ok(listener) => {
                probe.say(format!("reading commands from stdin and {}", path.display()));
                Some(ControlSocket { listener, path })
            }
            Err(err) => {
                probe.say(format!(
                    "reading commands from stdin only: cannot listen on {}: {err}",
                    path.display()
                ));
                None
            }
        }
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// A connection to the control socket.
struct ControlClient {
    stream: UnixStream,
    /// What was read but is not a whole line yet.
    input: Vec<u8>,
}

impl ControlClient {
    /// Reads what arrived and appends the complete lines to `lines`; whether the connection is
    /// still open.
    fn read_lines(&mut self, lines: &mut Vec<String>) -> bool {
        let mut chunk = [0; 4096];
        match self.stream.read(&mut chunk) {
            Ok(0) => false,
            Ok(len) => {
                lines.extend(take_lines(&mut self.input, &chunk[..len]));
                true
            }
            Err(err) => err.kind() == ErrorKind::WouldBlock,
        }
    }
}

/// A window of the toplevel list.
struct Window {
    handle: ExtForeignToplevelHandleV1,
    identifier: String,
    app_id: String,
    title: String,
}

/// An object a command created, by the kind of its name.
enum Object {
    /// `pN`
    Picker(SkarnScreencastPickerV1),
    /// `gN`
    Grab(SkarnShortcutV1),
    /// `dN`
    ShortcutsDialog(SkarnShortcutsDialogV1),
    /// `cN`
    Dialog(SkarnPortalDialogV1),
    /// `wN`: the source and the capture session on it.
    AllOutputs(ExtImageCaptureSourceV1, Option<ExtImageCopyCaptureSessionV1>),
}

/// A row of a shortcuts dialog, as `add_shortcut` takes it.
struct Row {
    id: String,
    description: String,
    preferred: Option<String>,
    current: Option<String>,
    flags: RowFlags,
}

/// A preselect of a picker.
enum Preselect {
    Output(String),
    Toplevel(String),
    AllOutputs,
}

/// How the probe answers a `notify` event.
#[derive(Clone, Debug, PartialEq, Eq)]
enum NotifyAnswer {
    /// `sent` at once, as the portal does when the notification server takes it.
    Sent,
    /// `failed` at once, with this reason.
    Failed(String),
    /// Not at all: the `sent` and `failed` commands answer.
    Manual,
}

/// Everything the probe knows and holds.
struct Probe {
    manager: Option<SkarnPortalManagerV1>,
    /// `skarn_notifier_v1`, when Skarn advertises it, and how its notifications are answered.
    notifier: Option<SkarnNotifierV1>,
    notify_answer: NotifyAnswer,
    capture: Option<ExtImageCopyCaptureManagerV1>,
    toplevel_list: Option<ExtForeignToplevelListV1>,
    windows: Vec<Window>,
    /// How many export batches Skarn completed, and the variables of the one it is sending.
    batches: u32,
    batch: usize,
    /// The commands to run once the first batch is complete.
    startup: Vec<String>,
    /// The objects commands created, by name.
    objects: Vec<(String, Object)>,
    /// The last number given to a name of each kind (`p`, `g`, ...).
    numbers: HashMap<char, u32>,
    /// The shm and dma-buf formats a capture session announced before its next `done`.
    formats: HashMap<String, (usize, usize)>,
    /// Dialog clients waiting for `parent`: the socket for the dialog process, and its command.
    dialogs: HashMap<String, (UnixStream, Vec<String>)>,
    /// The dialog processes, by the name of their dialog client.
    children: Vec<(String, Child)>,
    /// The connections to the control socket, which get the output too.
    controls: Vec<ControlClient>,
    quit: bool,
}

impl Probe {
    fn new(startup: Vec<String>) -> Self {
        Probe {
            manager: None,
            notifier: None,
            notify_answer: NotifyAnswer::Sent,
            capture: None,
            toplevel_list: None,
            windows: Vec::new(),
            batches: 0,
            batch: 0,
            startup,
            objects: Vec::new(),
            numbers: HashMap::new(),
            formats: HashMap::new(),
            dialogs: HashMap::new(),
            children: Vec::new(),
            controls: Vec::new(),
            quit: false,
        }
    }

    /// Prints `line` on stderr and to every control connection. A connection that cannot take
    /// it right now misses it; a closed one goes.
    fn say(&mut self, line: impl AsRef<str>) {
        let line = format!("portal-probe: {}\n", line.as_ref());
        let _ = io::stderr().write_all(line.as_bytes());
        self.controls
            .retain(|client| match (&client.stream).write(line.as_bytes()) {
                Ok(_) => true,
                Err(err) => err.kind() == ErrorKind::WouldBlock,
            });
    }

    /// Says why the connection ended: the protocol error Skarn posted, or `err`.
    fn connection_lost(&mut self, conn: &Connection, err: impl std::fmt::Display) -> ExitCode {
        match conn.protocol_error() {
            Some(error) => self.say(format!(
                "protocol error {} of {}@{}: {}",
                error.code, error.object_interface, error.object_id, error.message
            )),
            None => self.say(format!("the connection to the compositor ended: {err}")),
        }
        ExitCode::FAILURE
    }

    /// Accepts the connections waiting on the control socket.
    fn accept(&mut self, listener: &UnixListener) {
        while let Ok((stream, _)) = listener.accept() {
            if stream.set_nonblocking(true).is_ok() {
                self.controls.push(ControlClient {
                    stream,
                    input: Vec::new(),
                });
            }
        }
    }

    /// Reports the dialog processes that exited.
    fn reap(&mut self) {
        let mut exited = Vec::new();
        self.children.retain_mut(|(name, child)| match child.try_wait() {
            Ok(Some(status)) => {
                exited.push(format!("{name}: the dialog process exited ({status})"));
                false
            }
            Ok(None) => true,
            Err(_) => false,
        });
        for line in exited {
            self.say(line);
        }
    }

    /// The next name of the kind `kind`.
    fn name(&mut self, kind: char) -> String {
        let number = self.numbers.entry(kind).or_default();
        *number += 1;
        format!("{kind}{number}")
    }

    /// Runs one command line.
    fn command(&mut self, line: &str, qh: &QueueHandle<Probe>) {
        let words = words(line);
        let Some((verb, args)) = words.split_first() else {
            return;
        };
        self.say(format!("> {}", line.trim()));
        let result = match verb.as_str() {
            "help" => {
                for line in HELP.lines() {
                    self.say(line);
                }
                Ok(())
            }
            "quit" | "exit" => {
                self.quit = true;
                Ok(())
            }
            "toplevels" => {
                self.list_windows();
                Ok(())
            }
            "destroy" => self.destroy(args),
            "notifier" | "sent" | "failed" => self.notifier_command(verb, args),
            verb => match self.manager.clone() {
                Some(manager) => self.manager_command(&manager, verb, args, qh),
                None => Err("the manager was destroyed".into()),
            },
        };
        if let Err(err) = result {
            self.say(format!("error: {err}"));
        }
    }

    /// Runs a command that sends manager requests.
    fn manager_command(
        &mut self,
        manager: &SkarnPortalManagerV1,
        verb: &str,
        args: &[String],
        qh: &QueueHandle<Probe>,
    ) -> Result<(), String> {
        match (verb, args) {
            ("ready", []) => manager.ready(),
            ("pick", args) => self.pick(manager, args, qh)?,
            ("all-outputs", []) => self.all_outputs(manager, qh),
            ("shortcut", [app_id, shortcut_id, trigger]) => {
                let name = self.name('g');
                let grab =
                    manager.register_shortcut(expand(app_id), expand(shortcut_id), expand(trigger), qh, name.clone());
                self.objects.push((name, Object::Grab(grab)));
            }
            ("shortcuts-dialog", [mode, app_id, rest @ ..]) => {
                self.shortcuts_dialog(manager, mode, app_id, rest, qh)?
            }
            ("dialog", args) => self.dialog(manager, args, qh)?,
            ("query", [identifier]) => manager.query_toplevel(expand(identifier)),
            _ => return Err(format!("{verb}: unknown command or wrong arguments (help lists them)")),
        }
        Ok(())
    }

    /// `pick`: a screencast picker with the setters the arguments give, then `show`.
    fn pick(&mut self, manager: &SkarnPortalManagerV1, args: &[String], qh: &QueueHandle<Probe>) -> Result<(), String> {
        let mut types: Option<SourceType> = None;
        let (mut multiple, mut cursor, mut remember) = (false, false, false);
        let mut persist = None;
        let (mut app_id, mut app_name, mut parent) = (None, None, None);
        let mut preselects = Vec::new();
        for arg in args {
            match arg.split_once('=') {
                Some(("types", bits)) => types = Some(SourceType::from_bits_retain(number(bits)?)),
                Some(("persist", "none")) => persist = Some(PersistMode::None),
                Some(("persist", "transient")) => persist = Some(PersistMode::Transient),
                Some(("persist", "persistent")) => persist = Some(PersistMode::Persistent),
                Some(("app", value)) => app_id = Some(expand(value)),
                Some(("name", value)) => app_name = Some(expand(value)),
                Some(("parent", value)) => parent = Some(expand(value)),
                Some(("preselect-output", value)) => preselects.push(Preselect::Output(expand(value))),
                Some(("preselect-toplevel", value)) => preselects.push(Preselect::Toplevel(expand(value))),
                None => match arg.as_str() {
                    "monitor" => *types.get_or_insert(SourceType::empty()) |= SourceType::Monitor,
                    "window" => *types.get_or_insert(SourceType::empty()) |= SourceType::Window,
                    "all-outputs" => *types.get_or_insert(SourceType::empty()) |= SourceType::AllOutputs,
                    "multiple" => multiple = true,
                    "cursor" => cursor = true,
                    "remember" => remember = true,
                    "preselect-all-outputs" => preselects.push(Preselect::AllOutputs),
                    _ => return Err(format!("pick: unknown argument {arg:?}")),
                },
                Some(_) => return Err(format!("pick: unknown argument {arg:?}")),
            }
        }
        let name = self.name('p');
        let picker = manager.create_screencast_picker(qh, name.clone());
        if app_id.is_some() || app_name.is_some() {
            picker.set_app(app_id.unwrap_or_default(), app_name.unwrap_or_default());
        }
        if let Some(parent) = parent {
            picker.set_parent_window(parent);
        }
        if let Some(types) = types {
            picker.set_source_types(types);
        }
        if multiple {
            picker.set_multiple(1);
        }
        if cursor {
            picker.set_cursor_visible(1);
        }
        if persist.is_some() || remember {
            picker.set_persist(persist.unwrap_or(PersistMode::None), u32::from(remember));
        }
        for preselect in preselects {
            match preselect {
                Preselect::Output(output) => picker.preselect_output(output),
                Preselect::Toplevel(identifier) => picker.preselect_toplevel(identifier),
                Preselect::AllOutputs => picker.preselect_all_outputs(),
            }
        }
        picker.show();
        self.say(format!("{name}: screencast picker shown"));
        self.objects.push((name, Object::Picker(picker)));
        Ok(())
    }

    /// `all-outputs`: an all-outputs source, and a capture session on it when Skarn shows this client
    /// the capture manager.
    fn all_outputs(&mut self, manager: &SkarnPortalManagerV1, qh: &QueueHandle<Probe>) {
        let name = self.name('w');
        let source = manager.create_all_outputs_source(qh, name.clone());
        let session = self
            .capture
            .as_ref()
            .map(|capture| capture.create_session(&source, Options::empty(), qh, name.clone()));
        if session.is_none() {
            self.say(format!(
                "{name}: source created; no ext_image_copy_capture_manager_v1 for a session"
            ));
        }
        self.objects.push((name, Object::AllOutputs(source, session)));
    }

    /// `shortcuts-dialog`: a shortcuts dialog, its rows, then `show`.
    fn shortcuts_dialog(
        &mut self,
        manager: &SkarnPortalManagerV1,
        mode: &str,
        app_id: &str,
        args: &[String],
        qh: &QueueHandle<Probe>,
    ) -> Result<(), String> {
        let mode = match mode {
            "bind" => Mode::Bind,
            "configure" => Mode::Configure,
            _ => return Err(format!("shortcuts-dialog: the mode is bind or configure, not {mode:?}")),
        };
        let (mut app_name, mut parent) = (String::new(), String::new());
        let mut rows: Vec<Row> = Vec::new();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            match (arg.split_once('='), rows.last_mut()) {
                (None, _) if arg == "row" => {
                    let (Some(id), Some(description)) = (args.next(), args.next()) else {
                        return Err("shortcuts-dialog: row ID DESCRIPTION".into());
                    };
                    rows.push(Row {
                        id: expand(id),
                        description: expand(description),
                        preferred: None,
                        current: None,
                        flags: RowFlags::empty(),
                    });
                }
                (None, Some(row)) if arg == "new" => row.flags |= RowFlags::New,
                (Some(("flags", bits)), Some(row)) => row.flags = RowFlags::from_bits_retain(number(bits)?),
                (Some(("preferred", trigger)), Some(row)) => row.preferred = Some(expand(trigger)),
                (Some(("current", trigger)), Some(row)) => row.current = Some(expand(trigger)),
                (Some(("name", value)), None) => app_name = expand(value),
                (Some(("parent", value)), None) => parent = expand(value),
                _ => return Err(format!("shortcuts-dialog: unexpected {arg:?}")),
            }
        }
        let name = self.name('d');
        let dialog = manager.create_shortcuts_dialog(expand(app_id), app_name, parent, mode, qh, name.clone());
        let count = rows.len();
        for row in rows {
            dialog.add_shortcut(row.id, row.description, row.preferred, row.current, row.flags);
        }
        dialog.show();
        self.say(format!("{name}: shortcuts dialog with {count} rows shown"));
        self.objects.push((name, Object::ShortcutsDialog(dialog)));
        Ok(())
    }

    /// `dialog`: a dialog client over a new socket pair. The command runs on the other end once
    /// Skarn has answered with `parent`, as the portal starts the file chooser.
    fn dialog(
        &mut self,
        manager: &SkarnPortalManagerV1,
        args: &[String],
        qh: &QueueHandle<Probe>,
    ) -> Result<(), String> {
        let usage = || "dialog [flags=N] PARENT COMMAND [ARG]...".to_string();
        let (flags, args) = match args.split_first() {
            Some((first, rest)) if first.starts_with("flags=") => {
                (DialogFlags::from_bits_retain(number(&first["flags=".len()..])?), rest)
            }
            _ => (DialogFlags::Modal, args),
        };
        let [parent, command @ ..] = args else {
            return Err(usage());
        };
        if command.is_empty() {
            return Err(usage());
        }
        let (skarn_end, dialog_end) = UnixStream::pair().map_err(|err| format!("dialog: no socket pair: {err}"))?;
        let name = self.name('c');
        let dialog = manager.create_dialog_client(skarn_end.as_fd(), expand(parent), flags, qh, name.clone());
        // The request carries a copy of Skarn's end.
        drop(skarn_end);
        self.dialogs.insert(name.clone(), (dialog_end, command.to_vec()));
        self.objects.push((name, Object::Dialog(dialog)));
        Ok(())
    }

    /// Starts the command of the dialog client `name` on `socket`. The socket is close-on-exec;
    /// the probe's copy is made inheritable just before the spawn and closed after it, so the
    /// dialog process holds the only client end.
    fn start_dialog(&mut self, name: &str, socket: UnixStream, command: Vec<String>) {
        let started = rustix::io::fcntl_setfd(&socket, rustix::io::FdFlags::empty())
            .map_err(io::Error::from)
            .and_then(|()| {
                Command::new(&command[0])
                    .args(&command[1..])
                    .env("WAYLAND_SOCKET", socket.as_raw_fd().to_string())
                    .env_remove("WAYLAND_DISPLAY")
                    .stdin(Stdio::null())
                    .spawn()
            });
        drop(socket);
        match started {
            Ok(child) => {
                self.say(format!("{name}: started {} (pid {})", command.join(" "), child.id()));
                self.children.push((name.to_string(), child));
            }
            Err(err) => self.say(format!("{name}: cannot start {}: {err}", command[0])),
        }
    }

    /// `notifier`, `sent` and `failed`: how notifications are answered, and answers by hand.
    fn notifier_command(&mut self, verb: &str, args: &[String]) -> Result<(), String> {
        let notifier = self.notifier.clone().ok_or("no skarn_notifier_v1")?;
        match (verb, args) {
            ("notifier", [mode]) if mode == "sent" => self.notify_answer = NotifyAnswer::Sent,
            ("notifier", [mode, reason @ ..]) if mode == "failed" => {
                let reason = match reason {
                    [] => "portal-probe: failed on purpose".to_string(),
                    [reason] => expand(reason),
                    _ => return Err("notifier failed [REASON]".into()),
                };
                self.notify_answer = NotifyAnswer::Failed(reason);
            }
            ("notifier", [mode]) if mode == "manual" => self.notify_answer = NotifyAnswer::Manual,
            ("sent", [serial]) => notifier.sent(number(serial)?),
            ("failed", [serial]) => notifier.failed(number(serial)?, String::new()),
            ("failed", [serial, reason]) => notifier.failed(number(serial)?, expand(reason)),
            _ => return Err(format!("{verb}: wrong arguments (help lists them)")),
        }
        Ok(())
    }

    /// `destroy`: destroys an object by its name.
    fn destroy(&mut self, args: &[String]) -> Result<(), String> {
        let [name] = args else {
            return Err("destroy NAME".into());
        };
        if name == "manager" {
            let manager = self.manager.take().ok_or("the manager was destroyed already")?;
            manager.destroy();
            return Ok(());
        }
        if name == "notifier" {
            let notifier = self.notifier.take().ok_or("there is no notifier (any more)")?;
            notifier.destroy();
            return Ok(());
        }
        let index = self
            .objects
            .iter()
            .position(|(object, _)| object == name)
            .ok_or_else(|| format!("no object {name}"))?;
        match self.objects.remove(index).1 {
            Object::Picker(picker) => picker.destroy(),
            Object::Grab(grab) => grab.destroy(),
            Object::ShortcutsDialog(dialog) => dialog.destroy(),
            Object::Dialog(dialog) => {
                self.dialogs.remove(name);
                dialog.destroy();
            }
            Object::AllOutputs(source, session) => {
                if let Some(session) = session {
                    session.destroy();
                }
                source.destroy();
            }
        }
        Ok(())
    }

    /// `toplevels`: the windows Skarn lists.
    fn list_windows(&mut self) {
        let lines: Vec<String> = self
            .windows
            .iter()
            .map(|window| {
                format!(
                    "toplevel {}: app_id={:?} title={:?}",
                    window.identifier, window.app_id, window.title
                )
            })
            .collect();
        if self.toplevel_list.is_none() {
            self.say("no ext_foreign_toplevel_list_v1");
        } else if lines.is_empty() {
            self.say("no windows");
        }
        for line in lines {
            self.say(line);
        }
    }
}

/// The words of a command line: separated by white space, grouped by double quotes.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let (mut quoted, mut started) = (false, false);
    for c in line.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                started = true;
            }
            c if c.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

/// An argument, with `%N` standing for N bytes.
fn expand(arg: &str) -> String {
    match arg.strip_prefix('%').and_then(|len| len.parse().ok()) {
        Some(len) => "x".repeat(len),
        None => arg.to_string(),
    }
}

/// A number, decimal or `0x` hexadecimal.
fn number(text: &str) -> Result<u32, String> {
    match text.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => text.parse(),
    }
    .map_err(|_| format!("{text:?} is not a number"))
}

/// A protocol name for a generated Rust name: `ParentClosed` → `parent_closed`.
fn snake(name: &str) -> String {
    let mut snake = String::new();
    for (index, c) in name.chars().enumerate() {
        if c.is_uppercase() && index > 0 {
            snake.push('_');
        }
        snake.extend(c.to_lowercase());
    }
    snake
}

/// An enum argument by its protocol name.
fn value<T: Debug>(value: WEnum<T>) -> String {
    match value {
        WEnum::Value(value) => snake(&format!("{value:?}")),
        WEnum::Unknown(raw) => format!("unknown value {raw}"),
    }
}

/*
 * Events
 */

impl Dispatch<WlRegistry, ()> for Probe {
    fn event(
        probe: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global { name, interface, .. } = event else {
            return;
        };
        match interface.as_str() {
            "skarn_portal_manager_v1" if probe.manager.is_none() => {
                probe.manager = Some(registry.bind(name, 1, qh, ()));
            }
            "skarn_notifier_v1" if probe.notifier.is_none() => {
                probe.notifier = Some(registry.bind(name, 1, qh, ()));
                probe.say("skarn_notifier_v1 bound: notifications are answered with sent");
            }
            "ext_image_copy_capture_manager_v1" if probe.capture.is_none() => {
                probe.capture = Some(registry.bind(name, 1, qh, ()));
            }
            "ext_foreign_toplevel_list_v1" if probe.toplevel_list.is_none() => {
                probe.toplevel_list = Some(registry.bind(name, 1, qh, ()));
            }
            _ => {}
        }
    }
}

impl Dispatch<SkarnPortalManagerV1, ()> for Probe {
    fn event(
        probe: &mut Self,
        _manager: &SkarnPortalManagerV1,
        event: skarn_portal_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use skarn_portal_manager_v1::Event;
        match event {
            Event::Capabilities { flags } => {
                let line = match flags {
                    WEnum::Value(flags) if flags.is_empty() => "none".to_string(),
                    WEnum::Value(flags) => flags
                        .iter_names()
                        .map(|(name, _)| snake(name))
                        .collect::<Vec<_>>()
                        .join(" "),
                    WEnum::Unknown(bits) => format!("{bits:#x} (with bits unknown to this probe)"),
                };
                probe.say(format!("capabilities: {line}"));
            }
            Event::OutputIdentity {
                name,
                make,
                model,
                serial,
            } => probe.say(format!(
                "output_identity {name}: make={make:?} model={model:?} serial={serial:?}"
            )),
            Event::ExportEnvironment { name, value } => {
                probe.batch += 1;
                probe.say(format!("export_environment {name}={value:?}"));
            }
            Event::ExportEnvironmentDone => {
                probe.batches += 1;
                let variables = std::mem::take(&mut probe.batch);
                probe.say(format!(
                    "export_environment_done: batch {} of {variables} variables",
                    probe.batches
                ));
                if probe.batches == 1 {
                    for command in std::mem::take(&mut probe.startup) {
                        probe.command(&command, qh);
                    }
                }
            }
            Event::ToplevelInfo {
                identifier,
                width,
                height,
            } => probe.say(format!("toplevel_info {identifier}: {width}x{height}")),
            event => probe.say(format!("manager: unexpected event {event:?}")),
        }
    }
}

impl Dispatch<SkarnNotifierV1, ()> for Probe {
    fn event(
        probe: &mut Self,
        notifier: &SkarnNotifierV1,
        event: skarn_notifier_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        let skarn_notifier_v1::Event::Notify {
            serial,
            app_name,
            app_icon,
            summary,
            body,
            image,
            file,
            actions,
            urgency,
            timeout,
        } = event
        else {
            probe.say(format!("notifier: unexpected event {event:?}"));
            return;
        };
        let actions = match actions {
            WEnum::Value(actions) if actions.is_empty() => "none".to_string(),
            WEnum::Value(actions) => actions
                .iter_names()
                .map(|(name, _)| snake(name))
                .collect::<Vec<_>>()
                .join(" "),
            WEnum::Unknown(bits) => format!("{bits:#x} (with bits unknown to this probe)"),
        };
        probe.say(format!(
            "notify {serial}: app_name={app_name:?} app_icon={app_icon:?} summary={summary:?} body={body:?} \
             image={image:?} file={file:?} actions={actions} urgency={} timeout={timeout}",
            value(urgency)
        ));
        match probe.notify_answer.clone() {
            NotifyAnswer::Sent => notifier.sent(serial),
            NotifyAnswer::Failed(reason) => notifier.failed(serial, reason),
            NotifyAnswer::Manual => {}
        }
    }
}

impl Dispatch<SkarnScreencastPickerV1, String> for Probe {
    fn event(
        probe: &mut Self,
        _picker: &SkarnScreencastPickerV1,
        event: skarn_screencast_picker_v1::Event,
        name: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_screencast_picker_v1::Event;
        let line = match event {
            Event::SelectedOutput { name } => format!("selected_output {name}"),
            Event::SelectedToplevel {
                identifier,
                width,
                height,
            } => format!("selected_toplevel {identifier} ({width}x{height})"),
            Event::SelectedAllOutputs => "selected_all_outputs".into(),
            Event::Done {
                cursor_visible,
                remember,
            } => format!("done cursor_visible={cursor_visible} remember={remember}"),
            Event::Cancelled { reason } => format!("cancelled: {}", value(reason)),
            event => format!("unexpected event {event:?}"),
        };
        probe.say(format!("{name}: {line}"));
    }
}

impl Dispatch<SkarnShortcutV1, String> for Probe {
    fn event(
        probe: &mut Self,
        _grab: &SkarnShortcutV1,
        event: skarn_shortcut_v1::Event,
        name: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_shortcut_v1::Event;
        let time = |hi: u32, lo: u32, nsec: u32| format!("{}.{nsec:09}", (u64::from(hi) << 32) | u64::from(lo));
        let line = match event {
            Event::Registered {
                trigger,
                trigger_description,
            } => format!("registered {trigger} ({trigger_description})"),
            Event::Rejected { reason } => format!("rejected: {}", value(reason)),
            Event::Activated {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                activation_token,
            } => format!(
                "activated at {} s, activation token {activation_token:?}",
                time(tv_sec_hi, tv_sec_lo, tv_nsec)
            ),
            Event::Deactivated {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => format!("deactivated at {} s", time(tv_sec_hi, tv_sec_lo, tv_nsec)),
            event => format!("unexpected event {event:?}"),
        };
        probe.say(format!("{name}: {line}"));
    }
}

impl Dispatch<SkarnShortcutsDialogV1, String> for Probe {
    fn event(
        probe: &mut Self,
        _dialog: &SkarnShortcutsDialogV1,
        event: skarn_shortcuts_dialog_v1::Event,
        name: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_shortcuts_dialog_v1::Event;
        let line = match event {
            Event::Assigned {
                shortcut_id,
                trigger,
                trigger_description,
            } => format!("assigned {shortcut_id}: {trigger:?} ({trigger_description:?})"),
            Event::Done => "done".into(),
            Event::Cancelled { reason } => format!("cancelled: {}", value(reason)),
            event => format!("unexpected event {event:?}"),
        };
        probe.say(format!("{name}: {line}"));
    }
}

impl Dispatch<SkarnPortalDialogV1, String> for Probe {
    fn event(
        probe: &mut Self,
        _dialog: &SkarnPortalDialogV1,
        event: skarn_portal_dialog_v1::Event,
        name: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use skarn_portal_dialog_v1::Event;
        match event {
            Event::Parent { found, app_id } => {
                probe.say(format!("{name}: parent found={found} app_id={app_id:?}"));
                if let Some((socket, command)) = probe.dialogs.remove(name) {
                    probe.start_dialog(name, socket, command);
                }
            }
            Event::ParentClosed => probe.say(format!("{name}: parent_closed")),
            event => probe.say(format!("{name}: unexpected event {event:?}")),
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, String> for Probe {
    fn event(
        probe: &mut Self,
        _session: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        name: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let formats = probe.formats.entry(name.clone()).or_default();
        let line = match event {
            Event::BufferSize { width, height } => format!("buffer_size {width}x{height}"),
            Event::ShmFormat { .. } => {
                formats.0 += 1;
                return;
            }
            Event::DmabufFormat { .. } => {
                formats.1 += 1;
                return;
            }
            Event::DmabufDevice { .. } => return,
            Event::Done => {
                let (shm, dmabuf) = std::mem::take(formats);
                format!("done: {shm} shm formats, {dmabuf} dma-buf formats")
            }
            Event::Stopped => "stopped".into(),
            event => format!("unexpected event {event:?}"),
        };
        probe.say(format!("{name}: {line}"));
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for Probe {
    fn event(
        probe: &mut Self,
        _list: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            probe.windows.push(Window {
                handle: toplevel,
                identifier: String::new(),
                app_id: String::new(),
                title: String::new(),
            });
        }
    }

    wayland_client::event_created_child!(Probe, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for Probe {
    fn event(
        probe: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        use ext_foreign_toplevel_handle_v1::Event;
        let Some(index) = probe.windows.iter().position(|window| window.handle == *handle) else {
            return;
        };
        let window = &mut probe.windows[index];
        match event {
            Event::Identifier { identifier } => window.identifier = identifier,
            Event::Title { title } => window.title = title,
            Event::AppId { app_id } => window.app_id = app_id,
            Event::Closed => {
                probe.windows.remove(index).handle.destroy();
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(Probe: ExtImageCopyCaptureManagerV1);

impl Dispatch<ExtImageCaptureSourceV1, String> for Probe {
    fn event(
        _probe: &mut Self,
        _source: &ExtImageCaptureSourceV1,
        _event: <ExtImageCaptureSourceV1 as wayland_client::Proxy>::Event,
        _name: &String,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // A capture source has no events.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_split_on_spaces_and_grouped_by_quotes() {
        assert_eq!(words("  pick monitor  window "), ["pick", "monitor", "window"]);
        assert_eq!(
            words(r#"shortcuts-dialog bind org.example.App name="Example App" row a "Do a thing""#),
            [
                "shortcuts-dialog",
                "bind",
                "org.example.App",
                "name=Example App",
                "row",
                "a",
                "Do a thing"
            ]
        );
        assert_eq!(words(r#"dialog "" foot"#), ["dialog", "", "foot"]);
        assert!(words("   ").is_empty());
    }

    #[test]
    fn scripts_are_split_on_semicolons_outside_quotes() {
        assert_eq!(
            script_commands(r#" ready; dialog "" sh -c "sleep 1; foot" ;; query x"#),
            ["ready", r#"dialog "" sh -c "sleep 1; foot""#, "query x"]
        );
        assert!(script_commands("").is_empty(), "an empty script runs nothing");
    }

    #[test]
    fn arguments_expand_and_numbers_parse() {
        assert_eq!(expand("%5").len(), 5);
        assert_eq!(expand("%x"), "%x");
        assert_eq!(expand("DP-1"), "DP-1");
        assert_eq!(number("8"), Ok(8));
        assert_eq!(number("0x18"), Ok(0x18));
        assert!(number("eight").is_err());
        assert_eq!(snake("AllOutputsSource"), "all_outputs_source");
        assert_eq!(
            value(WEnum::Value(skarn_screencast_picker_v1::CancelReason::ParentClosed)),
            "parent_closed"
        );
    }

    #[test]
    fn lines_are_taken_whole() {
        let mut input = Vec::new();
        assert!(take_lines(&mut input, b"pick mon").is_empty());
        assert_eq!(take_lines(&mut input, b"itor\nready\nqu"), ["pick monitor", "ready"]);
        assert_eq!(input, b"qu");
    }
}
