//! Synchronisation primitives: the exported `sync_file` fence handed to Smithay and helpers
//! for polling sync fds.
//!
//! `Frame::finish` submits the frame with an exportable `VkFence` and immediately exports it
//! as a `SYNC_FD`. Exporting has *copy transference*, i.e. it resets the `VkFence`, so the only
//! things that may ever be waited on afterwards are the exported fd (this module) and the
//! renderer's timeline semaphore value.

use std::fmt;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::event::{PollFd, PollFlags, Timespec};
use smithay::backend::renderer::sync::{Fence, Interrupted};

/// A render-completion fence backed by an exported `sync_file` fd.
///
/// `DrmCompositor` calls [`Fence::export`] to obtain the fd it passes to KMS as `IN_FENCE_FD`,
/// so the compositor never blocks on the GPU.
pub struct VulkanFence {
    fd: OwnedFd,
}

impl VulkanFence {
    /// Wraps an exported sync_file fd.
    pub(super) fn new(fd: OwnedFd) -> Self {
        VulkanFence { fd }
    }

    /// The underlying sync_file fd.
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

impl fmt::Debug for VulkanFence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VulkanFence").field("fd", &self.fd).finish()
    }
}

/// Polls `fd` for readability (a signalled sync_file). `timeout == None` blocks.
pub(super) fn poll_sync_fd(fd: BorrowedFd<'_>, timeout: Option<Timespec>) -> io::Result<bool> {
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    let ready = rustix::event::poll(&mut fds, timeout.as_ref())?;
    if ready == 0 {
        return Ok(false);
    }
    let revents = fds[0].revents();
    // A sync_file becomes readable once signalled; an error state also unblocks waiters.
    Ok(revents.intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL))
}

impl Fence for VulkanFence {
    fn is_signaled(&self) -> bool {
        match poll_sync_fd(self.fd.as_fd(), Some(Timespec { tv_sec: 0, tv_nsec: 0 })) {
            Ok(signaled) => signaled,
            Err(err) => {
                tracing::warn!(?err, "polling sync_file failed, assuming signalled");
                true
            }
        }
    }

    fn wait(&self) -> Result<(), Interrupted> {
        match poll_sync_fd(self.fd.as_fd(), None) {
            Ok(_) => Ok(()),
            Err(err) if err.raw_os_error() == Some(rustix::io::Errno::INTR.raw_os_error()) => Err(Interrupted),
            Err(err) => {
                tracing::warn!(?err, "waiting on sync_file failed, treating as signalled");
                Ok(())
            }
        }
    }

    fn is_exportable(&self) -> bool {
        true
    }

    fn export(&self) -> Option<OwnedFd> {
        match self.fd.try_clone() {
            Ok(fd) => Some(fd),
            Err(err) => {
                tracing::warn!(?err, "failed to dup sync_file");
                None
            }
        }
    }
}
