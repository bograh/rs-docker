use std::io;

use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("invalid spec: {0}")]
    InvalidSpec(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("container is not running")]
    NotRunning,
    #[error("clone3 requires a single-threaded caller (run it from tug-shim)")]
    NotSingleThreaded,
    #[error("{0}")]
    Setup(SetupError),
    #[error("shim protocol: {0}")]
    Protocol(String),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl RuntimeError {
    /// The exit code `tug run`/`tug exec` reports for this failure, as Docker does: 127 or
    /// 126 when the command could not be executed, 125 for every other runtime error.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Setup(e) => e.exit_code(),
            _ => 125,
        }
    }
}

pub type Result<T, E = RuntimeError> = std::result::Result<T, E>;

/// Attach a description of the failed operation to an `io::Error`.
pub trait IoContext<T> {
    fn ctx(self, context: impl Into<String>) -> Result<T>;
}

impl<T> IoContext<T> for io::Result<T> {
    fn ctx(self, context: impl Into<String>) -> Result<T> {
        self.map_err(|source| RuntimeError::Io { context: context.into(), source })
    }
}

/// How a container (or exec) process failed before reaching its entrypoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupErrorKind {
    /// Namespace, mount, user or capability setup failed.
    Setup,
    /// The command does not exist (Docker exits 127).
    ExecNotFound,
    /// The command exists but cannot be executed (Docker exits 126).
    ExecPermission,
}

/// Sent by the container child over the sync pipe when setup or `execve` fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{step}: {message}")]
pub struct SetupError {
    pub kind: SetupErrorKind,
    pub step: String,
    pub errno: i32,
    pub message: String,
}

impl SetupError {
    pub fn new(step: impl Into<String>, err: &io::Error) -> Self {
        Self {
            kind: SetupErrorKind::Setup,
            step: step.into(),
            errno: err.raw_os_error().unwrap_or(0),
            message: err.to_string(),
        }
    }

    pub fn msg(step: impl Into<String>, message: impl Into<String>) -> Self {
        Self { kind: SetupErrorKind::Setup, step: step.into(), errno: 0, message: message.into() }
    }

    /// A failed `execve`, classified the way Docker reports it.
    pub fn exec(command: &str, err: &io::Error) -> Self {
        let errno = err.raw_os_error().unwrap_or(0);
        let kind = match errno {
            libc::ENOENT | libc::ENOTDIR => SetupErrorKind::ExecNotFound,
            libc::EACCES | libc::EPERM | libc::ENOEXEC | libc::EISDIR => SetupErrorKind::ExecPermission,
            _ => SetupErrorKind::Setup,
        };
        Self { kind, step: format!("exec {command}"), errno, message: err.to_string() }
    }

    /// `command` was not found in `$PATH`.
    pub fn not_found(command: &str) -> Self {
        Self {
            kind: SetupErrorKind::ExecNotFound,
            step: format!("exec {command}"),
            errno: libc::ENOENT,
            message: "executable file not found in $PATH".into(),
        }
    }

    /// The exit code `tug run` reports for this failure, as Docker does.
    pub fn exit_code(&self) -> i32 {
        match self.kind {
            SetupErrorKind::ExecNotFound => 127,
            SetupErrorKind::ExecPermission => 126,
            SetupErrorKind::Setup => 125,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_exec_errors_like_docker() {
        let enoent = io::Error::from_raw_os_error(libc::ENOENT);
        let eacces = io::Error::from_raw_os_error(libc::EACCES);
        let enoexec = io::Error::from_raw_os_error(libc::ENOEXEC);
        let einval = io::Error::from_raw_os_error(libc::EINVAL);
        assert_eq!(SetupError::exec("x", &enoent).exit_code(), 127);
        assert_eq!(SetupError::exec("x", &eacces).exit_code(), 126);
        assert_eq!(SetupError::exec("x", &enoexec).exit_code(), 126);
        assert_eq!(SetupError::exec("x", &einval).exit_code(), 125);
        assert_eq!(SetupError::not_found("x").exit_code(), 127);
        assert_eq!(SetupError::new("mount /proc", &einval).exit_code(), 125);
    }

    #[test]
    fn runtime_error_exit_codes() {
        let not_found = SetupError::not_found("x");
        assert_eq!(RuntimeError::Setup(not_found).exit_code(), 127);
        let perm = SetupError::exec("x", &io::Error::from_raw_os_error(libc::EACCES));
        assert_eq!(RuntimeError::Setup(perm).exit_code(), 126);
        let setup = SetupError::msg("mount /proc", "nope");
        assert_eq!(RuntimeError::Setup(setup).exit_code(), 125);
        for e in [
            RuntimeError::NotRunning,
            RuntimeError::InvalidSpec("x".into()),
            RuntimeError::Protocol("x".into()),
            RuntimeError::NotSingleThreaded,
            RuntimeError::Io { context: "x".into(), source: io::Error::from_raw_os_error(libc::ENOENT) },
        ] {
            assert_eq!(e.exit_code(), 125, "{e}");
        }
    }

    #[test]
    fn setup_error_roundtrips_through_json() {
        let e = SetupError::exec("/bin/nope", &io::Error::from_raw_os_error(libc::ENOENT));
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains(r#""kind":"exec_not_found""#), "{json}");
        let back: SetupError = serde_json::from_str(&json).unwrap();
        assert_eq!(back, e);
        assert_eq!(back.step, "exec /bin/nope");
        assert_eq!(back.errno, libc::ENOENT);
    }

    #[test]
    fn io_context_prefixes_message() {
        let r: io::Result<()> = Err(io::Error::from_raw_os_error(libc::EPERM));
        let e = r.ctx("mount /proc").unwrap_err();
        assert!(e.to_string().starts_with("mount /proc: "), "{e}");
    }
}
