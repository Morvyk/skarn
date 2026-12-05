//! The media thread: the Wayland connection to Skarn, the capture engine and PipeWire, on one
//! calloop loop.
//!
//! The D-Bus side never touches Wayland or PipeWire objects; it sends the media thread
//! commands and receives its events, both defined in [`api`]. The thread owns the connection
//! Skarn handed down (taken from the environment before any thread existed), binds Skarn's
//! globals, keeps the [`Model`] of its outputs and windows (among which restore data finds its
//! sources again, `restore_match.rs`), speaks `skarn_portal_v1` (`skarn_portal.rs`, which also
//! shows the pickers of `Pick` and `PickScreenshot`, the colour picker and the shortcuts
//! dialogs, and holds the shortcut grabs), runs the captures ([`CaptureEngine`]), publishes them
//! as PipeWire streams ([`Casts`], for `StartCasts`) or copies one frame out (stills, for
//! `Screenshot`), with the PipeWire loop inside its own, so that Wayland, PipeWire and their
//! buffers meet on one thread without locks.
//!
//! [`spawn`] returns once Skarn has answered the startup roundtrips: the capabilities are then
//! known, which the D-Bus side must fix before it claims its name, and the first environment
//! batch is waiting among the events. The thread ends on [`MediaCommand::Shutdown`], when the
//! D-Bus side drops its handles, or when the connection ends. It reports the last as
//! [`MediaEvent::Disconnected`] when Skarn closed the connection (the portal exits 0) and as
//! [`MediaEvent::Fatal`] when it failed, as it does a panic (the portal exits 1, and Skarn
//! restarts it).

pub mod api;
pub mod model;
pub mod restore_match;
pub mod skarn_portal;
pub mod wayland;

use std::any::Any;
use std::fmt;
use std::io::ErrorKind;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use calloop::EventLoop;
use calloop::channel::{self, Channel};
use calloop_wayland_source::WaylandSource;
use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::io::Errno;
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalError, registry_queue_init};
use wayland_client::protocol::wl_output::WlOutput;
use wayland_client::{Connection, DispatchError, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;

use crate::capture::CaptureEngine;
use crate::capture::cast::{CastCx, Casts};
use crate::capture::cursor;
use crate::capture::dmabuf::Devices;
use crate::capture::still::Stills;
use crate::pipewire::PipeWire;
use api::{Capabilities, CursorModes, EventSender, MediaCommand, MediaEnd, MediaEvent, SourceTypes};
use model::Model;
use skarn_portal::{AutoPick, SkarnPortal};
use wayland::Wayland;

/// How the connection to Skarn ended, or why the media thread could not start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ended {
    /// Skarn closed the connection: it exited, or it dropped the portal.
    Disconnected,
    /// The connection or the thread failed: a protocol error Skarn raised, a broken socket, a
    /// panic.
    Failed(String),
}

impl fmt::Display for Ended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Ended::Disconnected => f.write_str("Skarn closed the Wayland connection"),
            Ended::Failed(reason) => f.write_str(reason),
        }
    }
}

impl From<Ended> for MediaEvent {
    fn from(ended: Ended) -> Self {
        match ended {
            Ended::Disconnected => MediaEvent::Disconnected,
            Ended::Failed(reason) => MediaEvent::Fatal(reason),
        }
    }
}

/// What the end of the Wayland connection with `err` means: Skarn closed it (the socket reads
/// end-of-file, or was reset), or it failed.
pub fn wayland_ended(err: WaylandError) -> Ended {
    match err {
        WaylandError::Io(err) if matches!(err.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) => {
            Ended::Disconnected
        }
        err => Ended::Failed(format!("the Wayland connection failed: {err}")),
    }
}

fn dispatch_ended(err: DispatchError) -> Ended {
    match err {
        DispatchError::Backend(err) => wayland_ended(err),
        err => Ended::Failed(format!("the Wayland connection failed: {err}")),
    }
}

