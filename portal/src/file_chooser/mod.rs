//! FileChooser: `org.freedesktop.impl.portal.FileChooser`, which xdg-desktop-portal calls for an
//! application's `org.freedesktop.portal.FileChooser` (version 4).
//!
//! Each call, OpenFile, SaveFile or SaveFiles, runs the file chooser once: `skarn-file-chooser`,
//! found as D54 says (`$SKARN_FILE_CHOOSER`, next to the portal, or in Skarn's helper directory;
//! never in `PATH`), in a process of its own ([`child`]). It gets the call as one JSON request on
//! its stdin and answers with one JSON line on its stdout; [`convert`] has the mapping, and the
//! checks the answer goes through before it becomes the reply. The first complete line is the
//! answer: the method replies as soon as it arrives, and the chooser is reaped afterwards. A
//! chooser that ends without one, or with one that is no answer, is response 2.
//!
//! Skarn places the dialog over the requesting window. The portal hands it one end of a socket
//! pair as a dialog client (`MediaCommand::CreateDialogClient`), parented to the call's
//! `parent_window` and modal unless the application said otherwise, and waits up to a second
//! for the parent Skarn found, whose application id keys the chooser's memory for applications
//! without an id of their own. Only then does the chooser start, with the other end as its
//! Wayland connection. When the parent window goes away, Skarn says so
//! (`MediaEvent::DialogParentClosed`): the chooser is ended and the method answers 2, unless the
//! chooser had answered already. The dialog client is released once the chooser exited. A
//! Skarn without dialog clients (no `dialog_clients` capability), or none at all (`--dev`), gets
//! an unparented chooser that connects through `WAYLAND_DISPLAY`.
//!
//! Closing the request ends the chooser (SIGTERM to its process group, SIGKILL a second later)
//! and answers `(1, {})`, which the frontend discards. At most [`MAX_CHOOSERS`] run at once; a
//! call beyond them answers 2.
//!
//! The interface has no properties: the frontend asks a FileChooser backend for nothing but its
//! methods.

pub mod child;
pub mod convert;

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use rustix::process::Signal;
use skarn_file_chooser::ipc::{self, Request, RequestKind};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use zbus::message::Header;
use zbus::zvariant::OwnedObjectPath;
use zbus::{fdo, interface};

use crate::dbus::options::{self, Options, Reply, Response};
use crate::dbus::request::RequestGuard;
use crate::dbus::{PORTAL_PATH, PortalCore};
use crate::media::api::{MediaCommand, MediaGone, MediaHandle, OpId};
use crate::paths;
use child::{Chooser, Output};

/// The D-Bus name of the interface.
pub const INTERFACE: &str = "org.freedesktop.impl.portal.FileChooser";

/// The most choosers that run at once.
pub const MAX_CHOOSERS: usize = 16;

/// How long a call waits for Skarn to name the parent window before it runs the chooser
/// without its application id.
pub const PARENT_PATIENCE: Duration = Duration::from_secs(1);

/// The numbers of the dialog clients, which release them again.
static NEXT_DIALOG: AtomicU64 = AtomicU64::new(1);

/// What the calls share.
struct Choosers {
    media: MediaHandle,
    /// Skarn parents dialog clients (its `dialog_clients` capability).
    dialog_clients: bool,
    /// A permit for each chooser that runs.
    live: Arc<Semaphore>,
    /// The dialog clients whose chooser has not exited, and what tells their call that the
    /// parent window went away.
    parents: Mutex<HashMap<OpId, CancellationToken>>,
}

/// A dialog client handed to Skarn. Dropped (once its chooser exited, or when none started),
/// it is released.
struct DialogClient {
    choosers: Arc<Choosers>,
    id: OpId,
    /// Cancelled when Skarn reports that the parent window went away.
    parent_closed: CancellationToken,
}

impl Drop for DialogClient {
    fn drop(&mut self) {
        self.choosers.parents().remove(&self.id);
        // The media thread is gone when it cannot be told; it took the dialog client with it.
        let _ = self
            .choosers
            .media
            .send(MediaCommand::ReleaseDialogClient { id: self.id });
    }
}

