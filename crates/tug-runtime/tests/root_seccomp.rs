//! The default seccomp profile applies to the container's init process and to execs.
#![cfg(feature = "root-tests")]
mod support;

use std::fs;
use std::os::fd::AsFd;

use support::{Outcome, collect, exec_in, in_child, outcome_of, run, spawn};
use tug_runtime::cgroup::Limits;
use tug_runtime::spec::{ExecSpec, RuntimeSpec, SeccompMode};
use tug_runtime::testing;

/// A prepared container that is torn down when dropped.
struct Ctr {
    spec: RuntimeSpec,
    _base: tempfile::TempDir,
}

impl Ctr {
    fn new(args: &[&str]) -> Self {
        let base = tempfile::tempdir().unwrap();
        let spec = testing::prepare(base.path(), &testing::unique_id("seccomp"), args, &Limits::default()).unwrap();
        Ctr { spec, _base: base }
    }
}

impl Drop for Ctr {
    fn drop(&mut self) {
        testing::teardown(&self.spec);
    }
}

const UNSHARE: [&str; 3] = ["unshare", "-U", "true"];
const STATUS: [&str; 3] = ["sh", "-c", "cat /proc/self/status"];

fn exit_code(o: &Outcome) -> i32 {
    match o {
        Outcome::Ran { code, .. } => *code,
        other => panic!("did not run: {other:?}"),
    }
}

/// Whether a process without CAP_SYS_ADMIN may create a user namespace on this host.
fn host_allows_unprivileged_userns() -> bool {
    let sysctl = |p: &str| fs::read_to_string(format!("/proc/sys/{p}")).ok().map(|s| s.trim().to_string());
    sysctl("user/max_user_namespaces").as_deref() != Some("0")
        && sysctl("kernel/unprivileged_userns_clone").as_deref() != Some("0")
        && sysctl("kernel/apparmor_restrict_unprivileged_userns").as_deref() != Some("1")
}

#[test]
fn default_profile_blocks_unshare_in_the_init_process() {
    let mut c = Ctr::new(&UNSHARE);
    assert_eq!(c.spec.seccomp, SeccompMode::Default);
    let o = run(&c.spec);
    assert_eq!(exit_code(&o), 1, "{o:?}");
    assert!(matches!(&o, Outcome::Ran { stderr, .. } if stderr.contains("Operation not permitted")), "{o:?}");

    if !host_allows_unprivileged_userns() {
        eprintln!("skipping the unconfined check: the host restricts unprivileged user namespaces");
        return;
    }
    c.spec.seccomp = SeccompMode::Unconfined;
    let o = run(&c.spec);
    assert_eq!(exit_code(&o), 0, "{o:?}");
}

#[test]
fn init_process_runs_in_filter_mode() {
    let c = Ctr::new(&STATUS);
    let o = run(&c.spec);
    assert!(o.stdout().contains("Seccomp:\t2"), "{}", o.stdout());
}

#[test]
fn exec_is_filtered_too() {
    let c = Ctr::new(&["sleep", "30"]);
    let json = in_child(|| {
        let init = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let exec = |args: &[&str]| {
            let e = ExecSpec {
                args: args.iter().map(|s| s.to_string()).collect(),
                env: Vec::new(),
                cwd: None,
                user: None,
                tty: false,
                stdin: false,
            };
            outcome_of(exec_in(init.pidfd.as_fd(), &c.spec, &e).map(collect))
        };
        let out = (exec(&UNSHARE), exec(&STATUS));
        init.signal(libc::SIGKILL).unwrap();
        init.wait().unwrap();
        serde_json::to_string(&out).unwrap()
    });
    let (unshare, status): (Outcome, Outcome) = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_eq!(exit_code(&unshare), 1, "{unshare:?}");
    assert!(status.stdout().contains("Seccomp:\t2"), "{}", status.stdout());
}
