//! cgroup v2: one leaf per container under a parent (`/sys/fs/cgroup/rsd` in production)
//! whose `cgroup.subtree_control` enables the controllers rsd limits.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{IoContext, Result, RuntimeError};

pub const DEFAULT_PARENT: &str = "/sys/fs/cgroup/rsd";
const WANTED_CONTROLLERS: [&str; 4] = ["cpu", "io", "memory", "pids"];
const CPU_PERIOD_US: u64 = 100_000;

/// Resource limits from `-m`, `--cpus` and `--pids-limit`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub memory_bytes: Option<u64>,
    pub cpus: Option<f64>,
    pub pids: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CgroupStats {
    pub memory_current: u64,
    /// `inactive_file` from `memory.stat` (page cache the kernel can reclaim); 0 when missing.
    pub memory_inactive_file: u64,
    /// `None` when unlimited.
    pub memory_max: Option<u64>,
    pub oom_kills: u64,
    pub cpu_usage_usec: u64,
    pub pids_current: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
}

/// Cgroup file value for a limit; 0 means unlimited (as in Docker).
fn limit_value(v: u64) -> String {
    if v == 0 { "max".to_string() } else { v.to_string() }
}

/// `cpu.max` contents for a `--cpus` value: quota over a 100 ms period (minimum 1 ms).
pub fn cpu_max(cpus: f64) -> Result<String> {
    if !cpus.is_finite() || cpus <= 0.0 {
        return Err(RuntimeError::InvalidSpec(format!("invalid --cpus value {cpus}")));
    }
    let quota = ((cpus * CPU_PERIOD_US as f64).round() as u64).max(1000);
    Ok(format!("{quota} {CPU_PERIOD_US}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cgroup {
    path: PathBuf,
}

impl Cgroup {
    /// Create `<parent>/<id>` with `limits`, enabling controllers on `parent` first.
    pub fn create(parent: &Path, id: &str, limits: &Limits) -> Result<Self> {
        if id.is_empty() || id.contains('/') || id == "." || id == ".." {
            return Err(RuntimeError::InvalidSpec(format!("invalid cgroup name {id:?}")));
        }
        ensure_parent(parent)?;
        let path = parent.join(id);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(RuntimeError::InvalidSpec(format!("cgroup {} already exists", path.display())));
            }
            Err(e) => return Err(e).ctx(format!("create {}", path.display())),
        }
        let cg = Self { path };
        if let Err(e) = cg.apply(limits) {
            let _ = fs::remove_dir(&cg.path);
            return Err(e);
        }
        Ok(cg)
    }

    /// Refer to an existing cgroup directory.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write the limits that are set. Swap is capped at the memory limit, which (as in
    /// Docker) allows as much swap again as memory.
    pub fn apply(&self, limits: &Limits) -> Result<()> {
        if let Some(m) = limits.memory_bytes {
            self.write("memory.max", &limit_value(m))?;
            if self.path.join("memory.swap.max").exists() {
                self.write("memory.swap.max", &limit_value(m))?;
            }
        }
        if let Some(c) = limits.cpus {
            self.write("cpu.max", &cpu_max(c)?)?;
        }
        if let Some(p) = limits.pids {
            self.write("pids.max", &limit_value(p))?;
        }
        Ok(())
    }

    pub fn stats(&self) -> Result<CgroupStats> {
        let (io_read_bytes, io_write_bytes) = parse_io_stat(&self.read_optional("io.stat")?);
        Ok(CgroupStats {
            memory_current: parse_u64(&self.read_optional("memory.current")?),
            memory_inactive_file: flat_keyed(&self.read_optional("memory.stat")?, "inactive_file"),
            memory_max: parse_max(&self.read_optional("memory.max")?),
            oom_kills: flat_keyed(&self.read_optional("memory.events")?, "oom_kill"),
            cpu_usage_usec: flat_keyed(&self.read_optional("cpu.stat")?, "usage_usec"),
            pids_current: parse_u64(&self.read_optional("pids.current")?),
            io_read_bytes,
            io_write_bytes,
        })
    }

    /// Whether the kernel OOM-killed any process in this cgroup. Must be called before
    /// `remove()`, which deletes the counters.
    pub fn oom_killed(&self) -> bool {
        self.read("memory.events").map(|t| flat_keyed(&t, "oom_kill") > 0).unwrap_or(false)
    }

    /// SIGKILL every process in the cgroup and its descendants, then remove the descendant
    /// directories bottom-up and the cgroup itself. Missing cgroups are fine.
    pub fn remove(&self) -> Result<()> {
        match fs::symlink_metadata(&self.path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).ctx(format!("stat {}", self.path.display())),
        }
        // cgroup.kill (Linux 5.14+) kills the whole subtree atomically.
        match fs::write(self.path.join("cgroup.kill"), "1") {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !self.path.exists() {
                    return Ok(());
                }
                kill_procs(&self.path)?;
            }
            Err(e) => return Err(e).ctx(format!("kill {}", self.path.display())),
        }
        remove_tree(&self.path)
    }

    fn write(&self, file: &str, value: &str) -> Result<()> {
        fs::write(self.path.join(file), value).ctx(format!("write {} to {}/{file}", value, self.path.display()))
    }

    fn read(&self, file: &str) -> Result<String> {
        fs::read_to_string(self.path.join(file)).ctx(format!("read {}/{file}", self.path.display()))
    }

    fn read_optional(&self, file: &str) -> Result<String> {
        match fs::read_to_string(self.path.join(file)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            r => r.ctx(format!("read {}/{file}", self.path.display())),
        }
    }
}

