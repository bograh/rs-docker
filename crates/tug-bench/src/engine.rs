//! The container engines under test, driven through their CLIs.
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use crate::cmd::{self, BenchError, DEFAULT_TIMEOUT};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum EngineKind {
    Tug,
    Docker,
}

impl EngineKind {
    pub fn name(self) -> &'static str {
        match self {
            EngineKind::Tug => "tug",
            EngineKind::Docker => "docker",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Engine {
    pub kind: EngineKind,
    pub cli: PathBuf,
    pub env: Vec<(String, OsString)>,
}

impl Engine {
    /// Locate the CLI and check that `<cli> version` succeeds, which also needs the daemon.
    pub fn detect(
        kind: EngineKind,
        cli_override: Option<PathBuf>,
        tug_host: Option<String>,
    ) -> Result<Engine, BenchError> {
        let cli = match cli_override {
            Some(path) if is_executable(&path) => path,
            Some(path) => return Err(BenchError::NotFound(format!("{} is not an executable file", path.display()))),
            None => find_on_path(kind.name())
                .ok_or_else(|| BenchError::NotFound(format!("`{}` is not on PATH", kind.name())))?,
        };
        let env = match (kind, tug_host) {
            (EngineKind::Tug, Some(host)) => vec![("TUG_HOST".to_owned(), OsString::from(host))],
            _ => Vec::new(),
        };
        let engine = Engine { kind, cli, env };
        engine.cmd(&["version"], DEFAULT_TIMEOUT)?;
        Ok(engine)
    }

    pub fn name(&self) -> &'static str {
        self.kind.name()
    }

    pub fn cmd(&self, args: &[&str], timeout: Duration) -> Result<Output, BenchError> {
        cmd::run_cmd(self.cli.as_os_str(), args, &self.env_refs(), timeout)
    }

    pub fn cmd_timed(&self, args: &[&str], timeout: Duration) -> Result<(Duration, Output), BenchError> {
        cmd::run_timed(self.cli.as_os_str(), args, &self.env_refs(), timeout)
    }

    /// Time a command, counting its stdout bytes without keeping them.
    pub fn cmd_counted(&self, args: &[&str], timeout: Duration) -> Result<(Duration, u64), BenchError> {
        cmd::run_counted(self.cli.as_os_str(), args, &self.env_refs(), timeout)
    }

    /// `comm` names of the daemon processes and of the per-container shims.
    pub fn process_names(&self) -> (&'static [&'static str], &'static [&'static str]) {
        match self.kind {
            EngineKind::Tug => (&["tugd"], &["tug-shim"]),
            EngineKind::Docker => (&["dockerd", "containerd"], &["containerd-shim", "containerd-shim-runc-v2"]),
        }
    }

    fn env_refs(&self) -> Vec<(&str, &OsStr)> {
        self.env.iter().map(|(k, v)| (k.as_str(), v.as_os_str())).collect()
    }
}

fn is_executable(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(program)).find(|p| is_executable(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_reports_missing_and_failing_clis() {
        let missing = Engine::detect(EngineKind::Tug, Some("/nonexistent/tug".into()), None);
        assert!(matches!(missing, Err(BenchError::NotFound(_))));
        let failing = Engine::detect(EngineKind::Docker, find_on_path("false"), None);
        assert!(matches!(failing, Err(BenchError::Failed { .. })));
    }

    #[test]
    fn detect_passes_tug_host_to_tug_only() {
        let tug = Engine::detect(EngineKind::Tug, find_on_path("true"), Some("unix:///x".into())).unwrap();
        assert_eq!(tug.env, [("TUG_HOST".to_owned(), OsString::from("unix:///x"))]);
        let docker = Engine::detect(EngineKind::Docker, find_on_path("true"), Some("unix:///x".into())).unwrap();
        assert!(docker.env.is_empty());
    }
}
