#![cfg(feature = "root-tests")]
mod support;

use std::fs;

use support::{Outcome, in_child, run, spawn};
use tug_runtime::cgroup::Limits;
use tug_runtime::spec::{BindMount, NetworkMode, RuntimeSpec};
use tug_runtime::testing;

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
    assert_eq!(head, ["1", "tug-test"]);

    let mounts = parts[1];
    assert!(mount_line(mounts, "/proc").unwrap().contains(" - proc "), "{mounts}");
    assert!(mount_line(mounts, "/dev").unwrap().contains(" - tmpfs "));
    assert!(mount_line(mounts, "/dev/pts").unwrap().contains(" - devpts "));
    assert!(mount_line(mounts, "/dev/shm").is_some());
    assert!(mount_line(mounts, "/dev/mqueue").is_some());
    let root = mount_line(mounts, "/").unwrap();
    assert!(root.split(' ').nth(5).unwrap().split(',').any(|o| o == "nodev"), "rootfs nodev: {root}");
    for m in ["/dev/shm", "/dev/mqueue"] {
        let l = mount_line(mounts, m).unwrap();
        assert!(l.split(' ').nth(5).unwrap().split(',').any(|o| o == "nodev"), "{l}");
    }
    let dev = mount_line(mounts, "/dev").unwrap();
    assert!(!dev.split(' ').nth(5).unwrap().split(',').any(|o| o == "nodev"), "{dev}");
    let sys = mount_line(mounts, "/sys").unwrap();
    assert!(sys.split(' ').nth(5).unwrap().starts_with("ro"), "{sys}");
    assert!(mount_line(mounts, "/sys/fs/cgroup").unwrap().contains(" - cgroup2 "));
    assert!(mount_line(mounts, "/proc/kcore").is_some(), "kcore masked");
    let proc_sys = mount_line(mounts, "/proc/sys").unwrap();
    assert!(proc_sys.split(' ').nth(5).unwrap().starts_with("ro"), "{proc_sys}");

    let status = parts[2];
    // Docker's default set, CAP_MKNOD (bit 27) included: the device cgroup filter is on.
    assert!(status.contains("CapEff:\t00000000a80425fb"), "{status}");
    assert!(status.contains("CapPrm:\t00000000a80425fb"), "{status}");
    assert!(status.contains("CapBnd:\t00000000a80425fb"), "{status}");
    assert!(status.contains("CapInh:\t0000000000000000"), "{status}");
    assert!(status.contains("CapAmb:\t0000000000000000"), "{status}");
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
    for set in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
        assert!(out.contains(&format!("{set}:\t0000000000000000")), "non-root has no {set}: {out}");
    }

    let mut c = Ctr::new(&["sh", "-c", "id -u; id -G; cat /proc/self/status"]);
    c.spec.process.user = "app".into();
    let o = run(&c.spec);
    for set in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
        assert!(o.stdout().contains(&format!("{set}:\t0000000000000000")), "{set}: {}", o.stdout());
    }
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

    // Seen from the host: the process is in the spec's cgroup.
    let c = Ctr::new(&["sleep", "30"]);
    let cgroup = c.spec.cgroup.clone();
    let out = in_child(|| {
        let p = match spawn(&c.spec) {
            Ok(p) => p,
            Err(e) => return format!("spawn: {e}"),
        };
        let procs = fs::read_to_string(cgroup.join("cgroup.procs")).unwrap_or_default();
        let host_view = fs::read_to_string(format!("/proc/{}/cgroup", p.pid)).unwrap_or_default();
        let _ = p.signal(libc::SIGKILL);
        let _ = p.wait();
        let in_procs = procs.lines().any(|l| l == p.pid.to_string());
        format!("{in_procs} {}", host_view.trim())
    });
    let rel = cgroup.strip_prefix("/sys/fs/cgroup").unwrap();
    assert_eq!(out, format!("true 0::/{}", rel.display()));
}