/// Everything the media thread owns, as the data of its loop: every Wayland handler and every
/// command gets it.
///
/// The casts come before the captures and PipeWire, so that they go first: their streams let go
/// of the captures' memfds and dma-bufs before those close, and before the connection they run
/// on.
#[derive(Debug)]
pub struct MediaState {
    wayland: Wayland,
    model: Model,
    portal: SkarnPortal,
    casts: Casts,
    /// The stills being taken, for screenshots and colours.
    stills: Stills,
    capture: CaptureEngine,
    /// Where the streams' dma-bufs are allocated.
    dmabuf: Devices,
    /// Where events for the D-Bus side go.
    events: EventSender,
    /// The PipeWire loop, once the thread's loop runs (debug tools that do not stream have none).
    pipewire: Option<PipeWire>,
    /// The PipeWire daemon to stream to instead of the environment's
    /// ([`Media::set_pipewire_remote`]).
    pipewire_remote: Option<String>,
    /// Cleared by `Shutdown`, or when the D-Bus side is gone.
    running: bool,
}

impl MediaState {
    /// The state of a connection whose objects are made on `qh`.
    fn new(events: EventSender, qh: QueueHandle<MediaState>) -> Self {
        MediaState {
            wayland: Wayland::default(),
            model: Model::default(),
            portal: SkarnPortal::default(),
            casts: Casts::default(),
            stills: Stills::default(),
            capture: CaptureEngine::new(qh),
            dmabuf: Devices::from_env(),
            events,
            pipewire: None,
            pipewire_remote: None,
            running: true,
        }
    }

    /// Skarn's outputs and windows.
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// The bound globals.
    pub fn wayland(&self) -> &Wayland {
        &self.wayland
    }

    /// Skarn's portal manager.
    pub fn portal(&self) -> &SkarnPortal {
        &self.portal
    }

    /// The captures.
    pub fn capture(&self) -> &CaptureEngine {
        &self.capture
    }

    /// The captures, for their owners to act on.
    pub fn capture_mut(&mut self) -> &mut CaptureEngine {
        &mut self.capture
    }

    /// The casts: captures published as PipeWire streams.
    pub fn casts(&self) -> &Casts {
        &self.casts
    }

    /// The stills being taken: single frames for screenshots and colours.
    pub fn stills(&self) -> &Stills {
        &self.stills
    }

    /// The stills being taken, for their owners to act on.
    pub(crate) fn stills_mut(&mut self) -> &mut Stills {
        &mut self.stills
    }

    /// Where the streams' dma-bufs are allocated, for the tests to put a stand-in GPU there or
    /// to set the knobs the environment sets otherwise.
    pub fn dmabuf_mut(&mut self) -> &mut Devices {
        &mut self.dmabuf
    }

    /// The casts and, borrowed apart, what they act on at `now`.
    pub(crate) fn cast_parts(&mut self, now: Instant) -> (&mut Casts, CastCx<'_>) {
        let cx = CastCx {
            capture: &mut self.capture,
            pipewire: self.pipewire.as_mut(),
            shm: self.wayland.shm.as_ref(),
            linux_dmabuf: self.wayland.dmabuf.as_ref(),
            dmabuf: &mut self.dmabuf,
            model: &self.model,
            events: &self.events,
            now,
        };
        (&mut self.casts, cx)
    }

    /// The `wl_output` of the output named `name`.
    pub fn wl_output(&self, name: &str) -> Option<&WlOutput> {
        self.wayland.output(self.model.output_global(name)?)
    }

    /// The handle of the window with `identifier`.
    pub fn toplevel_handle(&self, identifier: &str) -> Option<&ExtForeignToplevelHandleV1> {
        self.wayland.toplevel(self.model.toplevel_key(identifier)?)
    }

    /// What the compositor offers: capture from the bound globals, everything else from the
    /// manager's capabilities (§2.10), and the Metadata cursor mode from both, cursor sessions
    /// and the seat's pointer, unless `SKARN_PORTAL_NO_METADATA` keeps it (D26).
    pub fn capabilities(&self) -> Capabilities {
        let wayland = &self.wayland;
        let mut source_types = SourceTypes::empty();
        if wayland.copy_capture.is_some() {
            if wayland.output_sources.is_some() {
                source_types |= SourceTypes::MONITOR;
            }
            // A window source is made from a toplevel handle, which only the list hands out.
            if wayland.toplevel_sources.is_some() && wayland.lists_toplevels() {
                source_types |= SourceTypes::WINDOW;
            }
        }
        let cursor_modes = if source_types.is_empty() {
            CursorModes::empty()
        } else {
            CursorModes::HIDDEN | CursorModes::EMBEDDED
        };
        let mut capabilities = Capabilities {
            source_types,
            cursor_modes,
            ..Capabilities::default()
        };
        self.portal.apply_capabilities(&mut capabilities);
        // The pointer beside the frames: Skarn's cursor sessions follow the seat's pointer.
        if !source_types.is_empty()
            && capabilities.cursor_sessions
            && wayland.has_pointer()
            && cursor::metadata_allowed()
        {
            capabilities.cursor_modes |= CursorModes::METADATA;
        }
        capabilities
    }

