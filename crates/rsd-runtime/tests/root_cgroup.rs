#![cfg(feature = "root-tests")]
use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;

use rsd_runtime::cgroup::{Cgroup, Limits};

const PARENT: &str = "/sys/fs/cgroup/rsd-test";

fn read(p: impl AsRef<Path>) -> String {
    fs::read_to_string(p).unwrap().trim().to_string()
}

#[test]
fn creates_cgroup_with_limits_and_removes_it() {
    let id = format!("cg-limits-{}", std::process::id());
    let limits = Limits { memory_bytes: Some(32 << 20), cpus: Some(1.5), pids: Some(10) };
    let cg = Cgroup::create(Path::new(PARENT), &id, &limits).unwrap();
    assert_eq!(cg.path(), Path::new(PARENT).join(&id));
    assert_eq!(read(cg.path().join("memory.max")), "33554432");
    assert_eq!(read(cg.path().join("memory.swap.max")), "33554432");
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
    let id = format!("cg-stats-{}", std::process::id());
    let cg = Cgroup::create(Path::new(PARENT), &id, &Limits::default()).unwrap();
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    fs::write(cg.path().join("cgroup.procs"), child.id().to_string()).unwrap();
    let stats = cg.stats().unwrap();
    assert_eq!(stats.pids_current, 1);
    assert_eq!(stats.memory_max, None);
    assert_eq!(stats.oom_kills, 0);
    assert!(!cg.oom_killed());
    cg.remove().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(9));
    assert!(!cg.path().exists());
}

#[test]
fn refuses_existing_cgroup() {
    let id = format!("cg-dup-{}", std::process::id());
    let cg = Cgroup::create(Path::new(PARENT), &id, &Limits::default()).unwrap();
    assert!(Cgroup::create(Path::new(PARENT), &id, &Limits::default()).is_err());
    cg.remove().unwrap();
}
