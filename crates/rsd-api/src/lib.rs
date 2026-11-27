//! Wire types shared by the rsd daemon, CLI and future UIs.
pub mod error;
pub mod image;

pub use error::{ApiError, ErrorCode};

/// Path prefix for every API route.
pub const API_VERSION: &str = "v1";
