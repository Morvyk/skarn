//! Skarn's IPC (docs/design/shell/02-ipc.md): the server side of the `skarn-ipc` crate's wire.
//!
//! For now this is the action executor ([`actions`]), which `[binds]` use and the socket will:
//! one [`Skarn::run_action`](crate::state::Skarn::run_action) for every origin, so a bind and an
//! IPC request run the same code with the same checks. The socket, the model and the event
//! stream come with the packages after S1.IPC.2.

pub mod actions;

/// An asynchronous action's job, completed later with its reply (02 §9.5). The async arms (the
/// typist, X11 `kill-window`, `screenshot`) allocate it from the server's state (S1.IPC.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct JobId(pub u64);
