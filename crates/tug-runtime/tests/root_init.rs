//! `RuntimeSpec.init`: a minimal init as PID 1 that forwards signals and reaps orphans.
#![cfg(feature = "root-tests")]
mod support;

use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use support::{Outcome, collect, exec_in, in_child, outcome_of, read_pty, run, spawn};
use tug_runtime::cgroup::Limits;
use tug_runtime::spec::{ExecSpec, RuntimeSpec};
use tug_runtime::testing;

/// A prepared container (with `init` on) that is torn down when dropped.
struct Ctr {
    spec: RuntimeSpec,
    _base: tempfile::TempDir,
}

impl Ctr {
    fn new(args: &[&str]) -> Self {
        let base = tempfile::tempdir().unwrap();
        let mut spec = testing::prepare(base.path(), &testing::unique_id("init"), args, &Limits::default()).unwrap();
        spec.init = true;
        Ctr { spec, _base: base }
    }
}

impl Drop for Ctr {
    fn drop(&mut self) {
        testing::teardown(&self.spec);
    }
}

/// The fields of a `/proc/<pid>/stat` line after the command name: state, ppid, pgrp,
/// session, tty_nr, tpgid, …
fn stat_fields(stat: &str) -> Vec<&str> {
    stat[stat.rfind(')').unwrap() + 1..].split_whitespace().collect()
}

/// The PID at the start of a `/proc/<pid>/stat` line.
fn stat_pid(stat: &str) -> &str {
    stat.split_whitespace().next().unwrap()
}

/// The `/proc/*/stat` line in `out` (the first line that has `) `).
fn stat_line(out: &str) -> &str {
    out.lines().map(str::trim).find(|l| l.contains(") ")).unwrap_or_else(|| panic!("no stat line in {out:?}"))
}

fn ran(o: &Outcome) -> (i32, Option<i32>) {
    match o {
        Outcome::Ran { code, signal, .. } => (*code, *signal),
        other => panic!("did not run: {other:?}"),
    }
}

fn exec_spec(args: &[&str]) -> ExecSpec {
    ExecSpec {
        args: args.iter().map(|s| s.to_string()).collect(),
        env: Vec::new(),
        cwd: None,
        user: None,
        tty: false,
        stdin: false,
    }
}