    /// Acts on one command of the D-Bus side.
    fn handle(&mut self, command: MediaCommand) {
        match command {
            MediaCommand::Ready => self.portal.ready(),
            MediaCommand::Pick { id, req, reply } => self.pick(id, req, reply),
            MediaCommand::CancelPick { id } => self.cancel_pick(id),
            MediaCommand::PickScreenshot { id, req, reply } => self.pick_screenshot(id, req, reply),
            MediaCommand::PickColor {
                id,
                parent_window,
                reply,
            } => self.pick_color(id, &parent_window, reply),
            MediaCommand::CancelPickColor { id } => self.cancel_pick_color(id),
            MediaCommand::Screenshot {
                id,
                source,
                paint_cursors,
                reply,
            } => self.screenshot(id, source, paint_cursors, reply),
            MediaCommand::CancelScreenshot { id } => self.cancel_screenshot(id),
            MediaCommand::ResolveRestore { sources, types, reply } => {
                // The D-Bus side may have given up waiting.
                let _ = reply.send(self.resolve_restore(&sources, types));
            }
            MediaCommand::StartCasts {
                session,
                casts,
                cursor,
                reply,
            } => self.start_casts(session, casts, cursor, reply),
            MediaCommand::StopCasts { session } => self.stop_casts(&session),
            MediaCommand::ShortcutsDialog { id, req, reply } => self.shortcuts_dialog(id, req, reply),
            MediaCommand::CancelShortcutsDialog { id } => self.cancel_shortcuts_dialog(id),
            MediaCommand::RegisterShortcut { key, trigger, reply } => self.register_shortcut(key, trigger, reply),
            MediaCommand::UnregisterShortcut { key } => self.unregister_shortcut(&key),
            MediaCommand::CreateDialogClient {
                id,
                socket,
                parent_window,
                modal,
                reply,
            } => self.create_dialog_client(id, socket, &parent_window, modal, reply),
            MediaCommand::ReleaseDialogClient { id } => self.release_dialog_client(id),
            MediaCommand::NotifyResult { serial, result } => self.notify_result(serial, result),
            MediaCommand::RemoteStart { session, req, reply } => self.remote_start(session, req, reply),
            MediaCommand::RemoteStop { session } => self.remote_stop(&session),
            MediaCommand::RemoteNotify { session, input } => self.remote_notify(&session, &input),
            MediaCommand::RemoteConnectEis { session, reply } => self.remote_connect_eis(&session, reply),
            MediaCommand::Shutdown => {
                tracing::debug!("the media thread shuts down");
                self.running = false;
            }
        }
    }

    /// Runs PipeWire's ready callbacks, then the work they left for the whole state.
    fn dispatch_pipewire(&mut self) {
        if let Some(pipewire) = &self.pipewire {
            pipewire.iterate();
        }
        self.after_pw_dispatch();
    }

    /// Runs after every PipeWire iteration. A PipeWire callback only reaches its own stream's
    /// data, so what needs the whole state (the buffers it added, a cast that ends, telling the
    /// D-Bus side) waits here.
    fn after_pw_dispatch(&mut self) {
        self.service(Instant::now());
    }

    /// Everything the casts, the stills and their captures have to do now: the casts first,
    /// which tick the captures and leave the stills' events to them.
    fn service(&mut self, now: Instant) {
        self.service_casts(now);
        self.service_stills();
    }
}

