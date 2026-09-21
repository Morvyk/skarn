//! The compositor's own UI: dialogs Skarn draws itself instead of leaving them to a client, so
//! that no client can cover, imitate or answer them — the screencast picker and the global
//! shortcuts dialog xdg-desktop-portal-skarn asks for (see [`crate::portal`]).
//!
//! What the UI shows is drawn by
//! [`overlay_elements`](crate::backend::overlay::overlay_elements), in front of every client on
//! every output, and never appears in a screen capture. The dialogs take their fonts, text,
//! icons and glyphs from [`crate::decor`], so they follow `[decorations]`; the pointer shape
//! they want goes into [`Skarn::ui_cursor`](crate::state::Skarn::ui_cursor).
//!
//! The dialogs are built with a small retained widget kit ([`kit`]): a dialog lays itself out
//! into a display list, and a painter turns that into render elements that stay the same from
//! frame to frame, so an idle dialog costs nothing to redraw. Every string they show is in
//! [`strings`]. `skarn --ui-preview` ([`preview`]) renders sample dialogs offscreen, checks them
//! and writes them to PNGs, without KMS.

pub mod kit;
pub mod preview;
pub mod strings;

/// The compositor-drawn UI. It shows nothing yet.
#[derive(Debug, Default)]
pub struct Ui {}
