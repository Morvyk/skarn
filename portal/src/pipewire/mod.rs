//! PipeWire on the media thread: its loop runs inside the media thread's calloop loop.
//!
//! A `pw_loop` is a poll set behind one epoll fd. The media thread enters the loop once, for
//! good, and has calloop watch that fd: when it is readable, one non-blocking iteration
//! dispatches whatever is ready. PipeWire's callbacks thus run on the media thread between the
//! Wayland handlers (streams do not ask for `RT_PROCESS`; PipeWire's realtime thread stays inside
//! libpipewire), and nothing is shared across threads. Entering once also makes the PipeWire
//! calls made outside an iteration, `trigger_process` from a Wayland handler for one, count as
//! calls from the loop's own thread, as in xdg-desktop-portal-wlr.
//!
//! The context and the connection to the PipeWire daemon are made when the first stream needs
//! them, so that a portal that never streams never talks to PipeWire. When the daemon goes away
//! (the core's `error` with `EPIPE`: PipeWire restarted or stopped), the connection is marked
//! gone; its owner ends every stream and drops it, and the next stream connects afresh.
//!
//! [`stream`] is the video source node of one cast, [`params`] and [`meta`] what it negotiates
//! and writes, [`formats`] the pixel formats it speaks of.

pub mod formats;
pub mod meta;
pub mod params;
pub mod stream;

use std::cell::Cell;
use std::io;
use std::os::fd::OwnedFd;
use std::rc::Rc;

use ::pipewire as pw;
use calloop::generic::Generic;
use calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use pw::properties::properties;

/// The PipeWire loop, entered by the thread that created it for as long as it lives, and the
/// connection to the daemon once a stream needed it. It is not `Send`: it lives and dies on
/// that thread.
pub struct PipeWire {
    loop_: pw::loop_::LoopRc,
    /// The daemon to connect to (`remote.name`: a socket name in the runtime directory or an
    /// absolute path); `None` for the environment's (`PIPEWIRE_REMOTE`, else `pipewire-0`).
    remote: Option<String>,
    connection: Option<Connection>,
}

/// The context and the core of one connection to the daemon, and whether the daemon went away.
struct Connection {
    /// Dropped first: it refers to the core.
    _listener: pw::core::Listener,
    core: pw::core::CoreRc,
    _context: pw::context::ContextRc,
    gone: Rc<Cell<bool>>,
}

impl std::fmt::Debug for PipeWire {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeWire").finish_non_exhaustive()
    }
}

impl PipeWire {
    /// Initialises libpipewire, creates the loop and enters it on this thread.
    pub fn new() -> Result<Self, pw::Error> {
        pw::init();
        let loop_ = pw::loop_::LoopRc::new(None)?;
        // SAFETY: left in `drop`, on this same thread since `LoopRc` is neither `Send` nor
        // `Sync`.
        unsafe { loop_.enter() };
        Ok(PipeWire {
            loop_,
            remote: None,
            connection: None,
        })
    }

    /// Makes the connections from now on go to the daemon `remote` (a socket name in the
    /// runtime directory, or an absolute path) instead of the environment's: the tests' private
    /// daemon.
    pub fn set_remote(&mut self, remote: Option<String>) {
        self.remote = remote;
    }

    /// The core of the connection to the daemon, connecting first if there is none or the
    /// daemon went away. Fails when the daemon cannot be reached.
    pub fn core(&mut self) -> Result<&pw::core::CoreRc, pw::Error> {
        if self.is_gone() {
            self.disconnect();
        }
        if self.connection.is_none() {
            self.connection = Some(self.connect()?);
        }
        Ok(&self.connection.as_ref().expect("connected above").core)
    }

    fn connect(&self) -> Result<Connection, pw::Error> {
        let context = pw::context::ContextRc::new(
            &self.loop_,
            Some(properties! {
                *pw::keys::APP_NAME => "xdg-desktop-portal-skarn",
            }),
        )?;
        let remote = self.remote.as_deref().map(|remote| {
            properties! {
                *pw::keys::REMOTE_NAME => remote,
            }
        });
        let core = context.connect_rc(remote)?;
        let gone = Rc::new(Cell::new(false));
        let listener = core
            .add_listener_local()
            .error({
                let gone = gone.clone();
                move |id, _seq, res, message| {
                    if id == pw::core::PW_ID_CORE && res == -rustix::io::Errno::PIPE.raw_os_error() {
                        tracing::warn!("the PipeWire daemon went away");
                        gone.set(true);
                    } else {
                        tracing::warn!("PipeWire reports an error on object {id}: {message} ({res})");
                    }
                }
            })
            .register();
        tracing::debug!("connected to PipeWire");
        Ok(Connection {
            _listener: listener,
            core,
            _context: context,
            gone,
        })
    }