/// How the wait for a chooser's answer ended.
enum Waited {
    /// The request was closed.
    Closed,
    /// The parent window went away.
    ParentClosed,
    Output(Output),
}

impl Choosers {
    fn parents(&self) -> MutexGuard<'_, HashMap<OpId, CancellationToken>> {
        self.parents.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs a chooser for `req` and answers with what the user chose, as checked; closing
    /// `request` ends it.
    async fn run(self: &Arc<Self>, mut req: Request, request: &RequestGuard) -> Reply {
        let Ok(permit) = self.live.clone().try_acquire_owned() else {
            tracing::warn!("{MAX_CHOOSERS} file choosers are open already: refusing another");
            return Response::Other.reply();
        };
        let Some(program) = paths::file_chooser() else {
            tracing::warn!(
                "{} is nowhere: not in ${}, next to the portal or in {}",
                paths::FILE_CHOOSER,
                paths::FILE_CHOOSER_ENV,
                paths::LIBEXECDIR
            );
            return Response::Other.reply();
        };
        let (dialog, socket) = if self.dialog_clients {
            match self.open_dialog(&mut req, request).await {
                Ok((dialog, socket)) => (Some(dialog), Some(socket)),
                Err(reply) => return reply,
            }
        } else {
            tracing::debug!("Skarn does not parent dialogs: the file chooser connects through WAYLAND_DISPLAY");
            (None, None)
        };
        let line = req.to_json_line();
        if line.len() > ipc::MAX_REQUEST_BYTES {
            tracing::warn!("a file chooser request of {} bytes is more than it reads", line.len());
            return Response::Other.reply();
        }
        let mut chooser = match Chooser::spawn(&program, line, socket) {
            Ok(chooser) => chooser,
            Err(err) => {
                tracing::warn!("cannot run {}: {err}", program.display());
                return Response::Other.reply();
            }
        };
        let pid = chooser.pid().as_raw_nonzero().get();
        tracing::debug!(pid, program = %program.display(), "the file chooser runs");
        let parent_closed = dialog.as_ref().map(|dialog| dialog.parent_closed.clone());
        let waited = tokio::select! {
            biased;
            () = request.cancelled() => Waited::Closed,
            () = cancelled(parent_closed.as_ref()) => Waited::ParentClosed,
            output = chooser.read_line() => Waited::Output(output),
        };
        let output = match waited {
            Waited::Closed => {
                tracing::info!(pid, "the request was closed: ending the file chooser");
                chooser.end().await;
                return Response::Cancelled.reply();
            }
            Waited::ParentClosed => {
                tracing::info!(pid, "the parent window went away: ending the file chooser");
                chooser.signal(Signal::TERM);
                // A line it wrote before the signal is its answer all the same: the first
                // complete line wins.
                let deadline = Instant::now() + child::KILL_DELAY;
                let output = tokio::time::timeout_at(deadline, chooser.read_line())
                    .await
                    .unwrap_or(Output::Eof);
                chooser.kill_at(deadline).await;
                return match output {
                    Output::Line(line) => {
                        tracing::debug!(pid, "the file chooser had answered before its parent went away");
                        answer(&req, &line)
                    }
                    _ => Response::Other.reply(),
                };
            }
            Waited::Output(output) => output,
        };
        match output {
            Output::Line(line) => {
                // It exits by itself; its dialog client and its permit go when it did.
                tokio::spawn(reap(chooser, dialog, permit));
                answer(&req, &line)
            }
            Output::Eof => {
                let status = chooser.exit_within(child::EXIT_GRACE).await;
                tracing::warn!(pid, "the file chooser ended without an answer: {}", describe(status));
                Response::Other.reply()
            }
            Output::TooLong => {
                tracing::warn!(
                    pid,
                    "the file chooser wrote more than {} bytes of no answer",
                    child::MAX_OUTPUT
                );
                chooser.end().await;
                Response::Other.reply()
            }
            Output::Failed(err) => {
                tracing::warn!(pid, "cannot read the file chooser's answer: {err}");
                chooser.end().await;
                Response::Other.reply()
            }
        }
    }

