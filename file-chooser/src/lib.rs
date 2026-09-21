//! skarn-file-chooser: the dialog behind xdg-desktop-portal-skarn's FileChooser.
//!
//! xdg-desktop-portal-skarn runs the `skarn-file-chooser` binary once per `OpenFile`,
//! `SaveFile` or `SaveFiles` call: it writes one JSON request to the binary's stdin and reads one
//! JSON response line from its stdout. This library is the part both sides share and the only
//! part the portal links: [`ipc`], the request and response types (the schema's one source of
//! truth), and [`uri`], the `file://` URIs the responses carry.
//!
//! It depends on serde alone, whatever features are enabled: the dialog itself (iced) lives in
//! the binary behind the default feature `ui`, which nothing here may name, so the portal's
//! `default-features = false` dependency links the same code in a workspace build that unifies
//! the features of both.
#![forbid(unsafe_code)]

pub mod ipc;
pub mod uri;
