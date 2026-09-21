//! The dialog's model: plain data and pure logic, without iced, threads or I/O beyond a few
//! file probes, so it is tested without a window (04 §7.1).

pub mod entry;
pub mod filter;
pub mod format;
pub mod sort;
pub mod path;