    /// Hands Skarn a dialog client for `req`'s parent window and waits, [`PARENT_PATIENCE`] at
    /// most, for the parent it found, whose application id goes into `req`. Returns the dialog
    /// client and the chooser's end of its socket, or the reply when the call ends here: the
    /// request was closed (1), the parent window went away, or there is no media thread (2).
    async fn open_dialog(
        self: &Arc<Self>,
        req: &mut Request,
        request: &RequestGuard,
    ) -> Result<(DialogClient, OwnedFd), Reply> {
        let (skarn_end, chooser_end) = UnixStream::pair().map_err(|err| {
            tracing::warn!("cannot create a socket pair for the file chooser: {err}");
            Response::Other.reply()
        })?;
        let id = NEXT_DIALOG.fetch_add(1, Ordering::Relaxed);
        let parent_closed = CancellationToken::new();
        // Known before Skarn hears of it, so that a parent that goes away at once is not missed.
        self.parents().insert(id, parent_closed.clone());
        let dialog = DialogClient {
            choosers: self.clone(),
            id,
            parent_closed,
        };
        let (reply, answer) = oneshot::channel();
        let command = MediaCommand::CreateDialogClient {
            id,
            socket: skarn_end.into(),
            parent_window: req.parent_window.clone(),
            modal: convert::modal(req),
            reply,
        };
        if self.media.send(command).is_err() {
            tracing::warn!("no file chooser: {MediaGone}");
            return Err(Response::Other.reply());
        }
        let parent = tokio::select! {
            biased;
            () = request.cancelled() => return Err(Response::Cancelled.reply()),
            () = dialog.parent_closed.cancelled() => {
                tracing::info!(dialog = id, "the parent window went away before the file chooser started");
                return Err(Response::Other.reply());
            }
            parent = tokio::time::timeout(PARENT_PATIENCE, answer) => parent,
        };
        match parent {
            Ok(Ok(parent)) => {
                tracing::debug!(
                    dialog = id,
                    found = parent.found,
                    parent_app_id = parent.app_id,
                    "Skarn resolved the parent window"
                );
                if !parent.app_id.is_empty() {
                    req.context.parent_app_id = Some(parent.app_id);
                }
            }
            Ok(Err(_)) => {
                tracing::warn!("no file chooser: {MediaGone}");
                return Err(Response::Other.reply());
            }
            Err(_) => tracing::warn!(
                dialog = id,
                "Skarn did not name the parent window within {PARENT_PATIENCE:?}: running the file chooser anyway"
            ),
        }
        Ok((dialog, chooser_end.into()))
    }
}

