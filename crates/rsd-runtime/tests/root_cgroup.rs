#![cfg(feature = "root-tests")]
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::{Mutex, MutexGuard};

use rsd_runtime::cgroup::{Cgroup, Limits};

const PARENT: &str = "/sys/fs/cgroup/rsd-test";

/// Tests share the parent cgroup; serialize them so removing it at the end cannot race.
static LOCK: Mutex<()> = Mutex::new(());

/// Cleans up even if an assertion fails: removes the leaf and kills spawned children, then
/// tries to remove the parent (ignoring EBUSY/ENOENT).
struct Guard {
    cg: Cgroup,
    children: Vec<Child>,
    _lock: MutexGuard<'static, ()>,
}

impl Guard {
    fn new(id: &str, limits: &Limits) -> Guard {
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cg = Cgroup::create(Path::new(PARENT), &format!("{id}-{}", std::process::id()), limits).unwrap();
        Guard { cg, children: Vec::new(), _lock: lock }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.cg.remove();
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = fs::remove_dir(PARENT);
    }
}

fn read(p: impl AsRef<Path>) -> String {
    fs::read_to_string(p).unwrap().trim().to_string()
}

#[test]
fn creates_cgroup_with_limits_and_removes_it() {
    let limits = Limits { memory_bytes: Some(32 << 20), cpus: Some(1.5), pids: Some(10) };
    let g = Guard::new("cg-limits", &limits);
    let cg = &g.cg;
    assert_eq!(cg.path().parent(), Some(Path::new(PARENT)));
    assert_eq!(read(cg.path().join("memory.max")), "33554432");
    if cg.path().join("memory.swap.max").exists() {
        assert_eq!(read(cg.path().join("memory.swap.max")), "33554432");
    }
    assert_eq!(read(cg.path().join("cpu.max")), "150000 100000");
    assert_eq!(read(cg.path().join("pids.max")), "10");
    let subtree = read(Path::new(PARENT).join("cgroup.subtree_control"));
    for c in ["cpu", "memory", "pids"] {
        assert!(subtree.split_whitespace().any(|w| w == c), "{c} not enabled: {subtree}");
    }
    cg.remove().unwrap();
    assert!(!cg.path().exists());
    cg.remove().unwrap();
}

#[test]
fn stats_and_remove_kills_members() {
    let mut g = Guard::new("cg-stats", &Limits::default());
    let child = Command::new("sleep").arg("30").spawn().unwrap();
    fs::write(g.cg.path().join("cgroup.procs"), child.id().to_string()).unwrap();
    g.children.push(child);
    let stats = g.cg.stats().unwrap();
    assert_eq!(stats.pids_current, 1);
    assert_eq!(stats.memory_max, None);
    assert_eq!(stats.oom_kills, 0);
    assert!(!g.cg.oom_killed());
    g.cg.remove().unwrap();
    assert_eq!(g.children[0].wait().unwrap().signal(), Some(9));
    assert!(!g.cg.path().exists());
}

#[test]
fn remove_handles_nested_cgroups() {
    let mut g = Guard::new("cg-nested", &Limits::default());
    let sub = g.cg.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let child = Command::new("sleep").arg("30").spawn().unwrap();
    fs::write(sub.join("cgroup.procs"), child.id().to_string()).unwrap();
    g.children.push(child);
    g.cg.remove().unwrap();
    assert_eq!(g.children[0].wait().unwrap().signal(), Some(9));
    assert!(!sub.exists());
    assert!(!g.cg.path().exists());
}

#[test]
fn refuses_existing_cgroup() {
    let g = Guard::new("cg-dup", &Limits::default());
    let name = g.cg.path().file_name().unwrap().to_str().unwrap().to_string();
    assert!(Cgroup::create(Path::new(PARENT), &name, &Limits::default()).is_err());
}