    /// Whether the daemon of the connection went away: its streams are dead.
    pub fn is_gone(&self) -> bool {
        self.connection.as_ref().is_some_and(|connection| connection.gone.get())
    }

    /// Drops the connection. Its streams must be gone first.
    pub fn disconnect(&mut self) {
        if self.connection.take().is_some() {
            tracing::debug!("disconnected from PipeWire");
        }
    }

    /// The loop, for the context the first stream creates.
    pub fn loop_(&self) -> &pw::loop_::LoopRc {
        &self.loop_
    }

    /// Dispatches what is ready in the loop, without waiting.
    pub fn iterate(&self) {
        // SAFETY: the loop was entered in `new` on this thread and is left only when dropped.
        unsafe { self.loop_.iterate_unguarded(pw::loop_::Timeout::None) };
    }

    /// Watches the loop from `handle`'s loop: `dispatch` runs whenever PipeWire has work, and
    /// calls [`PipeWire::iterate`]. It gets the loop's data rather than this `PipeWire`, so that
    /// a PipeWire callback may reach the rest of the thread's state, and so that the source never
    /// iterates a loop that was left.
    pub fn insert<D: 'static>(
        &self,
        handle: &LoopHandle<'static, D>,
        mut dispatch: impl FnMut(&mut D) + 'static,
    ) -> io::Result<RegistrationToken> {
        // A duplicate: calloop owns what it polls, and the loop keeps its own.
        let fd: OwnedFd = self.loop_.fd().try_clone_to_owned()?;
        handle
            .insert_source(Generic::new(fd, Interest::READ, Mode::Level), move |_, _, data| {
                dispatch(data);
                Ok(PostAction::Continue)
            })
            .map_err(|err| io::Error::other(err.error))
    }
}

impl Drop for PipeWire {
    fn drop(&mut self) {
        // The connection goes before the loop it runs on is left.
        self.disconnect();
        // SAFETY: paired with the `enter` in `new`, on the same thread (`LoopRc` is not `Send`).
        unsafe { self.loop_.leave() };
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;
    use std::time::Duration;

    use super::*;

    /// What the test's calloop loop owns: the PipeWire loop and the dispatch count.
    struct Data {
        pipewire: PipeWire,
        dispatched: u32,
    }

    #[test]
    fn pipewire_work_wakes_the_calloop_loop() {
        let mut event_loop = calloop::EventLoop::<Data>::try_new().unwrap();
        let mut data = Data {
            pipewire: PipeWire::new().unwrap(),
            dispatched: 0,
        };
        data.pipewire
            .insert(&event_loop.handle(), |data: &mut Data| {
                data.dispatched += 1;
                data.pipewire.iterate();
            })
            .unwrap();

        // Idle: nothing to dispatch.
        event_loop.dispatch(Duration::ZERO, &mut data).unwrap();
        assert_eq!(data.dispatched, 0);

        // A PipeWire event source (what a stream's wakeups are) makes the loop's fd readable;
        // one calloop dispatch runs its callback.
        let fired = Rc::new(Cell::new(0));
        let loop_ = data.pipewire.loop_().clone();
        let event = loop_.add_event({
            let fired = fired.clone();
            move || fired.set(fired.get() + 1)
        });
        event.signal().into_result().unwrap();
        event_loop.dispatch(Duration::from_secs(5), &mut data).unwrap();
        assert_eq!(fired.get(), 1);
        assert!(data.dispatched >= 1);

        // The work is done: the fd is quiet again.
        let dispatched = data.dispatched;
        event_loop.dispatch(Duration::from_millis(50), &mut data).unwrap();
        assert_eq!(data.dispatched, dispatched);
        assert_eq!(fired.get(), 1);
    }
}