#[test]
fn without_the_device_filter_there_is_no_mknod() {
    // Without the filter there is no CAP_MKNOD; the rootfs is nodev as well.
    let mut c = Ctr::new(&[
        "sh",
        "-c",
        "mknod /tmp/blk b 7 0 2>/dev/null && echo made || echo denied; \
         while read k v; do [ \"$k\" = CapBnd: ] && echo $v; done < /proc/self/status; true",
    ]);
    c.spec.device_filter = false;
    let o = run(&c.spec);
    let lines: Vec<&str> = o.stdout().lines().collect();
    assert_eq!(lines[0], "denied", "{}", o.stdout());
    let bnd = u64::from_str_radix(lines[1].trim(), 16).unwrap();
    assert_eq!(bnd & (1 << 27), 0, "CAP_MKNOD in bounding set: {bnd:x}");
}

#[test]
fn no_descriptors_leak_into_the_container() {
    // The shell's glob may hold one directory fd (3) open while listing.
    let c = Ctr::new(&["sh", "-c", "for f in /proc/self/fd/*; do echo ${f##*/}; done"]);
    let out = in_child(|| {
        // A descriptor deliberately left without close-on-exec in the spawning process.
        // SAFETY: fcntl with integer arguments; duplicates stdin onto fd >= 900.
        let leaked = unsafe { libc::fcntl(0, libc::F_DUPFD, 900) };
        let o = support::outcome_of(spawn(&c.spec).map(support::collect));
        format!("{leaked}\n{}", o.stdout())
    });
    let mut lines = out.lines();
    let leaked = lines.next().unwrap();
    assert!(leaked.parse::<i32>().unwrap() >= 900, "{out}");
    let fds: Vec<&str> = lines.collect();
    assert!(!fds.contains(&leaked), "leaked fd visible: {fds:?}");
    assert!(fds.iter().all(|f| ["0", "1", "2", "3"].contains(f)), "{fds:?}");
    assert!(fds.starts_with(&["0", "1", "2"]), "{fds:?}");
}

/// Lazily unmounts a host mount made by a test, even if the test panics.
struct HostMount(std::path::PathBuf);

impl Drop for HostMount {
    fn drop(&mut self) {
        let _ = tug_runtime::overlay::unmount(&self.0);
    }
}

#[test]
fn readonly_binds_are_recursive() {
    let host = tempfile::tempdir().unwrap();
    let src = host.path().join("src");
    let nested = src.join("nested");
    fs::create_dir_all(&nested).unwrap();
    tug_runtime::sys::mount(Some("tmpfs".as_ref()), &nested, Some("tmpfs"), 0, Some("size=1m")).unwrap();
    let _guard = HostMount(nested.clone());

    let mut c = Ctr::new(&[
        "sh",
        "-c",
        "(echo x > /mnt/ro/top) 2>/dev/null && echo top-rw || echo top-ro; \
         (echo x > /mnt/ro/nested/f) 2>/dev/null && echo nested-rw || echo nested-ro",
    ]);
    c.spec.mounts = vec![BindMount { source: src.clone(), destination: "/mnt/ro".into(), readonly: true }];
    let o = run(&c.spec);
    assert_eq!(o.stdout(), "top-ro\nnested-ro\n");
    assert!(!nested.join("f").exists());
}

/// Give the calling (forked) process a restrictive umask and a lowered OOM score, as a
/// daemon might have; returns the score it now has.
fn lower_defaults() -> String {
    // SAFETY: umask only replaces this process's file mode creation mask.
    unsafe { libc::umask(0o077) };
    fs::write("/proc/self/oom_score_adj", "-100").unwrap();
    fs::read_to_string("/proc/self/oom_score_adj").unwrap()
}

#[test]
fn container_gets_default_umask_and_oom_score() {
    let c = Ctr::new(&["sh", "-c", "umask; cat /proc/self/oom_score_adj"]);
    // Runs in a forked child, so the lowered score never reaches the test process.
    let json = in_child(|| {
        let own = lower_defaults();
        let o = support::outcome_of(spawn(&c.spec).map(support::collect));
        serde_json::to_string(&(own, o)).unwrap()
    });
    let (own, o): (String, Outcome) = serde_json::from_str(&json).unwrap_or_else(|e| panic!("{e}: {json}"));
    assert_eq!(own.trim(), "-100");
    assert_eq!(o.stdout(), "0022\n0\n");
}

