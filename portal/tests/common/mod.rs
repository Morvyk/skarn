//! The test harness: a private D-Bus daemon, a fake media thread, the D-Bus side run in the
//! test's runtime, and the portal binary started as Skarn starts it.
//!
//! No test touches the user's session bus or compositor: every bus is a `dbus-daemon` of the
//! test's own, configured without service directories so that nothing can be activated on it
//! (or with one of the test's own), and every binary gets an `XDG_RUNTIME_DIR` and a
//! `DBUS_SESSION_BUS_ADDRESS` of its own.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use xdg_desktop_portal_skarn::Exit;
use xdg_desktop_portal_skarn::dbus::{self, BUS_NAME, Config, PortalCore};
use xdg_desktop_portal_skarn::media::api::{
    self, EventSender, MediaCommand, MediaEnd, MediaEvent, MediaEvents, MediaHandle,
};
use zbus::message::Type;
use zbus::{Connection, MatchRule, MessageStream};

/// How long a test waits for anything before it fails.
pub const PATIENCE: Duration = Duration::from_secs(10);

/// The portal binary.
pub const PORTAL: &str = env!("CARGO_BIN_EXE_xdg-desktop-portal-skarn");

/// Awaits `future`, failing the test after [`PATIENCE`] with `what`.
pub async fn within<F: Future>(what: &str, future: F) -> F::Output {
    match tokio::time::timeout(PATIENCE, future).await {
        Ok(output) => output,
        Err(_) => panic!("timed out waiting for {what}"),
    }
}

/// A private `dbus-daemon`, stopped when dropped.
pub struct PrivateBus {
    daemon: Child,
    address: String,
    _dir: tempfile::TempDir,
}

impl PrivateBus {
    /// Starts one. It needs `dbus-daemon` (the reference implementation) in `PATH`.
    pub fn start() -> Self {
        Self::start_with(None)
    }

    /// Starts one that activates the services of the `.service` files in `services` (and no
    /// others), for tests of the activation environment.
    pub fn with_services(services: &Path) -> Self {
        Self::start_with(Some(services))
    }

