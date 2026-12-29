//! The terminal interface behind `tug tui`.
pub mod app;
pub mod logbuf;
pub mod tasks;
#[cfg(feature = "test-support")]
pub mod testing;
pub mod view;