/// Create `parent` and enable the wanted controllers it has available for its children.
fn ensure_parent(parent: &Path) -> Result<()> {
    fs::create_dir_all(parent).ctx(format!("create {}", parent.display()))?;
    let available = fs::read_to_string(parent.join("cgroup.controllers"))
        .ctx(format!("read {}/cgroup.controllers", parent.display()))?;
    let enabled = fs::read_to_string(parent.join("cgroup.subtree_control"))
        .ctx(format!("read {}/cgroup.subtree_control", parent.display()))?;
    let has = |text: &str, c: &str| text.split_whitespace().any(|w| w == c);
    let missing: Vec<String> = WANTED_CONTROLLERS
        .iter()
        .filter(|c| has(&available, c) && !has(&enabled, c))
        .map(|c| format!("+{c}"))
        .collect();
    if !missing.is_empty() {
        fs::write(parent.join("cgroup.subtree_control"), missing.join(" "))
            .ctx(format!("enable controllers on {}", parent.display()))?;
    }
    Ok(())
}

/// SIGKILL every pid listed in `cgroup.procs` of `dir` and all its descendants (fallback
/// for kernels without `cgroup.kill`).
fn kill_procs(dir: &Path) -> Result<()> {
    match fs::read_to_string(dir.join("cgroup.procs")) {
        Ok(text) => {
            for pid in text.lines().filter_map(|l| l.trim().parse::<libc::pid_t>().ok()) {
                // SAFETY: kill(2) takes plain integers and touches no memory.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).ctx(format!("read {}/cgroup.procs", dir.display())),
    }
    for sub in subdirs(dir)? {
        kill_procs(&sub)?;
    }
    Ok(())
}

fn subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).ctx(format!("read {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.ctx(format!("read {}", dir.display()))?;
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            out.push(entry.path());
        }
    }
    Ok(out)
}

/// Depth-first `rmdir`, retrying EBUSY (processes still exiting) for up to 2 s per directory.
fn remove_tree(dir: &Path) -> Result<()> {
    for sub in subdirs(dir)? {
        remove_tree(&sub)?;
    }
    for _ in 0..200 {
        match fs::remove_dir(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(e).ctx(format!("remove {}", dir.display())),
        }
    }
    Err(io::Error::from_raw_os_error(libc::EBUSY)).ctx(format!("remove {}", dir.display()))
}

