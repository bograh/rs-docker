//! Linux container primitives for tug: the runtime spec, the shim wire formats (log records
//! and control protocol), cgroup v2, overlay rootfs mounts, and process launch via `clone3`.
//! Has no async runtime and no daemon knowledge; `tug-shim` and `tugd` both build on it.
pub mod caps;
pub mod cgroup;
pub mod devices;
pub mod environ;
pub mod error;
mod init;
pub mod logfmt;
pub mod logseg;
pub mod overlay;
pub mod process;
pub mod proto;
pub mod seccomp;
mod setup;
pub mod spec;
pub mod sys;
#[cfg(feature = "test-support")]
pub mod testing;
pub mod user;

pub use error::{IoContext, Result, RuntimeError, SetupError, SetupErrorKind};
pub use process::{ContainerIo, Process, WaitStatus, exec_in, spawn};
pub use spec::{BindMount, Cleanup, ExecSpec, LogLimits, NetworkMode, ProcessSpec, RuntimeSpec, SeccompMode};
