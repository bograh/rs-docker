//! Client library behind the `rsd` CLI: an HTTP client for the rsdd unix socket and the
//! output formatting helpers. The daemon's root tests reuse it.
pub mod client;
pub mod format;
pub mod run;
pub mod tty;
