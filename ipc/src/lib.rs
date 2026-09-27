//! The types of Skarn's IPC: the wire format, every request and reply, the action vocabulary
//! shared with `[binds]`, the object model, the event stream, error codes, capability classes,
//! socket discovery and a client-side replica of the state.
//!
//! The IPC is JSON Lines over a Unix stream socket at `$XDG_RUNTIME_DIR/skarn/<WAYLAND_DISPLAY>.sock`
//! (exported as `SKARN_SOCKET`). A client sends requests `{"id":…,"method":"…","params":{…}}`;
//! Skarn answers `{"id":…,"ok":{…}}` or `{"id":…,"error":{"code":"…","message":"…"}}` and, after a
//! `subscribe`, sends events `{"event":"…",…}` on the same connection. The design is
//! `docs/design/shell/02-ipc.md`, as amended by `docs/design/shell/00-contract.md`.
//!
//! This crate depends on nothing of Skarn: the server and every client use these same types, so
//! the two sides of the wire cannot drift. Compatibility within protocol major 1 is additive
//! (02 §5): clients ignore unknown fields, events and enum values (the `Unknown` variants), while
//! Skarn rejects unknown request fields, as its config rejects unknown keys.

pub mod action;
pub mod bind;
pub mod class;
#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "client")]
pub mod client;
pub mod error;
pub mod event;
pub mod model;
pub mod replica;
pub mod request;
pub mod socket;
pub mod wire;

use serde::{Deserialize, Serialize};

pub use action::{Action, ActionReply, OutputRef, WorkspaceRef};
pub use bind::{BindFlags, BindValue};
pub use class::{Class, ClassSet};
#[cfg(feature = "client")]
pub use client::{Client, ClientError, EventStream};
pub use error::{ErrorBody, ErrorCode};
pub use event::{Event, Topic, TopicSet};
pub use replica::Replica;
pub use request::{Method, Request};
pub use socket::{DiscoverError, discover};
pub use wire::{ClientMessage, LineBuffer, Reply, ReplyResult, RequestId, ServerMessage};

/// The protocol version this crate speaks. The minor grows with every release of Skarn that adds
/// anything to the wire; the major only for a breaking change (02 §5).
pub const PROTOCOL: ProtocolVersion = ProtocolVersion { major: 1, minor: 0 };

/// The ext_foreign_toplevel_handle_v1 identifier of the window (32 alphanumerics), the same string
/// `grim -T`, `lswt` and the portal see.
pub type WindowId = String;
/// `"3"` for numbered workspaces, `"special:<name>"` for special ones: a workspace reference
/// string (contract A4), stable across restarts.
pub type WorkspaceId = String;
/// The connector name: `"DP-1"`, `"HDMI-A-1"`.
pub type OutputName = String;
/// A layer surface, unique for the session.
pub type LayerId = u64;
/// A capture session (screencast, window capture), unique for the session.
pub type CaptureSessionId = u64;
/// `"config:<canonical chord>"`, `"client:<n>"`, `"portal:<app id>:<shortcut id>"`.
pub type BindId = String;

/// A protocol version, as `version` and `hello` report it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u32,
    pub minor: u32,
}
