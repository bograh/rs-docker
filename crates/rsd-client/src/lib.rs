//! Client library for rsd: an HTTP client for the rsdd unix socket and the output
//! formatting helpers. It serves the `rsd` CLI, the TUI and the daemon's tests.
pub mod client;
pub mod format;
pub mod run;
pub mod tty;
