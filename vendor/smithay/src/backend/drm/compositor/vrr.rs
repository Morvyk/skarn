// SKARN PATCH: keep a VRR change pending until a real commit succeeds. On NVIDIA,
// submit the transition only after its buffers are ready, as KWin's commit thread does.

use crate::backend::renderer::sync::{Interrupted, SyncPoint};

#[derive(Debug)]
pub(super) struct VrrCommitState {
    submitted: bool,
    wait_for_buffers: bool,
}

impl VrrCommitState {
    pub(super) fn new(submitted: bool, is_nvidia: bool) -> Self {
        Self { submitted, wait_for_buffers: is_nvidia }
    }

    pub(super) fn pending(&self, requested: bool) -> bool {
        self.submitted != requested
    }

    /// Returns whether the now-ready buffers should be submitted without in-fences.
    pub(super) fn prepare<'a>(
        &self,
        requested: bool,
        sync_points: impl IntoIterator<Item = &'a SyncPoint>,
    ) -> Result<bool, Interrupted> {
        let without_fences = self.wait_for_buffers && self.pending(requested);
        if without_fences {
            for sync in sync_points {
                if !sync.is_reached() {
                    sync.wait()?;
                }
            }
        }
        Ok(without_fences)
    }

    pub(super) fn committed(&mut self, requested: bool) {
        self.submitted = requested;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::renderer::sync::Fence;
    use std::{
        os::fd::OwnedFd,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[derive(Debug)]
    struct TestFence {
        ready: AtomicBool,
        waits: AtomicUsize,
        interrupted: AtomicBool,
    }

    impl Fence for TestFence {
        fn is_signaled(&self) -> bool {
            self.ready.load(Ordering::SeqCst)
        }

        fn wait(&self) -> Result<(), Interrupted> {
            self.waits.fetch_add(1, Ordering::SeqCst);
            if self.interrupted.load(Ordering::SeqCst) {
                return Err(Interrupted);
            }
            self.ready.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn is_exportable(&self) -> bool {
            true
        }

        fn export(&self) -> Option<OwnedFd> {
            None
        }
    }

    fn fence() -> SyncPoint {
        SyncPoint::from(TestFence {
            ready: AtomicBool::new(false),
            waits: AtomicUsize::new(0),
            interrupted: AtomicBool::new(false),
        })
    }

    #[test]
    fn transition_waits_for_every_buffer_and_survives_a_failed_commit() {
        let mut state = VrrCommitState::new(true, true);
        let primary = fence();
        let overlay = fence();
        assert!(state.prepare(false, [&primary, &overlay]).unwrap());
        assert!(primary.is_reached());
        assert!(overlay.is_reached());
        // Preparing (or a failed ioctl) must not acknowledge the transition. A retry may
        // contain a different buffer, whose fence must also be waited for.
        assert!(state.pending(false));
        let retry = fence();
        assert!(state.prepare(false, [&retry]).unwrap());
        assert!(retry.is_reached());
        state.committed(false);
        assert!(!state.pending(false));
        let normal_frame = fence();
        assert!(!state.prepare(false, [&normal_frame]).unwrap());
        assert!(!normal_frame.is_reached());
    }

    #[test]
    fn interrupted_wait_does_not_allow_the_transition() {
        let state = VrrCommitState::new(true, true);
        let sync = fence();
        let inner = sync.get::<TestFence>().unwrap();
        inner.interrupted.store(true, Ordering::SeqCst);
        assert_eq!(state.prepare(false, [&sync]), Err(Interrupted));
        assert!(state.pending(false));
        assert!(!sync.is_reached());
        inner.interrupted.store(false, Ordering::SeqCst);
        assert!(state.prepare(false, [&sync]).unwrap());
        assert!(sync.is_reached());
    }

    #[test]
    fn ordinary_frames_and_other_drivers_keep_asynchronous_fences() {
        for (submitted, requested, nvidia) in [(true, true, true), (true, false, false)] {
            let state = VrrCommitState::new(submitted, nvidia);
            let sync = fence();
            assert!(!state.prepare(requested, [&sync]).unwrap());
            assert_eq!(sync.get::<TestFence>().unwrap().waits.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn enabling_also_waits_and_ready_buffers_need_no_wait() {
        let state = VrrCommitState::new(false, true);
        let sync = fence();
        assert!(state.prepare(true, [&sync]).unwrap());
        assert!(state.prepare(true, [&sync]).unwrap());
        assert_eq!(sync.get::<TestFence>().unwrap().waits.load(Ordering::SeqCst), 1);
    }
}
