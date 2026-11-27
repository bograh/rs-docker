#![cfg(feature = "root-tests")]
mod support;

use std::fs;

use rsd_runtime::cgroup::Limits;
use rsd_runtime::spec::{BindMount, NetworkMode, RuntimeSpec};
use rsd_runtime::{spawn, testing};
use support::{Outcome, in_child, run};

/// A prepared container that is torn down when dropped.
struct Ctr {
    spec: RuntimeSpec,
    _base: tempfile::TempDir,
}

impl Ctr {
    fn new(args: &[&str]) -> Self {
        let base = tempfile::tempdir().unwrap();
        let spec = testing::prepare(base.path(), &testing::unique_id("spawn"), args, &Limits::default()).unwrap();
        Ctr { spec, _base: base }
    }
}

impl Drop for Ctr {
    fn drop(&mut self) {
        testing::teardown(&self.spec);
    }
}

fn mount_line<'a>(mountinfo: &'a str, mount_point: &str) -> Option<&'a str> {
    mountinfo.lines().find(|l| l.split(' ').nth(4) == Some(mount_point))
}

#[test]
fn isolates_pid_uts_mounts_caps_and_network() {
    let c = Ctr::new(&[
        "sh",
        "-c",
        "echo $$; cat /proc/sys/kernel/hostname; echo ---; cat /proc/self/mountinfo; echo ---; \
         cat /proc/self/status; echo ---; cat /proc/net/dev",
    ]);
    let o = run(&c.spec);
    let out = o.stdout();
    let parts: Vec<&str> = out.split("---\n").collect();
    assert_eq!(parts.len(), 4, "{out}");
    let head: Vec<&str> = parts[0].lines().collect();
    assert_eq!(head, ["1", "rsd-test"]);

    let mounts = parts[1];
    assert!(mount_line(mounts, "/proc").unwrap().contains(" - proc "), "{mounts}");
    assert!(mount_line(mounts, "/dev").unwrap().contains(" - tmpfs "));
    assert!(mount_line(mounts, "/dev/pts").unwrap().contains(" - devpts "));
    assert!(mount_line(mounts, "/dev/shm").is_some());
    assert!(mount_line(mounts, "/dev/mqueue").is_some());
    let sys = mount_line(mounts, "/sys").unwrap();
    assert!(sys.split(' ').nth(5).unwrap().starts_with("ro"), "{sys}");
    assert!(mount_line(mounts, "/sys/fs/cgroup").unwrap().contains(" - cgroup2 "));
    assert!(mount_line(mounts, "/proc/kcore").is_some(), "kcore masked");
    let proc_sys = mount_line(mounts, "/proc/sys").unwrap();
    assert!(proc_sys.split(' ').nth(5).unwrap().starts_with("ro"), "{proc_sys}");

    let status = parts[2];
    assert!(status.contains("CapEff:\t00000000a80425fb"), "{status}");
    assert!(status.contains("CapBnd:\t00000000a80425fb"), "{status}");
    assert!(status.contains("NoNewPrivs:\t1"), "{status}");

    let ifaces: Vec<&str> = parts[3].lines().skip(2).map(|l| l.split(':').next().unwrap().trim()).collect();
    assert_eq!(ifaces, ["lo"]);
}

#[test]
fn missing_command_is_127_and_non_executable_is_126() {
    let c = Ctr::new(&["no-such-command"]);
    match run(&c.spec) {
        Outcome::Setup(e) => assert_eq!(e.exit_code(), 127, "{e}"),
        other => panic!("expected setup error, got {other:?}"),
    }
    let c = Ctr::new(&["/etc/passwd.d/real"]);
    match run(&c.spec) {
        Outcome::Setup(e) => assert_eq!(e.exit_code(), 126, "{e}"),
        other => panic!("expected setup error, got {other:?}"),
    }
}

