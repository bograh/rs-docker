//! Wire types shared by the tug daemon, CLI and future UIs.
pub mod build;
pub mod container;
pub mod duration;
pub mod error;
pub mod image;
pub mod size;
pub mod stream;
pub mod system;
pub mod volume;

pub use error::{ApiError, ErrorCode};

/// Path prefix for every API route.
pub const API_VERSION: &str = "v1";
