//! The device cgroup filter: container root may `mknod` any device but only open Docker's
//! default ones.
//!
//! Every node is made in `/dev`: the rootfs is `nodev`, so an open elsewhere fails with
//! EACCES whatever the filter says. A filter denial is EPERM. `dd ... count=0` opens its
//! input without reading host data.
#![cfg(feature = "root-tests")]
mod support;

use std::fs::{self, File, OpenOptions};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use support::{Outcome, collect, exec_in, in_child, outcome_of, read_pty, run, spawn};
use tug_runtime::cgroup::Limits;
use tug_runtime::spec::{ExecSpec, RuntimeSpec};
use tug_runtime::{devices, testing};

/// A prepared container that is torn down when dropped.
struct Ctr {
    spec: RuntimeSpec,
    _base: tempfile::TempDir,
}

impl Ctr {
    fn new(args: &[&str]) -> Self {
        let base = tempfile::tempdir().unwrap();
        let spec = testing::prepare(base.path(), &testing::unique_id("devices"), args, &Limits::default()).unwrap();
        assert!(spec.device_filter);
        Ctr { spec, _base: base }
    }
}

impl Drop for Ctr {
    fn drop(&mut self) {
        testing::teardown(&self.spec);
    }
}

/// Make a block device (7:0, loop0) and fuse (10:229), and try to open both.
const BLOCKED: &str = "mknod /dev/blk b 7 0 && echo made; dd if=/dev/blk of=/dev/null count=0 2>&1; \
                       mknod /dev/fuse2 c 10 229 && echo made; dd if=/dev/fuse2 of=/dev/null count=0 2>&1; true";
const EPERM_TEXT: &str = "Operation not permitted";

fn assert_blocked(out: &str) {
    assert_eq!(out.matches("made").count(), 2, "{out}");
    assert_eq!(out.matches(EPERM_TEXT).count(), 2, "{out}");
}

fn open_dir(path: &Path) -> File {
    OpenOptions::new().read(true).custom_flags(libc::O_DIRECTORY).open(path).unwrap()
}

#[test]
fn probe_succeeds_and_leaves_nothing() {
    // Holding a container keeps another test's teardown from removing the parent mid-probe.
    let _c = Ctr::new(&["true"]);
    let parent = Path::new(testing::TEST_CGROUP_PARENT);
    devices::probe(parent).unwrap();
    let prefix = format!("tug-device-probe-{}", std::process::id());
    let left: Vec<_> = fs::read_dir(parent)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n.to_string_lossy().starts_with(&prefix))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn attach_is_idempotent_and_detach_removes_it() {
    let c = Ctr::new(&["true"]);
    let cgroup = open_dir(&c.spec.cgroup);
    devices::attach_default(cgroup.as_fd()).unwrap();
    devices::attach_default(cgroup.as_fd()).unwrap();
    devices::detach(cgroup.as_fd()).unwrap();
    assert!(devices::detach(cgroup.as_fd()).is_err(), "nothing should be left to detach");
}

#[test]
fn block_devices_can_be_made_but_not_opened() {
    let c = Ctr::new(&["sh", "-c", BLOCKED]);
    let o = run(&c.spec);
    assert_blocked(o.stdout());
}

#[test]
fn allowed_devices_work() {
    let c = Ctr::new(&[
        "sh",
        "-c",
        "echo x >/dev/null && dd if=/dev/zero of=/dev/null count=1 && dd if=/dev/urandom of=/dev/null count=1 \
         && dd if=/dev/random of=/dev/null bs=1 count=1 && dd if=/dev/full of=/dev/null count=1 && echo ok",
    ]);
    let o = run(&c.spec);
    assert_eq!(o.stdout(), "ok\n");
}

#[test]
fn pty_works_under_the_filter() {
    // The last two opens are /dev/ptmx (5:2) and the host pty slave (136:N). The latter
    // needs fewer than 256 ptys open on the host: beyond that the major is 137 or higher.
    let mut c = Ctr::new(&[
        "sh",
        "-c",
        "test -t 0 && echo tty; echo devtty >/dev/tty; exec 3<>/dev/ptmx && echo ptmx; \
         exec 4</proc/self/fd/0 && echo reopen",
    ]);
    c.spec.process.tty = true;
    let out = in_child(|| {
        let mut p = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let out = read_pty(p.io.pty_master.take());
        p.wait().unwrap();
        out
    });
    for want in ["tty", "devtty", "ptmx", "reopen"] {
        assert!(out.lines().any(|l| l.trim() == want), "no {want:?} line in {out:?}");
    }
}

#[test]
fn exec_is_filtered_and_detaching_shows_the_difference() {
    const CAP_BND: &str = r#"while read k v; do [ "$k" = CapBnd: ] && echo $v; done < /proc/self/status; true"#;
    const UNFILTERED: &str = "dd if=/dev/blk of=/dev/null count=0 2>&1; \
                              dd if=/dev/fuse2 of=/dev/null count=0 2>&1; echo tried";
    let c = Ctr::new(&["sleep", "30"]);
    let json = in_child(|| {
        let init = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let exec = |script: &str| {
            let e = ExecSpec {
                args: ["sh", "-c", script].map(String::from).to_vec(),
                env: vec!["PATH=/bin".to_string()],
                cwd: None,
                user: None,
                tty: false,
                stdin: false,
            };
            outcome_of(exec_in(init.pidfd.as_fd(), &c.spec, &e).map(collect))
        };
        let blocked = exec(BLOCKED);
        let caps = exec(CAP_BND);
        devices::detach(open_dir(&c.spec.cgroup).as_fd()).unwrap();
        let unfiltered = exec(UNFILTERED);
        init.signal(libc::SIGKILL).unwrap();
        init.wait().unwrap();
        serde_json::to_string(&(blocked, caps, unfiltered)).unwrap()
    });
    let (blocked, caps, unfiltered): (Outcome, Outcome, Outcome) =
        serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_blocked(blocked.stdout());
    assert_eq!(caps.stdout(), "00000000a80425fb\n");
    let out = unfiltered.stdout();
    assert!(out.contains("tried") && !out.contains(EPERM_TEXT), "{out}");
}

/// Removes a test's extra cgroups, leaf first.
struct Dirs([PathBuf; 2]);

impl Drop for Dirs {
    fn drop(&mut self) {
        for dir in &self.0 {
            let _ = fs::remove_dir(dir);
        }
    }
}

#[test]
fn start_fails_when_the_filter_cannot_be_attached() {
    // `c` keeps its own cgroup (and so the parent) alive; its spec is pointed elsewhere
    // only for the spawn, so teardown still removes the original.
    let mut c = Ctr::new(&["true"]);
    let lock = Path::new(testing::TEST_CGROUP_PARENT).join(testing::unique_id("lock"));
    let leaf = lock.join(&c.spec.id);
    fs::create_dir(&lock).unwrap();
    let _dirs = Dirs([leaf.clone(), lock.clone()]);
    // A non-multi program on an ancestor forbids attaching anything below it.
    devices::attach_default(open_dir(&lock).as_fd()).unwrap();
    fs::create_dir(&leaf).unwrap();

    let original = std::mem::replace(&mut c.spec.cgroup, leaf.clone());
    let o = run(&c.spec);
    c.spec.cgroup = original;

    assert!(matches!(&o, Outcome::Other(e) if e.contains("attach device filter") && e.contains(EPERM_TEXT)), "{o:?}");
    assert_eq!(fs::read_to_string(leaf.join("cgroup.procs")).unwrap(), "");
}