#[test]
fn file_binds_land_on_symlinked_destinations() {
    let host = tempfile::tempdir().unwrap();
    // Decoys: where the image's symlinks would point if they were resolved on the host.
    let decoy_abs = host.path().join("decoy-resolv");
    let decoy_rel = host.path().join("decoy-hostname");
    fs::write(&decoy_abs, "HOST-ORIGINAL\n").unwrap();
    fs::write(&decoy_rel, "HOST-ORIGINAL\n").unwrap();
    let resolv = host.path().join("resolv.conf");
    let hostname = host.path().join("hostname");
    fs::write(&resolv, "nameserver 192.0.2.1\n").unwrap();
    fs::write(&hostname, "bound-hostname\n").unwrap();

    let mut c = Ctr::new(&[
        "sh",
        "-c",
        "cat /etc/resolv.conf /etc/hostname; \
         while read a b c d mp rest; do case $mp in /etc/resolv.conf|/etc/hostname) echo \"mounted $mp\";; esac; \
         done < /proc/self/mountinfo",
    ]);
    let etc = c.spec.rootfs.join("etc");
    // Absolute and dangling inside the container (but present on the host).
    std::os::unix::fs::symlink(&decoy_abs, etc.join("resolv.conf")).unwrap();
    // Relative and dangling inside the container; from merged/etc on the host it climbs to
    // the host root and reaches the other decoy.
    let rel = format!("{}{}", "../".repeat(32), decoy_rel.strip_prefix("/").unwrap().display());
    std::os::unix::fs::symlink(&rel, etc.join("hostname")).unwrap();
    assert!(etc.join("hostname").exists(), "relative symlink reaches the host decoy from outside");
    c.spec.mounts = vec![
        BindMount { source: resolv.clone(), destination: "/etc/resolv.conf".into(), readonly: true },
        BindMount { source: hostname.clone(), destination: "/etc/hostname".into(), readonly: false },
    ];
    let o = run(&c.spec);
    assert_eq!(o.stdout(), "nameserver 192.0.2.1\nbound-hostname\nmounted /etc/resolv.conf\nmounted /etc/hostname\n");
    assert_eq!(fs::read_to_string(&decoy_abs).unwrap(), "HOST-ORIGINAL\n");
    assert_eq!(fs::read_to_string(&decoy_rel).unwrap(), "HOST-ORIGINAL\n");
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").unwrap();
    for d in [&decoy_abs, &decoy_rel] {
        assert!(mount_line(&mountinfo, d.to_str().unwrap()).is_none(), "host decoy {} mounted", d.display());
    }
}

#[test]
fn file_bind_onto_a_symlink_inside_a_volume_keeps_the_host_symlink() {
    let host = tempfile::tempdir().unwrap();
    let vol = host.path().join("proj");
    fs::create_dir_all(&vol).unwrap();
    std::os::unix::fs::symlink("/nonexistent", vol.join("cfg")).unwrap();
    let cfg = host.path().join("cfg");
    fs::write(&cfg, "bound-cfg\n").unwrap();

    let mut c = Ctr::new(&["sh", "-c", "cat /app/cfg"]);
    c.spec.mounts = vec![
        BindMount { source: vol.clone(), destination: "/app".into(), readonly: false },
        BindMount { source: cfg.clone(), destination: "/app/cfg".into(), readonly: true },
    ];
    let o = run(&c.spec);
    assert_eq!(o.stdout(), "bound-cfg\n");
    let m = fs::symlink_metadata(vol.join("cfg")).unwrap();
    assert!(m.file_type().is_symlink(), "host symlink in the volume was replaced: {m:?}");
    assert_eq!(fs::read_link(vol.join("cfg")).unwrap(), std::path::Path::new("/nonexistent"));
}
