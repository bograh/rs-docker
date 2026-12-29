#![cfg(feature = "root-tests")]
mod support;

use std::fs;
use std::os::fd::AsFd;

use support::{Outcome, collect, in_child, outcome_of, read_pty};
use tug_runtime::cgroup::Limits;
use tug_runtime::spec::{ExecSpec, RuntimeSpec};
use tug_runtime::{exec_in, spawn, testing};

struct Ctr {
    spec: RuntimeSpec,
    _base: tempfile::TempDir,
}

impl Ctr {
    fn new(args: &[&str]) -> Self {
        let base = tempfile::tempdir().unwrap();
        let spec = testing::prepare(base.path(), &testing::unique_id("exec"), args, &Limits::default()).unwrap();
        Ctr { spec, _base: base }
    }
}

impl Drop for Ctr {
    fn drop(&mut self) {
        testing::teardown(&self.spec);
    }
}

/// Namespaces an exec must share with the container's init (the network one too, since
/// `testing::prepare` uses `NetworkMode::None`).
const NAMESPACES: [&str; 6] = ["pid", "mnt", "uts", "ipc", "net", "cgroup"];

fn exec_spec(args: &[&str]) -> ExecSpec {
    ExecSpec {
        args: args.iter().map(|s| s.to_string()).collect(),
        env: vec!["EXTRA=1".into()],
        cwd: None,
        user: None,
        tty: false,
        stdin: false,
    }
}

#[test]
fn exec_joins_the_running_container() {
    let c = Ctr::new(&["sleep", "30"]);
    let json = in_child(|| {
        let init = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let pidns_before = fs::read_link("/proc/self/ns/pid_for_children").unwrap();
        let mut e = exec_spec(&[
            "sh",
            "-c",
            "echo $$; cat /proc/sys/kernel/hostname; id -u; cat /proc/1/cmdline; echo; echo $EXTRA; cat /proc/self/cgroup",
        ]);
        e.user = Some("app".into());
        let out = outcome_of(exec_in(init.pidfd.as_fd(), &c.spec, &e).map(collect));
        let missing = outcome_of(exec_in(init.pidfd.as_fd(), &c.spec, &exec_spec(&["nope"])).map(collect));
        let pidns_after = fs::read_link("/proc/self/ns/pid_for_children").unwrap();
        // Compare the namespaces of a long-running exec with the init's, from the host.
        let ns = match exec_in(init.pidfd.as_fd(), &c.spec, &exec_spec(&["sleep", "30"])) {
            Ok(p) => {
                let links = NAMESPACES
                    .iter()
                    .map(|n| {
                        let link = |pid: i32| fs::read_link(format!("/proc/{pid}/ns/{n}")).unwrap();
                        (n.to_string(), link(init.pid) == link(p.pid))
                    })
                    .collect::<Vec<_>>();
                p.signal(libc::SIGKILL).unwrap();
                p.wait().unwrap();
                links
            }
            Err(e) => vec![(format!("exec: {e}"), false)],
        };
        init.signal(libc::SIGKILL).unwrap();
        init.wait().unwrap();
        serde_json::to_string(&(out, missing, pidns_before == pidns_after, ns)).unwrap()
    });
    let (out, missing, restored, ns): (Outcome, Outcome, bool, Vec<(String, bool)>) =
        serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_eq!(ns.len(), NAMESPACES.len(), "{ns:?}");
    assert!(ns.iter().all(|(_, same)| *same), "exec shares the init's namespaces: {ns:?}");
    let lines: Vec<&str> = out.stdout().lines().collect();
    assert_ne!(lines[0], "1", "exec is not the container's init");
    assert!(lines[0].parse::<u32>().unwrap() < 100, "pid is from the container's namespace: {}", lines[0]);
    assert_eq!(&lines[1..], ["tug-test", "1000", "sleep\u{0}30\u{0}", "1", "0::/"]);
    match missing {
        Outcome::Setup(e) => assert_eq!(e.exit_code(), 127),
        other => panic!("{other:?}"),
    }
    assert!(restored, "pid_for_children restored after exec");
}

#[test]
fn tty_mode_gives_a_terminal() {
    let mut c = Ctr::new(&["sh", "-c", "[ -t 0 ] && [ -t 1 ] && echo is-a-tty; echo TERM=$TERM"]);
    c.spec.process.tty = true;
    let json = in_child(|| {
        let mut p = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let out = read_pty(p.io.pty_master.take());
        let st = p.wait().unwrap();
        format!("{}|{out}", st.code)
    });
    let (code, out) = json.split_once('|').unwrap();
    assert_eq!(code, "0", "{json}");
    assert!(out.contains("is-a-tty"), "{out}");
    assert!(out.contains("TERM=xterm"), "{out}");
}

#[test]
fn stdin_pipe_reaches_the_container() {
    let mut c = Ctr::new(&["cat"]);
    c.spec.process.stdin = true;
    let json = in_child(|| {
        let mut p = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let stdin = p.io.stdin.take().unwrap();
        std::io::Write::write_all(&mut fs::File::from(stdin), b"piped\n").unwrap();
        serde_json::to_string(&collect(p)).unwrap()
    });
    let o: Outcome = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_eq!(o.stdout(), "piped\n");
}

