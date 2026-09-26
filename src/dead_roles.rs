//! Commits on a surface whose role object is gone.
//!
//! A `wl_surface` keeps its role for good, but the object of that role (`zwlr_layer_surface_v1`,
//! `ext_session_lock_surface_v1`) can be destroyed while the surface lives on. Smithay adds the
//! role's checks to the surface as pre-commit hooks when the object is made and never removes
//! them: after the object is gone they still run on every commit of the bare surface, and post
//! their errors on the dead object, which disconnects the client. Qt does exactly that when a
//! window with such a role closes: it destroys the role object, then attaches a null buffer and
//! commits the `wl_surface`. Every Quickshell overlay closing (the launcher, the clipboard picker,
//! the wallpaper picker), its polkit dialog and toasts, and the lock screen after an unlock would
//! kill the shell.
//!
//! So a hook that runs before the roles' own ones ([`Skarn::dead_role_pre_commit`], added by
//! `CompositorHandler::new_surface`, which Smithay calls before any role exists) disarms their
//! checks for such a commit, and one after the commit ([`Skarn::dead_role_post_commit`]) undoes
//! what the disarming changed:
//!
//! * **Layer surfaces.** Smithay resets the pending state to its defaults when the object is
//!   destroyed (size 0 × 0, no anchors), which its size check then refuses. The commit gets all
//!   four anchors, which passes the check, and the state is reset to the defaults again after it.
//!   The role counts as gone when Smithay's layer shell no longer lists a layer surface on it.
//! * **Lock surfaces.** The checks refuse a null buffer. The commit's null buffer is taken out
//!   before the checks and put in place after them, so the surface lets go of its buffer as the
//!   client asked. Smithay does not say whether a lock surface's object is alive, so the role
//!   counts as gone when the surface is no lock surface of the lock that holds the session
//!   ([`Skarn::lock_holds_surface`]), which also covers the commits right after an unlock,
//!   before Skarn has let the lock go. A real buffer is left alone: it goes through the checks
//!   (Qt's last frame after an unlock has the size of the last configure) and through explicit
//!   synchronisation, whose acquire point needs the buffer in the commit.

use std::cell::Cell;

use smithay::{
    reexports::wayland_server::{protocol::wl_surface::WlSurface, Resource},
    wayland::{
        compositor::{get_role, with_states, BufferAssignment, SurfaceAttributes},
        shell::wlr_layer::{Anchor, LayerSurfaceCachedState, LAYER_SURFACE_ROLE},
    },
};
use tracing::debug;

use crate::state::Skarn;

/// The role Smithay gives lock surfaces (its constant is private).
const LOCK_SURFACE_ROLE: &str = "ext_session_lock_surface_v1";

/// A role whose checks a commit must not run.
#[derive(Clone, Copy, Debug)]
enum DeadRole {
    Layer,
    Lock,
}

/// Stored in a lock surface's data map: the null buffer of a commit was taken out before the
/// lock surface's checks, and is put in place after the commit.
#[derive(Default)]
struct NullBufferTakenOut(Cell<bool>);

impl Skarn {
    /// Which role's checks a commit of `surface` must skip, if any: the surface has the role
    /// and its object is gone.
    fn dead_role(&self, surface: &WlSurface) -> Option<DeadRole> {
        match get_role(surface)? {
            LAYER_SURFACE_ROLE => {
                let alive = self
                    .layer_shell_state
                    .layer_surfaces()
                    .any(|layer| layer.wl_surface() == surface);
                (!alive).then_some(DeadRole::Layer)
            }
            LOCK_SURFACE_ROLE => (!self.lock_holds_surface(surface)).then_some(DeadRole::Lock),
            _ => None,
        }
    }

    /// Before the role's own pre-commit hooks: disarms their checks when the role's object is
    /// gone (see the [module docs](self)).
    pub fn dead_role_pre_commit(&mut self, surface: &WlSurface) {
        match self.dead_role(surface) {
            Some(DeadRole::Layer) => {
                debug!(surface = ?surface.id(), "a commit after its layer surface was destroyed");
                with_states(surface, |states| {
                    let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                    cached.pending().anchor = Anchor::all();
                });
            }
            Some(DeadRole::Lock) => with_states(surface, |states| {
                let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                let pending = attributes.pending();
                if !matches!(pending.buffer, Some(BufferAssignment::Removed)) {
                    return;
                }
                debug!(surface = ?surface.id(), "a null buffer for a lock surface that is not the lock's");
                pending.buffer = None;
                states.data_map.insert_if_missing(NullBufferTakenOut::default);
                if let Some(taken) = states.data_map.get::<NullBufferTakenOut>() {
                    taken.0.set(true);
                }
            }),
            None => {}
        }
    }

    /// After the commit was applied (before `CompositorHandler::commit`): undoes what
    /// [`Skarn::dead_role_pre_commit`] changed. A layer surface's state goes back to Smithay's
    /// defaults, as the destruction of its object left it; a lock surface's null buffer taken
    /// out becomes its current buffer assignment, releasing the buffer it had as a commit does.
    ///
    /// When an earlier commit of the surface was still waiting (for a fence) as this one came,
    /// the null buffer is put in place once that earlier commit is applied: the surface ends
    /// without a buffer all the same.
    pub fn dead_role_post_commit(&mut self, surface: &WlSurface) {
        match get_role(surface) {
            Some(LAYER_SURFACE_ROLE) if self.dead_role(surface).is_some() => with_states(surface, |states| {
                let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                *cached.pending() = LayerSurfaceCachedState::default();
                *cached.current() = LayerSurfaceCachedState::default();
            }),
            // Whether the lock still holds the surface or not: its null buffer was taken out.
            Some(LOCK_SURFACE_ROLE) => with_states(surface, |states| {
                let taken = states.data_map.get::<NullBufferTakenOut>();
                if !taken.is_some_and(|taken| taken.0.replace(false)) {
                    return;
                }
                let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                let current = attributes.current();
                if let Some(BufferAssignment::NewBuffer(old)) = current.buffer.replace(BufferAssignment::Removed) {
                    old.release();
                }
            }),
            _ => {}
        }
    }
}
