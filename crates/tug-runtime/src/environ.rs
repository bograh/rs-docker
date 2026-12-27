//! Process environment and executable lookup for container processes.
use std::fs;
use std::path::{Path, PathBuf};

use crate::error::SetupError;
use crate::spec::DEFAULT_PATH;

fn key(entry: &str) -> &str {
    entry.split_once('=').map_or(entry, |(k, _)| k)
}

/// `base` overridden by `overrides`: later entries replace earlier ones with the same key,
/// keeping the position of the first occurrence. Entries without `=` are dropped.
pub fn merge_env(base: &[String], overrides: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(base.len() + overrides.len());
    for e in base.iter().chain(overrides).filter(|e| e.contains('=')) {
        match out.iter_mut().find(|x| key(x) == key(e)) {
            Some(slot) => *slot = e.clone(),
            None => out.push(e.clone()),
        }
    }
    out
}

/// Deduplicate `env` and add Docker's defaults when missing: `PATH`, `HOSTNAME`, `HOME`,
/// and `TERM=xterm` for TTY processes.
pub fn finalize_env(env: &[String], hostname: &str, home: &str, tty: bool) -> Vec<String> {
    let mut out = merge_env(env, &[]);
    let has = |out: &[String], k: &str| out.iter().any(|e| key(e) == k);
    if !has(&out, "PATH") {
        out.push(format!("PATH={DEFAULT_PATH}"));
    }
    if !hostname.is_empty() && !has(&out, "HOSTNAME") {
        out.push(format!("HOSTNAME={hostname}"));
    }
    if !has(&out, "HOME") {
        out.push(format!("HOME={home}"));
    }
    if tty && !has(&out, "TERM") {
        out.push("TERM=xterm".into());
    }
    out
}

/// The `PATH` value of `env`, or Docker's default.
pub fn path_var(env: &[String]) -> &str {
    env.iter().rev().find_map(|e| e.strip_prefix("PATH=")).unwrap_or(DEFAULT_PATH)
}

/// Resolve `arg0` like `execvp`: names containing `/` are used as-is; others are searched
/// in `path_var` for a regular file. Execute permission is left to `execve` (→ 126).
pub fn find_executable(arg0: &str, path_var: &str) -> Result<PathBuf, SetupError> {
    if arg0.contains('/') {
        return Ok(PathBuf::from(arg0));
    }
    for dir in path_var.split(':') {
        let dir = if dir.is_empty() { "." } else { dir };
        let candidate = Path::new(dir).join(arg0);
        if fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
            return Ok(candidate);
        }
    }
    Err(SetupError::not_found(arg0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn merge_overrides_in_place() {
        let merged = merge_env(&v(&["A=1", "B=2", "A=3"]), &v(&["B=x", "C=4"]));
        assert_eq!(merged, v(&["A=3", "B=x", "C=4"]));
    }

    #[test]
    fn merge_drops_entries_without_equals() {
        assert_eq!(merge_env(&v(&["A=1", "JUNK"]), &v(&["OTHER", "B="])), v(&["A=1", "B="]));
        assert_eq!(finalize_env(&v(&["JUNK"]), "", "/", false), v(&[&format!("PATH={DEFAULT_PATH}"), "HOME=/"]));
    }

    #[test]
    fn finalize_adds_defaults_only_when_missing() {
        let env = finalize_env(&v(&["FOO=1"]), "box", "/root", true);
        assert_eq!(env, v(&["FOO=1", &format!("PATH={DEFAULT_PATH}"), "HOSTNAME=box", "HOME=/root", "TERM=xterm"]));
        let env = finalize_env(&v(&["PATH=/bin", "HOME=/h", "HOSTNAME=x", "TERM=vt100"]), "box", "/root", true);
        assert_eq!(env, v(&["PATH=/bin", "HOME=/h", "HOSTNAME=x", "TERM=vt100"]));
        assert!(
            !finalize_env(&[], "", "/", false).iter().any(|e| e.starts_with("TERM=") || e.starts_with("HOSTNAME="))
        );
    }

    #[test]
    fn path_var_defaults() {
        assert_eq!(path_var(&v(&["A=1"])), DEFAULT_PATH);
        assert_eq!(path_var(&v(&["PATH=/a", "PATH=/b"])), "/b");
    }

    #[test]
    fn finds_executables_in_path() {
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::write(bin.join("tool"), "").unwrap();
        fs::create_dir(bin.join("adir")).unwrap();
        let path = format!("/nonexistent:{}", bin.display());
        assert_eq!(find_executable("tool", &path).unwrap(), bin.join("tool"));
        assert_eq!(find_executable("/abs/x", &path).unwrap(), PathBuf::from("/abs/x"));
        assert_eq!(find_executable("adir", &path).unwrap_err().exit_code(), 127);
        assert_eq!(find_executable("missing", &path).unwrap_err().exit_code(), 127);
    }
}
