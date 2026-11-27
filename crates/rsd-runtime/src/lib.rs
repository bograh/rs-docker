//! Linux container primitives for rsd: the runtime spec, the shim wire formats (log records
//! and control protocol), cgroup v2, overlay rootfs mounts, and process launch via `clone3`.
//! Has no async runtime and no daemon knowledge; `rsd-shim` and `rsdd` both build on it.
pub mod caps;
pub mod cgroup;
pub mod environ;
pub mod error;
pub mod logfmt;
pub mod overlay;
pub mod proto;
pub mod spec;
pub mod sys;
pub mod user;

pub use error::{IoContext, Result, RuntimeError, SetupError, SetupErrorKind};
pub use spec::{BindMount, Cleanup, ExecSpec, NetworkMode, ProcessSpec, RuntimeSpec};