const LIST_STATS: [&str; 3] = ["sh", "-c", r#"for f in /proc/[0-9]*/stat; do cat "$f"; echo; done"#];

#[test]
fn init_is_pid_1_and_runs_the_command() {
    let c = Ctr::new(&["sh", "-c", "cat /proc/1/comm; cat /proc/$$/stat; cat /proc/1/status"]);
    let o = run(&c.spec);
    let out = o.stdout();
    assert_eq!(out.lines().next(), Some("tug-init"), "{out}");
    let stat = stat_line(out);
    let f = stat_fields(stat);
    assert_eq!(f[1], "1", "ppid: {stat}");
    assert_eq!(f[2], stat_pid(stat), "pgrp: {stat}");
    assert_eq!(f[3], "1", "session: {stat}");
    // The status lines after the stat line are PID 1's.
    let pid1_status = &out[out.find(stat).unwrap()..];
    assert!(pid1_status.contains("Seccomp:\t2"), "the init is filtered too: {out}");
}

#[test]
fn exit_codes_propagate() {
    let mut c = Ctr::new(&["sh", "-c", "exit 7"]);
    assert_eq!(ran(&run(&c.spec)), (7, None));
    c.spec.process.args = ["sh", "-c", "kill -KILL $$"].map(String::from).to_vec();
    assert_eq!(ran(&run(&c.spec)), (137, None));
    c.spec.process.args = vec!["no-such-command".into()];
    match run(&c.spec) {
        Outcome::Setup(e) => assert_eq!(e.exit_code(), 127, "{e:?}"),
        other => panic!("expected a setup error: {other:?}"),
    }
    // A path skips the PATH search, so this fails in execve, after the init has forked.
    c.spec.process.args = vec!["/no-such-command".into()];
    match run(&c.spec) {
        Outcome::Setup(e) => assert_eq!(e.exit_code(), 127, "{e:?}"),
        other => panic!("expected a setup error: {other:?}"),
    }
}

/// Spawn `spec`, SIGTERM it after 200 ms and report `(exit code, elapsed ms)`, or
/// `(-1, ms)` if it was still running 500 ms after the signal (then it is SIGKILLed).
fn terminate(spec: &RuntimeSpec) -> (i32, u128) {
    let json = in_child(|| {
        let p = match spawn(spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        std::thread::sleep(Duration::from_millis(200));
        let started = Instant::now();
        p.signal(libc::SIGTERM).unwrap();
        let mut code = -1;
        while started.elapsed() < Duration::from_secs(5) {
            if let Some(s) = p.try_wait().unwrap() {
                code = s.code;
                break;
            }
            if !spec.init && started.elapsed() >= Duration::from_millis(500) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let ms = started.elapsed().as_millis();
        if code == -1 {
            p.signal(libc::SIGKILL).unwrap();
            p.wait().unwrap();
        }
        serde_json::to_string(&(code, ms)).unwrap()
    });
    serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"))
}

#[test]
fn sigterm_reaches_the_command() {
    let mut c = Ctr::new(&["sleep", "30"]);
    let (code, ms) = terminate(&c.spec);
    assert_eq!(code, 143, "after {ms} ms");
    assert!(ms < 5000, "{ms} ms");

    // Without an init, `sleep` as PID 1 has no handler, so the kernel drops SIGTERM.
    c.spec.init = false;
    let (code, ms) = terminate(&c.spec);
    assert_eq!(code, -1, "still running {ms} ms after SIGTERM");
}

/// Start `sh -c '(sleep 0.2 &); exec sleep 30'`, list every process's stat after 1 s, and
/// return the states.
fn states_after_an_orphan(spec: &RuntimeSpec) -> Vec<String> {
    let json = in_child(|| {
        let p = match spawn(spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        std::thread::sleep(Duration::from_secs(1));
        let o = outcome_of(exec_in(p.pidfd.as_fd(), spec, &exec_spec(&LIST_STATS)).map(collect));
        p.signal(libc::SIGKILL).unwrap();
        p.wait().unwrap();
        serde_json::to_string(&o).unwrap()
    });
    let o: Outcome = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    o.stdout().lines().filter(|l| l.contains(") ")).map(|l| stat_fields(l)[0].to_string()).collect()
}

#[test]
fn orphans_are_reaped() {
    let mut c = Ctr::new(&["sh", "-c", "(sleep 0.2 &); exec sleep 30"]);
    let states = states_after_an_orphan(&c.spec);
    assert!(!states.is_empty() && !states.iter().any(|s| s == "Z"), "{states:?}");

    // Without an init, the orphan stays a zombie: the check can see them.
    c.spec.init = false;
    let states = states_after_an_orphan(&c.spec);
    assert!(states.iter().any(|s| s == "Z"), "{states:?}");
}

#[test]
fn tty_command_is_the_foreground_group() {
    let mut c = Ctr::new(&["sh", "-c", "cat /proc/$$/stat"]);
    c.spec.process.tty = true;
    let json = in_child(|| {
        let mut p = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let out = read_pty(p.io.pty_master.take());
        let status = p.wait().map(|s| s.code).unwrap_or(-1);
        serde_json::to_string(&(out, status)).unwrap()
    });
    let (out, status): (String, i32) = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_eq!(status, 0, "{out}");
    let stat = stat_line(&out);
    let f = stat_fields(stat);
    assert_eq!(f[2], stat_pid(stat), "pgrp: {stat}");
    assert_eq!(f[5], stat_pid(stat), "tpgid: {stat}");
}

#[test]
fn init_is_not_dumpable() {
    let c = Ctr::new(&["sh", "-c", "cat /proc/1/environ >/dev/null 2>&1 && echo readable || echo denied"]);
    assert_eq!(run(&c.spec).stdout().trim(), "denied");
}