#[test]
fn exit_code_is_reported() {
    let c = Ctr::new(&["sh", "-c", "echo oops >&2; exit 7"]);
    match run(&c.spec) {
        Outcome::Ran { code, signal, stderr, .. } => {
            assert_eq!((code, signal), (7, None));
            assert_eq!(stderr, "oops\n");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn users_resolve_inside_the_container() {
    // /etc/passwd is an absolute symlink to /etc/passwd.d/real inside the image; the host has
    // no user "ghost", so this only works if the lookup happens inside the container.
    let mut c = Ctr::new(&["sh", "-c", "id -u; id -g; cat /proc/self/status"]);
    c.spec.process.user = "ghost".into();
    let o = run(&c.spec);
    let out = o.stdout();
    assert!(out.starts_with("4242\n4242\n"), "{out}");
    assert!(out.contains("CapEff:\t0000000000000000"), "non-root has no effective caps: {out}");

    let mut c = Ctr::new(&["sh", "-c", "id -u; id -G"]);
    c.spec.process.user = "app".into();
    let o = run(&c.spec);
    let lines: Vec<&str> = o.stdout().lines().collect();
    assert_eq!(lines[0], "1000");
    let groups: Vec<&str> = lines[1].split(' ').collect();
    assert!(groups.contains(&"1000") && groups.contains(&"2000"), "{groups:?}");

    let mut c = Ctr::new(&["sh", "-c", "id -u; id -g"]);
    c.spec.process.user = "1234:5678".into();
    assert_eq!(run(&c.spec).stdout(), "1234\n5678\n");

    let mut c = Ctr::new(&["true"]);
    c.spec.process.user = "nosuchuser".into();
    match run(&c.spec) {
        Outcome::Setup(e) => assert!(e.message.contains("nosuchuser"), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn bind_mounts_including_readonly_files() {
    let host = tempfile::tempdir().unwrap();
    let rw = host.path().join("rw");
    let ro = host.path().join("ro");
    fs::create_dir_all(&rw).unwrap();
    fs::create_dir_all(&ro).unwrap();
    fs::write(rw.join("data"), "hostdata").unwrap();
    let hosts = host.path().join("hosts");
    fs::write(&hosts, "127.0.0.1 localhost\n").unwrap();

    let mut c = Ctr::new(&[
        "sh",
        "-c",
        "cat /mnt/rw/data; echo; echo new > /mnt/rw/out; (echo x > /mnt/ro/f) 2>/dev/null || echo ro-ok; \
         cat /etc/hosts; (echo x >> /etc/hosts) 2>/dev/null || echo hosts-ro",
    ]);
    c.spec.mounts = vec![
        BindMount { source: rw.clone(), destination: "/mnt/rw".into(), readonly: false },
        BindMount { source: ro.clone(), destination: "/mnt/ro".into(), readonly: true },
        BindMount { source: hosts.clone(), destination: "/etc/hosts".into(), readonly: true },
    ];
    let o = run(&c.spec);
    assert_eq!(o.stdout(), "hostdata\nro-ok\n127.0.0.1 localhost\nhosts-ro\n");
    assert_eq!(fs::read_to_string(rw.join("out")).unwrap(), "new\n");
    assert!(!ro.join("f").exists());
}

#[test]
fn host_network_mode_sees_host_interfaces() {
    let mut c = Ctr::new(&["cat", "/proc/net/dev"]);
    c.spec.network = NetworkMode::Host;
    let o = run(&c.spec);
    let count = o.stdout().lines().skip(2).count();
    assert!(count > 1, "host mode should see more than lo: {}", o.stdout());
}

#[test]
fn kill_and_wait_via_pidfd() {
    let c = Ctr::new(&["sleep", "30"]);
    let json = in_child(|| {
        let p = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let before = p.try_wait().map(|s| s.is_none());
        p.signal(libc::SIGKILL).unwrap();
        let st = p.wait().unwrap();
        format!("{before:?} {} {:?}", st.code, st.signal)
    });
    assert_eq!(json, "Ok(true) 137 Some(9)");
}

#[test]
fn spawn_is_placed_in_its_cgroup() {
    let c = Ctr::new(&["cat", "/proc/self/cgroup"]);
    // CLONE_NEWCGROUP makes the container's own cgroup its root.
    assert_eq!(run(&c.spec).stdout(), "0::/\n");
}
