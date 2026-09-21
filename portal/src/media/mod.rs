//! The media thread: the Wayland connection to Skarn, the capture engine and PipeWire, on one
//! calloop loop.
//!
//! The D-Bus side never touches Wayland or PipeWire objects; it sends the media thread
//! commands and receives its events, both defined in [`api`]. The thread itself does not exist
//! yet: until it does, `main.rs` holds the Wayland connection on a stand-in.

pub mod api;
