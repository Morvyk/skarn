//! The helpers' end of a link on tokio (01 §4.4): the socket in an `AsyncFd`, a reader task that
//! reassembles and decodes into a channel, and a writer task that drains a bounded channel of
//! outgoing messages. The writer waits for the socket to become writable, so a Skarn that is busy
//! pushes back on the helper's publisher (which coalesces while it waits, 01 §7.2) instead of
//! letting memory grow; the reader waits for its channel, so a helper that is busy stops reading.

use std::fmt;
use std::marker::PhantomData;
use std::os::fd::OwnedFd;
use std::sync::Arc;

use rustix::io::Errno;
use rustix::net::{RecvFlags, SendFlags};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::wire::{self, Received, Receiver, WireError, WireMessage};

/// Messages each direction buffers before the reader stops reading or `send` waits.
const CHANNEL: usize = 64;

/// A message to send and its fds.
pub struct Outgoing<T> {
    pub msg: T,
    pub fds: Vec<OwnedFd>,
}

impl<T> Outgoing<T> {
    /// A message without fds.
    pub fn new(msg: T) -> Self {
        Outgoing { msg, fds: Vec::new() }
    }
}

impl<T: fmt::Debug> fmt::Debug for Outgoing<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Outgoing")
            .field("msg", &self.msg)
            .field("fds", &self.fds.len())
            .finish()
    }
}

/// A received message and its fds (already checked against what its type declares).
pub struct Incoming<T> {
    pub msg: T,
    pub fds: Vec<OwnedFd>,
}

impl<T: fmt::Debug> fmt::Debug for Incoming<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Incoming")
            .field("msg", &self.msg)
            .field("fds", &self.fds.len())
            .finish()
    }
}

/// One end of a link on a tokio runtime: receives `In`, sends `Out`. Dropping it stops both tasks
/// and closes the socket.
pub struct AsyncLink<In, Out> {
    incoming: mpsc::Receiver<Result<Incoming<In>, WireError>>,
    outgoing: mpsc::Sender<Outgoing<Out>>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
    _types: PhantomData<fn(Out) -> In>,
}

impl<In, Out> fmt::Debug for AsyncLink<In, Out> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncLink").finish_non_exhaustive()
    }
}

impl<In, Out> AsyncLink<In, Out>
where
    In: WireMessage + Send + 'static,
    Out: WireMessage + Send + 'static,
{
    /// Takes the link's socket (made non-blocking here) and starts the reader and writer tasks
    /// on the current runtime. Must be called within a tokio runtime with IO enabled.
    pub fn new(socket: OwnedFd) -> std::io::Result<Self> {
        rustix::io::ioctl_fionbio(&socket, true)?;
        let socket = Arc::new(AsyncFd::new(socket)?);
        let (incoming_tx, incoming) = mpsc::channel(CHANNEL);
        let (outgoing, outgoing_rx) = mpsc::channel(CHANNEL);
        // The writer reports its errors on the same channel, through a weak handle: the channel
        // closes (and `recv` says `None`) as soon as the reader has ended.
        let writer = tokio::spawn(write_loop::<In, Out>(
            socket.clone(),
            outgoing_rx,
            incoming_tx.downgrade(),
        ));
        let reader = tokio::spawn(read_loop::<In>(socket, incoming_tx));
        Ok(AsyncLink {
            incoming,
            outgoing,
            reader,
            writer,
            _types: PhantomData,
        })
    }

    /// The next message. `None` once the other end has closed the link (or after an error was
    /// returned): the helper then ends (01 §3.2, exit 0 on EOF).
    pub async fn recv(&mut self) -> Option<Result<Incoming<In>, WireError>> {
        self.incoming.recv().await
    }

    /// Queues a message, waiting while the queue is full. Fails only when the link is gone; the
    /// reason, if any, comes from [`AsyncLink::recv`].
    pub async fn send(&self, msg: Out, fds: Vec<OwnedFd>) -> Result<(), Outgoing<Out>> {
        self.outgoing.send(Outgoing { msg, fds }).await.map_err(|err| err.0)
    }

    /// A handle for other tasks to send with (the publisher, the services).
    pub fn sender(&self) -> mpsc::Sender<Outgoing<Out>> {
        self.outgoing.clone()
    }
}

impl<In, Out> Drop for AsyncLink<In, Out> {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

async fn read_loop<In: WireMessage>(socket: Arc<AsyncFd<OwnedFd>>, tx: mpsc::Sender<Result<Incoming<In>, WireError>>) {
    let mut rx = Receiver::new();
    loop {
        let mut guard = match socket.readable().await {
            Ok(guard) => guard,
            Err(err) => {
                let errno = Errno::from_io_error(&err).unwrap_or(Errno::IO);
                let _ = tx.send(Err(WireError::Io(errno))).await;
                return;
            }
        };
        let item = match rx.recv(socket.get_ref(), RecvFlags::DONTWAIT) {
            Ok(Received::Message(message)) => wire::decode_message::<In>(message).map(|(msg, fds)| {
                tracing::trace!(kind = msg.kind(), fds = fds.len(), "link: received");
                Incoming { msg, fds }
            }),
            Ok(Received::Partial { .. }) => continue,
            Ok(Received::WouldBlock) => {
                guard.clear_ready();
                continue;
            }
            Ok(Received::Closed) => return,
            Err(err) => Err(err),
        };
        let failed = item.is_err();
        if tx.send(item).await.is_err() || failed {
            return;
        }
    }
}

async fn write_loop<In: WireMessage, Out: WireMessage>(
    socket: Arc<AsyncFd<OwnedFd>>,
    mut outgoing: mpsc::Receiver<Outgoing<Out>>,
    errors: mpsc::WeakSender<Result<Incoming<In>, WireError>>,
) {
    let report = async |err: WireError| {
        if let Some(errors) = errors.upgrade() {
            let _ = errors.send(Err(err)).await;
        }
    };
    while let Some(Outgoing { msg, fds }) = outgoing.recv().await {
        tracing::trace!(kind = msg.kind(), fds = fds.len(), "link: sending");
        let frames = match wire::encode_message(&msg, fds) {
            Ok(frames) => frames,
            Err(err) => {
                report(err).await;
                return;
            }
        };
        drop(msg);
        for frame in &frames {
            loop {
                let mut guard = match socket.writable().await {
                    Ok(guard) => guard,
                    Err(err) => {
                        report(WireError::Io(Errno::from_io_error(&err).unwrap_or(Errno::IO))).await;
                        return;
                    }
                };
                match wire::send_frame(socket.get_ref(), frame, SendFlags::DONTWAIT) {
                    Ok(()) => break,
                    Err(Errno::AGAIN) => guard.clear_ready(),
                    Err(errno) => {
                        report(WireError::Io(errno)).await;
                        return;
                    }
                }
            }
        }
    }
}