#[test]
fn exec_tty_mode_gives_a_terminal() {
    let c = Ctr::new(&["sleep", "30"]);
    let json = in_child(|| {
        let init = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let mut e = exec_spec(&["sh", "-c", "[ -t 0 ] && [ -t 1 ] && [ -t 2 ] && echo is-a-tty; echo TERM=$TERM"]);
        e.tty = true;
        let out = match exec_in(init.pidfd.as_fd(), &c.spec, &e) {
            Ok(mut p) => {
                let out = read_pty(p.io.pty_master.take());
                let st = p.wait().unwrap();
                format!("{}|{out}", st.code)
            }
            Err(e) => format!("exec: {e}|"),
        };
        init.signal(libc::SIGKILL).unwrap();
        init.wait().unwrap();
        out
    });
    let (code, out) = json.split_once('|').unwrap();
    assert_eq!(code, "0", "{json}");
    assert!(out.contains("is-a-tty"), "{out}");
    assert!(out.contains("TERM=xterm"), "{out}");
}

#[test]
fn exec_stdin_pipe_reaches_the_process() {
    let c = Ctr::new(&["sleep", "30"]);
    let json = in_child(|| {
        let init = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let mut e = exec_spec(&["cat"]);
        e.stdin = true;
        let out = outcome_of(exec_in(init.pidfd.as_fd(), &c.spec, &e).map(|mut p| {
            let stdin = p.io.stdin.take().unwrap();
            std::io::Write::write_all(&mut fs::File::from(stdin), b"exec-piped\n").unwrap();
            collect(p)
        }));
        init.signal(libc::SIGKILL).unwrap();
        init.wait().unwrap();
        serde_json::to_string(&out).unwrap()
    });
    let o: Outcome = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_eq!(o.stdout(), "exec-piped\n");
}

#[test]
fn exec_requires_single_threaded_caller() {
    // The test harness itself is multi-threaded.
    let c = Ctr::new(&["sleep", "1"]);
    let dummy = fs::File::open("/proc/self/ns/pid").unwrap();
    let t = std::thread::spawn(|| std::thread::sleep(std::time::Duration::from_millis(500)));
    let r = exec_in(dummy.as_fd(), &c.spec, &exec_spec(&["true"]));
    t.join().unwrap();
    assert!(matches!(r, Err(tug_runtime::RuntimeError::NotSingleThreaded)), "{r:?}");
}

#[test]
fn exec_drops_privileges_and_leaks_no_descriptors() {
    let c = Ctr::new(&["sleep", "30"]);
    let json = in_child(|| {
        let init = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        // A descriptor deliberately left without close-on-exec in the calling process.
        // SAFETY: fcntl with integer arguments; duplicates stdin onto fd >= 900.
        let leaked = unsafe { libc::fcntl(0, libc::F_DUPFD, 900) };
        let script = "for f in /proc/self/fd/*; do echo fd=${f##*/}; done; \
                      while read k v; do case $k in CapEff:|CapBnd:|NoNewPrivs:) echo \"$k $v\";; esac; \
                      done < /proc/self/status";
        let root = outcome_of(exec_in(init.pidfd.as_fd(), &c.spec, &exec_spec(&["sh", "-c", script])).map(collect));
        let mut e = exec_spec(&["sh", "-c", script]);
        e.user = Some("app".into());
        let app = outcome_of(exec_in(init.pidfd.as_fd(), &c.spec, &e).map(collect));
        init.signal(libc::SIGKILL).unwrap();
        init.wait().unwrap();
        serde_json::to_string(&(leaked, root, app)).unwrap()
    });
    let (leaked, root, app): (i32, Outcome, Outcome) =
        serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert!(leaked >= 900, "{json}");
    for o in [&root, &app] {
        let out = o.stdout();
        let fds: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("fd=")).collect();
        assert!(fds.starts_with(&["0", "1", "2"]), "{fds:?}");
        assert!(fds.iter().all(|f| ["0", "1", "2", "3"].contains(f)), "leaked fds: {fds:?}");
        assert!(out.contains("CapBnd: 00000000a00425fb"), "{out}");
        assert!(out.contains("NoNewPrivs: 1"), "{out}");
    }
    assert!(root.stdout().contains("CapEff: 00000000a00425fb"), "{root:?}");
    assert!(app.stdout().contains("CapEff: 0000000000000000"), "{app:?}");
}

#[test]
fn exec_gets_default_umask_and_oom_score() {
    let c = Ctr::new(&["sleep", "30"]);
    // Runs in a forked child (the shim's stand-in), so the lowered score never reaches the
    // test process.
    let json = in_child(|| {
        // SAFETY: umask only replaces this process's file mode creation mask.
        unsafe { libc::umask(0o077) };
        fs::write("/proc/self/oom_score_adj", "-100").unwrap();
        let own = fs::read_to_string("/proc/self/oom_score_adj").unwrap();
        let init = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let script = "umask; cat /proc/self/oom_score_adj /proc/1/oom_score_adj";
        let o = outcome_of(exec_in(init.pidfd.as_fd(), &c.spec, &exec_spec(&["sh", "-c", script])).map(collect));
        init.signal(libc::SIGKILL).unwrap();
        init.wait().unwrap();
        serde_json::to_string(&(own, o)).unwrap()
    });
    let (own, o): (String, Outcome) = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_eq!(own.trim(), "-100");
    assert_eq!(o.stdout(), "0022\n0\n0\n");
}