/// Resolves once `token` is cancelled; never without one.
async fn cancelled(token: Option<&CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// The reply that the chooser's answer `line` stands for.
fn answer(request: &Request, line: &[u8]) -> Reply {
    match ipc::Response::from_json(line) {
        Ok(response) => convert::reply(request, &response),
        Err(err) => {
            tracing::warn!("the file chooser answered with something that is no response: {err}");
            Response::Other.reply()
        }
    }
}

/// Waits for a chooser that answered to exit; its dialog client and its place among the
/// [`MAX_CHOOSERS`] go with it.
async fn reap(mut chooser: Chooser, dialog: Option<DialogClient>, permit: OwnedSemaphorePermit) {
    let status = chooser.exit_within(child::EXIT_GRACE).await;
    let pid = chooser.pid().as_raw_nonzero().get();
    tracing::debug!(pid, "the file chooser exited: {}", describe(status));
    drop(dialog);
    drop(permit);
}

/// How a chooser exited, for the log.
fn describe(status: Option<ExitStatus>) -> String {
    status.map_or_else(|| "unknown".to_owned(), |status| status.to_string())
}

/// The FileChooser interface at the portal's path.
pub struct FileChooser {
    /// Weak: the object server holds this object, and the core holds the connection that holds
    /// the object server.
    core: Weak<PortalCore>,
    choosers: Arc<Choosers>,
}

impl FileChooser {
    /// The interface of `core`, parenting its dialogs through Skarn when Skarn can.
    pub fn new(core: &Arc<PortalCore>) -> Self {
        let choosers = Choosers {
            media: core.media().clone(),
            dialog_clients: core.capabilities().dialog_clients,
            live: Arc::new(Semaphore::new(MAX_CHOOSERS)),
            parents: Mutex::new(HashMap::new()),
        };
        FileChooser {
            core: Arc::downgrade(core),
            choosers: Arc::new(choosers),
        }
    }

    /// The core, while the portal runs.
    fn core(&self) -> fdo::Result<Arc<PortalCore>> {
        self.core
            .upgrade()
            .ok_or_else(|| fdo::Error::Failed("the portal is shutting down".into()))
    }

    /// Runs one call of `kind` in its Request object at `handle`.
    #[allow(clippy::too_many_arguments)]
    async fn call(
        &self,
        hdr: &Header<'_>,
        kind: RequestKind,
        handle: &OwnedObjectPath,
        app_id: &str,
        parent_window: &str,
        title: &str,
        options: &Options,
    ) -> fdo::Result<Reply> {
        let core = self.core()?;
        core.check_sender(hdr)?;
        let request = core.export_request(handle, None).await?;
        let call = convert::Call {
            handle: handle.as_str(),
            app_id,
            parent_window: options::parent_window(parent_window),
            title,
        };
        let req = convert::request(kind, call, options);
        tracing::info!(%handle, app_id, "{}: asking the user", req.kind.as_str());
        tracing::debug!(%handle, title, "{:?}", req.options);
        let reply = self.choosers.run(req, &request).await;
        tracing::info!(%handle, app_id, response = reply.0, "the file chooser answered");
        request.finish().await;
        Ok(reply)
    }
}

#[interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl FileChooser {
    /// Asks the user for files, or folders, to open.
    #[zbus(out_args("response", "results"))]
    async fn open_file(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Options,
    ) -> fdo::Result<Reply> {
        self.call(
            &hdr,
            RequestKind::OpenFile,
            &handle,
            &app_id,
            &parent_window,
            &title,
            &options,
        )
        .await
    }

    /// Asks the user where to save a file.
    #[zbus(out_args("response", "results"))]
    async fn save_file(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Options,
    ) -> fdo::Result<Reply> {
        self.call(
            &hdr,
            RequestKind::SaveFile,
            &handle,
            &app_id,
            &parent_window,
            &title,
            &options,
        )
        .await
    }

    /// Asks the user for a folder to save files in, under the names given.
    #[zbus(out_args("response", "results"))]
    async fn save_files(
        &self,
        #[zbus(header)] hdr: Header<'_>,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Options,
    ) -> fdo::Result<Reply> {
        self.call(
            &hdr,
            RequestKind::SaveFiles,
            &handle,
            &app_id,
            &parent_window,
            &title,
            &options,
        )
        .await
    }
}

/// Skarn reports that the parent window of dialog client `id` went away: its chooser ends, and
/// its call answers 2 unless the chooser answered first.
pub async fn parent_closed(core: &PortalCore, id: OpId) {
    let Ok(interface) = core
        .connection()
        .object_server()
        .interface::<_, FileChooser>(PORTAL_PATH)
        .await
    else {
        tracing::debug!(
            dialog = id,
            "FileChooser is not served: dropping the parent's going away"
        );
        return;
    };
    let choosers = interface.get().await.choosers.clone();
    let parent_closed = choosers.parents().get(&id).cloned();
    match parent_closed {
        Some(parent_closed) => parent_closed.cancel(),
        None => tracing::debug!(dialog = id, "the parent of a finished file chooser went away"),
    }
}
