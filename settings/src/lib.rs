//! The settings model and document engine, usable without a display or a compositor.
//!
//! Skarn's parser is the authority. This library owns the UI's field descriptions and
//! intentional edits; it never discovers sockets, runs commands or reads a default path.
//! The binary supplies those effects, and Skarn's dev tests check this schema against its
//! actual configuration types without linking iced.

#![forbid(unsafe_code)]

pub mod document;
pub mod model;
pub mod schema;

pub mod hardware_protocol;

pub mod geometry;
pub mod monitors;

pub mod rules;