/// The capabilities and the objects as `debug model` prints them, then the model.
impl fmt::Display for MediaState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let capabilities = self.capabilities();
        let mut sources = Vec::new();
        if capabilities.source_types.contains(SourceTypes::MONITOR) {
            sources.push("monitors");
        }
        if capabilities.source_types.contains(SourceTypes::WINDOW) {
            sources.push("windows");
        }
        if sources.is_empty() {
            sources.push(
                "none (Skarn shows the capture globals to this client only with [capture] clients = \"unsandboxed\")",
            );
        }
        writeln!(f, "capture: {}", sources.join(", "))?;
        if !capabilities.cursor_modes.is_empty() {
            let modes = [
                (CursorModes::HIDDEN, "hidden"),
                (CursorModes::EMBEDDED, "embedded"),
                (CursorModes::METADATA, "metadata"),
            ];
            let names: Vec<&str> = modes
                .iter()
                .filter(|(mode, _)| capabilities.cursor_modes.contains(*mode))
                .map(|(_, name)| *name)
                .collect();
            writeln!(f, "cursor modes: {}", names.join(", "))?;
        }
        if self.portal.is_bound() {
            let flags = [
                ("picker", capabilities.picker),
                ("all_outputs_source", capabilities.all_outputs_source),
                ("shortcuts", capabilities.shortcuts),
                ("dialog_clients", capabilities.dialog_clients),
                ("cursor_sessions", capabilities.cursor_sessions),
            ];
            let names: Vec<&str> = flags.iter().filter(|(_, on)| *on).map(|(name, _)| *name).collect();
            let names = if names.is_empty() {
                "none".into()
            } else {
                names.join(", ")
            };
            writeln!(f, "skarn_portal_manager_v1: capabilities {names}")?;
            if capabilities.screenshots {
                writeln!(
                    f,
                    "skarn_screenshot_manager_v1: screenshot pickers and the colour picker"
                )?;
            }
            if self.portal.has_notifier() {
                writeln!(f, "skarn_notifier_v1: notifications")?;
            }
            if capabilities.remote_desktop {
                writeln!(
                    f,
                    "skarn_remote_desktop_manager_v1: remote control of the keyboard, pointer and touchscreen"
                )?;
            }
        } else {
            writeln!(
                f,
                "skarn_portal_manager_v1: not offered (to an ordinary client only with \
                 SKARN_ALLOW_UNPRIVILEGED_PORTAL=1), so no output identities"
            )?;
        }
        write!(f, "{}", self.model)
    }
}

/// The media side before its loop runs: the connection after the startup roundtrips.
pub struct Media {
    connection: Connection,
    queue: EventQueue<MediaState>,
    state: MediaState,
}

impl Media {
    /// Binds Skarn's globals and waits for its first answers: the outputs with their names,
    /// geometry and identities, the windows, the manager's capabilities and the first
    /// environment batch, which goes to `events`.
    pub fn connect(connection: Connection, events: EventSender) -> Result<Media, Ended> {
        let (globals, mut queue) = registry_queue_init::<MediaState>(&connection).map_err(|err| match err {
            GlobalError::Backend(err) => wayland_ended(err),
            err => Ended::Failed(format!("cannot list Skarn's globals: {err}")),
        })?;
        let qh = queue.handle();
        let mut state = MediaState::new(events, qh.clone());
        // Outputs last, so that the xdg-output manager is there for them.
        let mut found = globals.contents().clone_list();
        found.sort_by_key(|global| global.interface == WlOutput::interface().name);
        for global in found {
            wayland::bind_global(
                &mut state,
                globals.registry(),
                &qh,
                global.name,
                &global.interface,
                global.version,
            );
        }
        // Skarn answers every bind at once, so one roundtrip brings everything.
        queue.roundtrip(&mut state).map_err(dispatch_ended)?;

        let capabilities = state.capabilities();
        tracing::info!(
            outputs = state.model.outputs().count(),
            windows = state.model.toplevels().count(),
            "Skarn's globals bound: source types {:?}, cursor modes {:?}",
            capabilities.source_types,
            capabilities.cursor_modes
        );
        if !state.portal.is_bound() {
            tracing::warn!("Skarn offers no skarn_portal_manager_v1: no pickers, dialogs, shortcuts or identities");
        } else if !state.portal.has_capabilities() {
            tracing::warn!("Skarn sent no capabilities: assuming none");
        } else if state.portal.batches() == 0 {
            tracing::warn!("Skarn sent no environment to export");
        }
        Ok(Media {
            connection,
            queue,
            state,
        })
    }

    /// Everything the thread knows.
    pub fn state(&self) -> &MediaState {
        &self.state
    }

    /// Everything the thread knows, for the tools and tests that act on it between roundtrips.
    pub fn state_mut(&mut self) -> &mut MediaState {
        &mut self.state
    }

    /// What the compositor offers.
    pub fn capabilities(&self) -> Capabilities {
        self.state.capabilities()
    }