fn parse_u64(text: &str) -> u64 {
    text.trim().parse().unwrap_or(0)
}

/// `max` → None.
fn parse_max(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

/// Value of `key` in a flat-keyed file (`key value` per line); 0 if absent.
fn flat_keyed(text: &str, key: &str) -> u64 {
    text.lines()
        .filter_map(|l| l.split_once(' '))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0)
}

/// Sum `rbytes`/`wbytes` over all devices in `io.stat`.
fn parse_io_stat(text: &str) -> (u64, u64) {
    let (mut r, mut w) = (0, 0);
    for field in text.split_whitespace() {
        if let Some(v) = field.strip_prefix("rbytes=") {
            r += v.parse::<u64>().unwrap_or(0);
        } else if let Some(v) = field.strip_prefix("wbytes=") {
            w += v.parse::<u64>().unwrap_or(0);
        }
    }
    (r, w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_max_from_cpus() {
        assert_eq!(cpu_max(1.5).unwrap(), "150000 100000");
        assert_eq!(cpu_max(0.25).unwrap(), "25000 100000");
        assert_eq!(cpu_max(0.001).unwrap(), "1000 100000");
        assert_eq!(cpu_max(4.0).unwrap(), "400000 100000");
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(cpu_max(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_stat_files() {
        assert_eq!(parse_max("max\n"), None);
        assert_eq!(parse_max("33554432\n"), Some(33554432));
        let events = "low 0\nhigh 0\nmax 12\noom 2\noom_kill 1\noom_group_kill 0\n";
        assert_eq!(flat_keyed(events, "oom_kill"), 1);
        assert_eq!(flat_keyed(events, "oom"), 2);
        assert_eq!(flat_keyed(events, "missing"), 0);
        let cpu = "usage_usec 1234\nuser_usec 1000\nsystem_usec 234\n";
        assert_eq!(flat_keyed(cpu, "usage_usec"), 1234);
        let io = "8:0 rbytes=100 wbytes=20 rios=1 wios=1 dbytes=0 dios=0\n8:16 rbytes=5 wbytes=1 rios=1\n";
        assert_eq!(parse_io_stat(io), (105, 21));
        assert_eq!(parse_io_stat(""), (0, 0));
        assert_eq!(parse_u64("7\n"), 7);
    }

    #[test]
    fn inactive_file_parsed_from_memory_stat() {
        let stat = "anon 4096\nfile 81920\nkernel 1024\nactive_file 40960\ninactive_file 36864\nshmem 0\n";
        assert_eq!(flat_keyed(stat, "inactive_file"), 36864);
        assert_eq!(flat_keyed(stat, "active_file"), 40960);
        assert_eq!(flat_keyed("anon 1\n", "inactive_file"), 0);
    }

    #[test]
    fn zero_limits_mean_unlimited() {
        assert_eq!(limit_value(0), "max");
        assert_eq!(limit_value(10), "10");
    }

    #[test]
    fn apply_writes_max_for_zero_limits() {
        let dir = tempfile::tempdir().unwrap();
        let cg = Cgroup::open(dir.path());
        cg.apply(&Limits { memory_bytes: Some(0), cpus: None, pids: Some(0) }).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("memory.max")).unwrap(), "max");
        assert_eq!(fs::read_to_string(dir.path().join("pids.max")).unwrap(), "max");
    }

    #[test]
    fn stats_tolerates_missing_controllers() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Cgroup::open(dir.path()).stats().unwrap(), CgroupStats::default());
    }

    #[test]
    fn rejects_bad_names() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["", "a/b", ".", ".."] {
            assert!(matches!(Cgroup::create(dir.path(), id, &Limits::default()), Err(RuntimeError::InvalidSpec(_))));
        }
    }

    #[test]
    fn removing_missing_cgroup_is_ok() {
        let dir = tempfile::tempdir().unwrap();
        Cgroup::open(dir.path().join("gone")).remove().unwrap();
    }
}
