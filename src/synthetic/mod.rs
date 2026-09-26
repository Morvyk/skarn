//! Synthetic input: key presses, pointer motion, buttons and scrolling that no person made on a
//! device of the seat.
//!
//! Every such event reaches the seat through the one seat pipeline of [`crate::input`]
//! ([`Skarn::keyboard_key`](crate::state::Skarn::keyboard_key) and the pointer functions beside
//! it), marked [`InputSource::Synthetic`](crate::input::InputSource::Synthetic) with the id of
//! the source that made it, so that binds, the dialogs' filter, popup grabs and focus changes
//! treat it as they treat a device's, and so that what differs is decided in one place: a
//! synthetic event is no user activity, switches no virtual terminal, reaches `[binds]` only when
//! asked and never reaches Skarn's dialogs (contract A8, A9; 02 §13).
//!
//! The IPC's core (its sources, the gate that closes while the session is locked or a dialog is
//! up, the keys and buttons each source holds, rates) is added here by S1.IPC.9 (02 §13.1–13.3).
//! [`keymap`] finds the keys that type a keysym in the seat's keymap, for the IPC's `key` action
//! and the headless test control socket.

pub mod keymap;

/// Identifies a producer of synthetic input (an IPC connection, a virtual keyboard or pointer,
/// Skarn's typist), as the IPC's core hands them out.
pub type SyntheticId = u32;