    /// Sends what is queued and handles everything Skarn answered: a blocking roundtrip, for the
    /// tools and tests that run no loop.
    pub fn roundtrip(&mut self) -> Result<(), Ended> {
        self.queue.roundtrip(&mut self.state).map(drop).map_err(dispatch_ended)
    }

    /// Sends what is queued, waits up to `timeout` (`None`: for good) for Skarn's next events
    /// and handles them: the loop of the tools that run no calloop loop, which call
    /// [`CaptureEngine::tick`] between two of these.
    pub fn dispatch(&mut self, timeout: Option<Duration>) -> Result<(), Ended> {
        // Events an earlier read brought come first.
        if self.queue.dispatch_pending(&mut self.state).map_err(dispatch_ended)? > 0 {
            return Ok(());
        }
        match self.queue.flush() {
            Err(WaylandError::Io(err)) if err.kind() == ErrorKind::WouldBlock => {}
            flushed => flushed.map_err(wayland_ended)?,
        }
        if let Some(guard) = self.queue.prepare_read() {
            // A timeout too long for a timespec is as good as none.
            let timeout = timeout.and_then(|timeout| Timespec::try_from(timeout).ok());
            let mut fds = [PollFd::from_borrowed_fd(guard.connection_fd(), PollFlags::IN)];
            match rustix::event::poll(&mut fds, timeout.as_ref()) {
                // Dropping the guard gives up the read.
                Ok(0) | Err(Errno::INTR) => return Ok(()),
                Ok(_) => match guard.read() {
                    Err(WaylandError::Io(err)) if err.kind() == ErrorKind::WouldBlock => {}
                    read => {
                        read.map_err(wayland_ended)?;
                    }
                },
                Err(err) => return Err(Ended::Failed(format!("cannot wait on the Wayland connection: {err}"))),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map(drop)
            .map_err(dispatch_ended)
    }

    /// Runs the thread's loop on this thread, with the PipeWire loop inside it, until
    /// [`MediaCommand::Shutdown`] or until the D-Bus side drops `commands`' senders (`Ok`), or
    /// until the connection ends (`Err`).
    pub fn run(self, commands: Channel<MediaCommand>) -> Result<(), Ended> {
        let Media {
            connection,
            queue,
            mut state,
        } = self;
        let failed = |what: &str, err: calloop::Error| Ended::Failed(format!("cannot {what}: {err}"));
        let mut event_loop =
            EventLoop::<MediaState>::try_new().map_err(|err| failed("create the media thread's loop", err))?;
        let handle = event_loop.handle();
        WaylandSource::new(connection.clone(), queue)
            .insert(handle.clone())
            .map_err(|err| failed("watch the Wayland connection", err.error))?;
        handle
            .insert_source(commands, |event, _, state| match event {
                channel::Event::Msg(command) => state.handle(command),
                channel::Event::Closed => {
                    tracing::debug!("the D-Bus side is gone");
                    state.running = false;
                }
            })
            .map_err(|err| failed("receive commands", err.error))?;
        // Without PipeWire the portal still serves what needs no stream.
        match PipeWire::new() {
            Ok(mut pipewire) => {
                pipewire.set_remote(state.pipewire_remote.clone());
                match pipewire.insert(&handle, MediaState::dispatch_pipewire) {
                    Ok(_) => state.pipewire = Some(pipewire),
                    Err(err) => tracing::error!("cannot watch the PipeWire loop: {err}"),
                }
            }
            Err(err) => tracing::error!("cannot create a PipeWire loop: {err}"),
        }

        while state.running {
            // The captures' deadlines, paced frames and the casts' renegotiations wake the loop
            // too.
            let timeout = state
                .next_wakeup()
                .map(|at| at.saturating_duration_since(Instant::now()));
            let dispatched = event_loop.dispatch(timeout, &mut state);
            // The Wayland source reports a failed read or write, but not a protocol error Skarn
            // raised, which leaves the connection dead all the same: the connection knows both.
            if let Some(err) = connection.backend().last_error() {
                return Err(wayland_ended(err));
            }
            if let Err(err) = dispatched {
                return Err(Ended::Failed(format!("the media thread's loop failed: {err}")));
            }
            // Passed deadlines and paced frames, and what the captures reported to their casts
            // and stills. The requests this makes go out when the loop next polls: the Wayland
            // source flushes before it sleeps.
            state.service(Instant::now());
        }
        // The streams go before the loop does, and Skarn hears that their captures ended.
        state.stop_all_casts();
        let _ = connection.flush();
        Ok(())
    }

    /// Makes the streams go to the PipeWire daemon `remote` (a socket name in the runtime
    /// directory, or an absolute path) instead of the environment's: the tests' private daemon.
    /// Takes effect when the loop [runs](Media::run).
    pub fn set_pipewire_remote(&mut self, remote: Option<String>) {
        self.state.pipewire_remote = remote;
    }
}

/// The running media thread.
#[derive(Debug)]
pub struct MediaThread {
    /// What the compositor offers, as the startup found it.
    pub capabilities: Capabilities,
    /// Skarn sent an environment batch during the startup: it is the first event in the queue.
    pub first_environment_queued: bool,
    thread: JoinHandle<()>,
}

impl MediaThread {
    /// Waits up to `patience` for the thread to end, which it does after `Shutdown` or after it
    /// reported the end of the connection. Returns whether it ended.
    pub fn join(self, patience: Duration) -> bool {
        let deadline = Instant::now() + patience;
        while !self.thread.is_finished() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // A panic was caught inside, so this returns at once and cannot fail.
        let _ = self.thread.join();
        true
    }
}

/// Starts the media thread on `connection` (see the module documentation). Returns once Skarn
/// has answered the startup roundtrips, or how the startup ended.
pub fn spawn(connection: Connection, end: MediaEnd) -> Result<MediaThread, Ended> {
    let MediaEnd { commands, events } = end;
    let (started, startup) = mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("media".into())
        .spawn(move || {
            // Until the startup is reported, how it ended goes to `spawn`, then to the events.
            let mut started = Some(started);
            let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
                let mut media = Media::connect(connection, events.clone())?;
                // Only a development build honours it; a release build warns once.
                media.state_mut().set_autopick(AutoPick::from_env());
                if let Some(started) = started.take() {
                    let _ = started.send(Ok((media.capabilities(), media.state().portal.batches() > 0)));
                }
                media.run(commands)
            }));
            let ended = match outcome {
                Ok(Ok(())) => return,
                Ok(Err(ended)) => ended,
                Err(panic) => Ended::Failed(format!("the media thread panicked: {}", panic_message(&*panic))),
            };
            match started {
                Some(started) => {
                    let _ = started.send(Err(ended));
                }
                // The D-Bus side may have ended first.
                None => {
                    let _ = events.send(ended.into());
                }
            }
        })
        .map_err(|err| Ended::Failed(format!("cannot start the media thread: {err}")))?;
    match startup.recv() {
        Ok(Ok((capabilities, first_environment_queued))) => Ok(MediaThread {
            capabilities,
            first_environment_queued,
            thread,
        }),
        Ok(Err(ended)) => {
            let _ = thread.join();
            Err(ended)
        }
        // Every way out of the thread reports; this is only for completeness.
        Err(_) => Err(Ended::Failed("the media thread ended without a word".into())),
    }
}