    fn start_with(services: Option<&Path>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("bus.conf");
        let servicedir = services
            .map(|services| format!("<servicedir>{}</servicedir>", services.display()))
            .unwrap_or_default();
        std::fs::write(
            &config,
            format!(
                r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={}</listen>
  <auth>EXTERNAL</auth>
  {servicedir}
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
                dir.path().join("bus").display()
            ),
        )
        .unwrap();
        let mut daemon = Command::new("dbus-daemon");
        daemon
            .arg(format!("--config-file={}", config.display()))
            .args(["--nofork", "--nopidfile", "--nosyslog", "--print-address"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        if services.is_some() {
            // It reports every activation there.
            daemon.stderr(Stdio::null());
        }
        let mut daemon = daemon.spawn().expect("the D-Bus tests need dbus-daemon");
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_owned();
        assert!(address.starts_with("unix:"), "dbus-daemon printed {address:?}");
        PrivateBus {
            daemon,
            address,
            _dir: dir,
        }
    }

    /// The address, for `DBUS_SESSION_BUS_ADDRESS`.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// A new connection to the bus.
    pub async fn connect(&self) -> Connection {
        zbus::connection::Builder::address(self.address.as_str())
            .unwrap()
            .build()
            .await
            .unwrap()
    }
}

impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// A fake media thread: a calloop loop, like the real one, that hands every command to the test
/// to answer. Stopped when dropped.
pub struct FakeMedia {
    pub handle: MediaHandle,
    commands: mpsc::UnboundedReceiver<MediaCommand>,
    events: EventSender,
    stop: calloop::LoopSignal,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeMedia {
    /// Starts it; the D-Bus side gets the handle and the returned events.
    pub fn start() -> (FakeMedia, MediaEvents) {
        let (
            handle,
            events,
            MediaEnd {
                commands,
                events: sender,
            },
        ) = api::channels();
        let (forward, received) = mpsc::unbounded_channel();
        let (signal_tx, signal_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let mut event_loop = calloop::EventLoop::<()>::try_new().unwrap();
            signal_tx.send(event_loop.get_signal()).unwrap();
            event_loop
                .handle()
                .insert_source(commands, move |event, _, _| {
                    if let calloop::channel::Event::Msg(command) = event {
                        let _ = forward.send(command);
                    }
                })
                .unwrap();
            event_loop.run(None, &mut (), |_| {}).unwrap();
        });
        let stop = signal_rx.recv().unwrap();
        let media = FakeMedia {
            handle,
            commands: received,
            events: sender,
            stop,
            thread: Some(thread),
        };
        (media, events)
    }

    /// The next command the D-Bus side sent.
    pub async fn command(&mut self) -> MediaCommand {
        within("a media command", self.commands.recv())
            .await
            .expect("the fake media thread is gone")
    }

    /// A command that was sent already, if any.
    pub fn try_command(&mut self) -> Option<MediaCommand> {
        self.commands.try_recv().ok()
    }

    /// Sends the D-Bus side an event.
    pub fn emit(&self, event: MediaEvent) {
        self.events.send(event).unwrap();
    }
}

impl Drop for FakeMedia {
    fn drop(&mut self) {
        self.stop.stop();
        self.stop.wakeup();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The D-Bus side on a private bus with a fake media thread, run on the test's runtime.
pub struct TestPortal {
    pub core: Arc<PortalCore>,
    pub media: FakeMedia,
    events: Option<MediaEvents>,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<Exit>>,
}

impl TestPortal {
    /// Creates the core without running it, so that the test can add its objects first.
    pub async fn new(bus: &PrivateBus, config: Config) -> Self {
        let (media, events) = FakeMedia::start();
        let core = PortalCore::new(bus.connect().await, media.handle.clone(), config)
            .await
            .unwrap();
        TestPortal {
            core,
            media,
            events: Some(events),
            stop: None,
            task: None,
        }
    }

    /// Runs the D-Bus side (serve, claim the name, close stale sessions, ready) in the
    /// background. [`TestPortal::ready`] waits for the startup to finish.
    pub fn run(&mut self) {
        let (stop, stopped) = oneshot::channel::<()>();
        let events = self.events.take().expect("run twice");
        let stopped = async move {
            let _ = stopped.await;
        };
        self.stop = Some(stop);
        self.task = Some(tokio::spawn(dbus::run(self.core.clone(), events, stopped)));
    }

    /// Waits for `Ready`, which follows the claim of the name and the closing of stale sessions.
    pub async fn ready(&mut self) {
        match self.media.command().await {
            MediaCommand::Ready => {}
            command => panic!("expected Ready, got {command:?}"),
        }
    }

    /// Runs the D-Bus side and waits until it is ready.
    pub async fn start(&mut self) {
        self.run();
        self.ready().await;
    }

    /// Resolves the D-Bus side's `stop` future, as SIGTERM does.
    pub fn stop(&mut self) {
        let _ = self.stop.take().expect("not running").send(());
    }

    /// Waits for the D-Bus side to end.
    pub async fn exit(&mut self) -> Exit {
        let task = self.task.take().expect("not running");
        within("the D-Bus side to end", task).await.unwrap()
    }
}

/// The configuration of a test portal: any sender, the session record in `runtime_dir`.
pub fn config(runtime_dir: Option<PathBuf>) -> Config {
    Config {
        allow_any_sender: true,
        runtime_dir,
        ..Config::default()
    }
}

/// Calls `interface.method(body)` on the portal at `path` and returns the reply's body.
pub async fn call<B, R>(conn: &Connection, path: &str, interface: &str, method: &str, body: &B) -> zbus::Result<R>
where
    B: zbus::export::serde::Serialize + zbus::zvariant::DynamicType,
    R: for<'d> zbus::zvariant::DynamicDeserialize<'d>,
{
    let reply = conn
        .call_method(Some(BUS_NAME), path, Some(interface), method, body)
        .await?;
    reply.body().deserialize()
}

/// The D-Bus error name of `err`, for assertions.
pub fn error_name(err: &zbus::Error) -> String {
    match err {
        zbus::Error::MethodError(name, _, _) => name.to_string(),
        err => format!("not a method error: {err}"),
    }
}

/// The `Session.Closed` signals `conn` receives from now on.
pub async fn closed_signals(conn: &Connection) -> MessageStream {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .interface(dbus::session::INTERFACE)
        .unwrap()
        .member("Closed")
        .unwrap()
        .build();
    MessageStream::for_match_rule(rule, conn, None).await.unwrap()
}

/// The path of the next `Closed` signal on `signals`.
pub async fn next_closed(signals: &mut MessageStream) -> String {
    let message = within("Closed", signals.next()).await.unwrap().unwrap();
    message.header().path().unwrap().to_string()
}

/// Asserts that no `Closed` signal is pending on `signals` after a short wait.
pub async fn no_closed(signals: &mut MessageStream) {
    if let Ok(Some(message)) = tokio::time::timeout(Duration::from_millis(200), signals.next()).await {
        panic!("unexpected Closed on {:?}", message.unwrap().header().path());
    }
}

/// Private directories for one portal run: `state` for the logs, `run` as `XDG_RUNTIME_DIR`.
pub struct Dirs {
    _root: tempfile::TempDir,
    pub state: PathBuf,
    pub run: PathBuf,
}

impl Dirs {
    pub fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let run = root.path().join("run");
        std::fs::create_dir(&run).unwrap();
        Dirs {
            _root: root,
            state,
            run,
        }
    }

    /// Skarn's log directory, where the portal's log files go.
    pub fn log_dir(&self) -> PathBuf {
        self.state.join("skarn")
    }

    /// The portal's session record.
    pub fn session_record(&self) -> PathBuf {
        self.run.join("xdg-desktop-portal-skarn/sessions")
    }
}

/// The portal binary with a clean environment: no Wayland connection, no log settings, private
/// directories, and a session bus address that leads nowhere (tests that want a bus set their
/// own).
pub fn portal(dirs: &Dirs) -> Command {
    let mut command = Command::new(PORTAL);
    command
        .env_remove("WAYLAND_SOCKET")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("SKARN_PORTAL_LOG")
        .env_remove("SKARN_PORTAL_LOG_STDERR")
        .env("XDG_STATE_HOME", &dirs.state)
        .env("XDG_RUNTIME_DIR", &dirs.run)
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", dirs.run.join("no-bus").display()),
        )
        .stdin(Stdio::null());
    command
}

/// Skarn's end of the portal's Wayland connection. The portal's end goes in as its stdin, named
/// by `WAYLAND_SOCKET=0`, so that the test need not clear close-on-exec on a descriptor of its
/// own.
pub struct FakeSkarn {
    pub socket: UnixStream,
}

impl FakeSkarn {
    /// The pair: Skarn's end, and the portal's end to pass as its stdin.
    pub fn new() -> (FakeSkarn, OwnedFd) {
        let (skarn, portal_end) = UnixStream::pair().unwrap();
        skarn.set_read_timeout(Some(PATIENCE)).unwrap();
        (FakeSkarn { socket: skarn }, OwnedFd::from(portal_end))
    }

    /// Answers the `wl_display.sync` the portal sends once it runs, as Skarn would. Fails when
    /// the portal sends nothing (it exited).
    pub fn answer_sync(&mut self) -> std::io::Result<()> {
        let (object, opcode, args) = read_request(&mut self.socket)?;
        assert_eq!((object, opcode, args.len()), (1, 0, 1), "expected wl_display.sync");
        // wl_callback.done, then wl_display.delete_id.
        let callback = args[0];
        write_event(&mut self.socket, callback, 0, &[1]);
        write_event(&mut self.socket, 1, 1, &[callback]);
        Ok(())
    }
}

/// Reads one request from the compositor's end of a Wayland socket: (object, opcode,
/// arguments as words).
pub fn read_request(socket: &mut UnixStream) -> std::io::Result<(u32, u16, Vec<u32>)> {
    let mut header = [0u8; 8];
    socket.read_exact(&mut header)?;
    let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
    let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
    let (size, opcode) = ((word >> 16) as usize, (word & 0xffff) as u16);
    let mut args = vec![0u8; size.saturating_sub(8)];
    socket.read_exact(&mut args)?;
    let args = args
        .chunks(4)
        .map(|word| u32::from_ne_bytes(word.try_into().unwrap()))
        .collect();
    Ok((object, opcode, args))
}

/// Writes one event: `object`'s event `opcode` with `args`.
pub fn write_event(socket: &mut UnixStream, object: u32, opcode: u16, args: &[u32]) {
    let size = 8 + 4 * args.len() as u32;
    let mut message = Vec::new();
    for word in [object, (size << 16) | u32::from(opcode)].iter().chain(args) {
        message.extend_from_slice(&word.to_ne_bytes());
    }
    socket.write_all(&message).unwrap();
}

/// Waits up to [`PATIENCE`] for `child` to exit, killing it otherwise.
pub async fn wait_exit(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("the portal did not exit");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The stderr of an exited `child`, for failure messages.
pub fn stderr_of(child: &mut Child) -> String {
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    stderr
}