/// The message a panic was raised with.
fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(no message)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_eof_is_a_normal_end() {
        let io = |kind: ErrorKind| WaylandError::Io(std::io::Error::from(kind));
        assert_eq!(wayland_ended(io(ErrorKind::BrokenPipe)), Ended::Disconnected);
        assert_eq!(wayland_ended(io(ErrorKind::ConnectionReset)), Ended::Disconnected);
        assert!(matches!(
            wayland_ended(io(ErrorKind::PermissionDenied)),
            Ended::Failed(_)
        ));
        assert!(matches!(
            MediaEvent::from(Ended::Disconnected),
            MediaEvent::Disconnected
        ));
        assert!(matches!(
            MediaEvent::from(Ended::Failed("x".into())),
            MediaEvent::Fatal(reason) if reason == "x"
        ));
    }

    #[test]
    fn panic_messages() {
        let caught = |f: fn()| panic::catch_unwind(f).unwrap_err();
        let literal = caught(|| panic!("literal"));
        let formatted = caught(|| panic!("formatted {}", 42));
        let other = caught(|| std::panic::panic_any(7_u8));
        assert_eq!(panic_message(&*literal), "literal");
        assert_eq!(panic_message(&*formatted), "formatted 42");
        assert_eq!(panic_message(&*other), "(no message)");
    }
}
