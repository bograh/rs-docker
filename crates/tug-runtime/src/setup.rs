//! Code that runs in the cloned child between `clone3` and `execve`.
//!
//! The child is a copy of the single-threaded shim, so it may allocate and use std freely.
//! Every failure becomes a `SetupError` sent to the parent over the sync pipe, after which
//! the child `_exit`s with the error's Docker exit code.
use std::convert::Infallible;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::ptr;

use crate::caps;
use crate::environ;
use crate::error::SetupError;
use crate::init;
use crate::process::ChildStdio;
use crate::seccomp;
use crate::spec::{BindMount, ExecSpec, NetworkMode, RuntimeSpec};
use crate::sys;
use crate::user::{self, ExecUser};

const NOSUID_NODEV_NOEXEC: libc::c_ulong = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;

/// (name, major, minor) of the character devices in the container's `/dev`.
const DEVICES: [(&str, u32, u32); 6] =
    [("null", 1, 3), ("zero", 1, 5), ("full", 1, 7), ("random", 1, 8), ("urandom", 1, 9), ("tty", 5, 0)];

const DEV_SYMLINKS: [(&str, &str); 5] = [
    ("/dev/fd", "/proc/self/fd"),
    ("/dev/stdin", "/proc/self/fd/0"),
    ("/dev/stdout", "/proc/self/fd/1"),
    ("/dev/stderr", "/proc/self/fd/2"),
    ("/dev/ptmx", "pts/ptmx"),
];

/// Docker's masked paths: hidden behind /dev/null (files) or an empty read-only tmpfs (dirs).
const MASKED_PATHS: [&str; 11] = [
    "/proc/asound",
    "/proc/acpi",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/proc/sched_debug",
    "/proc/scsi",
    "/sys/firmware",
    "/sys/devices/virtual/powercap",
];

/// Docker's read-only /proc paths.
const READONLY_PATHS: [&str; 5] = ["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger"];

fn step<T>(name: &str, r: io::Result<T>) -> Result<T, SetupError> {
    r.map_err(|e| SetupError::new(name, &e))
}

/// Entry point of the container's init child. Never returns.
pub(crate) fn child_main(
    spec: &RuntimeSpec,
    stdio: &ChildStdio,
    netns: Option<&File>,
    parent: &OwnedFd,
    sync: OwnedFd,
    filter: Option<&[libc::sock_filter]>,
) -> ! {
    if let Err(e) = make_undumpable() {
        report_and_exit(sync, &e);
    }
    if let Err(e) = die_with_parent(parent) {
        report_and_exit(sync, &e);
    }
    // A panic must not unwind out of here into the copy of the parent's stack.
    let err = match panic::catch_unwind(AssertUnwindSafe(|| init_container(spec, stdio, netns, filter))) {
        Ok(Ok(never)) => match never {},
        Ok(Err(e)) => e,
        Err(_) => SetupError::msg("setup", "panic during container setup"),
    };
    report_and_exit(sync, &err)
}

/// Make this child non-dumpable until `execve` (which resets it for the new image). While
/// it still holds the shim's descriptors (host cgroupfs dir, pidfds, pipes) and runs the
/// shim binary, this keeps processes without CAP_SYS_PTRACE in the initial user namespace
/// (container root included) from reaching them via `/proc/<pid>/fd` or `/proc/<pid>/exe`,
/// or from ptracing it (CVE-2024-21626, CVE-2019-5736 classes).
pub(crate) fn make_undumpable() -> Result<(), SetupError> {
    // SAFETY: prctl with integer arguments only.
    let r = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0 as libc::c_ulong, 0, 0, 0) };
    step("make non-dumpable", sys::cvt(r)).map(drop)
}

/// Have the kernel SIGKILL this child if the spawning thread dies during setup, closing the
/// race with a parent that died before the `prctl` by polling the parent's pidfd (opened
/// before `clone3`). `getppid()` cannot detect that here: in a new PID namespace it is 0
/// whether or not the parent is alive. The setting is cleared before `execve`.
pub(crate) fn die_with_parent(parent: &OwnedFd) -> Result<(), SetupError> {
    // SAFETY: prctl with integer arguments only.
    let r = unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) };
    step("set parent death signal", sys::cvt(r))?;
    let mut fds = [libc::pollfd { fd: parent.as_raw_fd(), events: libc::POLLIN, revents: 0 }];
    if step("poll parent pidfd", sys::poll(&mut fds, 0))? > 0 {
        // SAFETY: the parent is gone; leave immediately.
        unsafe { libc::_exit(125) };
    }
    Ok(())
}

/// Undo `die_with_parent` just before `execve`, so the container's lifetime does not depend
/// on the user it runs as (the kernel resets the setting on credential changes).
pub(crate) fn keep_after_parent() -> Result<(), SetupError> {
    // SAFETY: prctl with integer arguments only.
    let r = unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, 0 as libc::c_ulong, 0, 0, 0) };
    step("clear parent death signal", sys::cvt(r)).map(drop)
}

pub(crate) fn report_and_exit(sync: OwnedFd, err: &SetupError) -> ! {
    if let Ok(bytes) = serde_json::to_vec(err) {
        let _ = sys::write_all(sync.as_fd(), &bytes);
    }
    // SAFETY: _exit ends this child immediately without running the parent's atexit
    // handlers or flushing its copied stdio buffers.
    unsafe { libc::_exit(err.exit_code()) }
}

fn init_container(
    spec: &RuntimeSpec,
    stdio: &ChildStdio,
    netns: Option<&File>,
    filter: Option<&[libc::sock_filter]>,
) -> Result<Infallible, SetupError> {
    reset_signals();
    setup_stdio(stdio)?;
    process_defaults()?;
    match (&spec.network, netns) {
        (NetworkMode::Netns(_), Some(f)) => step("join network namespace", sys::setns(f.as_fd(), libc::CLONE_NEWNET))?,
        (NetworkMode::None, _) => step("bring up lo", loopback_up())?,
        _ => {}
    }
    step("make mounts private", sys::mount(None, Path::new("/"), None, libc::MS_REC | libc::MS_PRIVATE, None))?;
    let sources = open_bind_sources(&spec.mounts)?;
    enter_rootfs(&spec.rootfs)?;
    mount_system()?;
    mount_binds(&spec.mounts, &sources)?;
    mask_paths()?;
    if !spec.hostname.is_empty() {
        step("sethostname", set_hostname(&spec.hostname))?;
    }
    let user = resolve_container_user(&spec.process.user)?;
    let env = environ::finalize_env(&spec.process.env, &spec.hostname, &user.home, spec.process.tty);
    step("create working directory", fs::create_dir_all(&spec.process.cwd))?;
    drop_privileges(&user, spec.device_filter)?;
    keep_after_parent()?;
    let init = spec.init.then_some(init::Options { tty: spec.process.tty });
    exec_process(&spec.process.args, &env, &spec.process.cwd, filter, init)
}

/// Entry point of an exec child (already in the container's PID namespace and cgroup).
/// Never returns.
pub(crate) fn exec_child_main(
    container: BorrowedFd<'_>,
    spec: &RuntimeSpec,
    exec: &ExecSpec,
    stdio: &ChildStdio,
    parent: &OwnedFd,
    sync: OwnedFd,
    filter: Option<&[libc::sock_filter]>,
) -> ! {
    if let Err(e) = make_undumpable() {
        report_and_exit(sync, &e);
    }
    if let Err(e) = die_with_parent(parent) {
        report_and_exit(sync, &e);
    }
    let sync_fd = sync.as_raw_fd();
    // A panic must not unwind out of here into the copy of the parent's stack.
    let err = match panic::catch_unwind(AssertUnwindSafe(|| init_exec(container, spec, exec, stdio, sync_fd, filter))) {
        Ok(Ok(never)) => match never {},
        Ok(Err(e)) => e,
        Err(_) => SetupError::msg("exec", "panic during exec setup"),
    };
    report_and_exit(sync, &err)
}

fn init_exec(
    container: BorrowedFd<'_>,
    spec: &RuntimeSpec,
    exec: &ExecSpec,
    stdio: &ChildStdio,
    sync: RawFd,
    filter: Option<&[libc::sock_filter]>,
) -> Result<Infallible, SetupError> {
    reset_signals();
    setup_stdio(stdio)?;
    // Close everything inherited from the shim except what is still needed: the
    // container's pidfd (until setns) and the sync pipe. The owners of the closed numbers
    // live in the parent's stack frames, which this child never returns to.
    let mut keep = [container.as_raw_fd(), sync];
    keep.sort_unstable();
    step("close inherited descriptors", sys::close_fds_except(3, &keep))?;
    process_defaults()?;
    let mut namespaces = libc::CLONE_NEWNS | libc::CLONE_NEWUTS | libc::CLONE_NEWIPC | libc::CLONE_NEWCGROUP;
    if spec.network != NetworkMode::Host {
        namespaces |= libc::CLONE_NEWNET;
    }
    // Joining the mount namespace also moves our root and cwd to the container's root.
    step("join container namespaces", sys::setns(container, namespaces))?;
    step("close inherited descriptors", sys::close_fds_except(3, &[sync]))?;
    let user = resolve_container_user(exec.user.as_deref().unwrap_or(&spec.process.user))?;
    let env = environ::merge_env(&spec.process.env, &exec.env);
    let env = environ::finalize_env(&env, &spec.hostname, &user.home, exec.tty);
    let cwd = exec.cwd.as_deref().unwrap_or(&spec.process.cwd);
    drop_privileges(&user, spec.device_filter)?;
    keep_after_parent()?;
    // Exec processes are children of the shim; the container's init (if any) reaps
    // whatever they orphan.
    exec_process(&exec.args, &env, cwd, filter, None)
}

/// Docker's defaults for container processes, instead of whatever the shim inherited from
/// the daemon: umask 022 and an OOM score adjustment of 0 (a daemon that protects itself
/// with a negative score must not pass that on). Runs before pivot_root/setns, through
/// the host's `/proc`.
pub(crate) fn process_defaults() -> Result<(), SetupError> {
    // SAFETY: umask only replaces this process's file mode creation mask.
    unsafe { libc::umask(0o022) };
    step("reset oom_score_adj", fs::write("/proc/self/oom_score_adj", "0"))
}

/// Unblock all signals and restore default dispositions (the shim blocks SIGCHLD and Rust
/// ignores SIGPIPE; both would otherwise leak into the container through execve).
pub(crate) fn reset_signals() {
    // SAFETY: plain signal-mask and disposition calls on this (only) thread.
    unsafe {
        let mut set: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigprocmask(libc::SIG_SETMASK, &set, ptr::null_mut());
        for sig in 1..32 {
            if sig != libc::SIGKILL && sig != libc::SIGSTOP {
                libc::signal(sig, libc::SIG_DFL);
            }
        }
    }
}

/// New session; the TTY (if any) becomes the controlling terminal; stdio onto 0/1/2.
pub(crate) fn setup_stdio(stdio: &ChildStdio) -> Result<(), SetupError> {
    // SAFETY: setsid takes no arguments.
    step("setsid", sys::cvt(unsafe { libc::setsid() }))?;
    if stdio.tty {
        // SAFETY: TIOCSCTTY on our pty slave with an integer argument.
        step(
            "set controlling terminal",
            sys::cvt(unsafe { libc::ioctl(stdio.stdin.as_raw_fd(), libc::TIOCSCTTY, 0) }),
        )?;
    }
    // Move all three above 2 first, so dup2-ing one cannot clobber another.
    let fds = [stdio.stdin.as_raw_fd(), stdio.stdout.as_raw_fd(), stdio.stderr.as_raw_fd()];
    let mut high = [0; 3];
    for (h, fd) in high.iter_mut().zip(fds) {
        *h = step("dup stdio", sys::dup_high(fd))?;
    }
    for (target, fd) in high.into_iter().enumerate() {
        step("dup stdio", sys::dup_onto(fd, target as libc::c_int))?;
        // SAFETY: `fd` came from dup_high above and is owned only here.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    Ok(())
}

fn loopback_up() -> io::Result<()> {
    // SAFETY: socket() has no memory-safety preconditions.
    let fd = sys::cvt(unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) })?;
    // SAFETY: fd was just returned by socket() and is owned only here.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: ifreq is plain old data; all-zero is valid.
    let mut req: libc::ifreq = unsafe { mem::zeroed() };
    for (dst, src) in req.ifr_name.iter_mut().zip(b"lo") {
        *dst = *src as libc::c_char;
    }
    // SAFETY: SIOCGIFFLAGS fills the ifreq we own. (The request type differs between glibc and musl.)
    sys::cvt(unsafe { libc::ioctl(sock.as_raw_fd(), libc::SIOCGIFFLAGS as _, &mut req) })?;
    // SAFETY: SIOCGIFFLAGS initialised the flags member of the union.
    unsafe { req.ifr_ifru.ifru_flags |= libc::IFF_UP as libc::c_short };
    // SAFETY: SIOCSIFFLAGS reads the ifreq we own.
    sys::cvt(unsafe { libc::ioctl(sock.as_raw_fd(), libc::SIOCSIFFLAGS as _, &req) })?;
    Ok(())
}

struct BindSource {
    tree: OwnedFd,
    is_dir: bool,
}

/// Clone each bind source (a host path) into a detached mount tree while the host root is
/// still reachable; they are attached inside the container after pivot_root.
fn open_bind_sources(mounts: &[BindMount]) -> Result<Vec<BindSource>, SetupError> {
    mounts
        .iter()
        .map(|m| {
            let name = format!("bind source {}", m.source.display());
            let is_dir = step(&name, fs::metadata(&m.source))?.is_dir();
            let tree = step(&name, sys::clone_tree(&m.source))?;
            Ok(BindSource { tree, is_dir })
        })
        .collect()
}

/// Make the rootfs a mount point, pivot into it and detach the old root.
fn enter_rootfs(rootfs: &Path) -> Result<(), SetupError> {
    step("bind rootfs", sys::mount(Some(rootfs), rootfs, None, libc::MS_BIND | libc::MS_REC, None))?;
    step("chdir rootfs", std::env::set_current_dir(rootfs))?;
    step("pivot_root", sys::pivot_root_cwd())?;
    step("detach old root", sys::umount2(Path::new("."), libc::MNT_DETACH))?;
    step("chdir /", std::env::set_current_dir("/"))
}

fn mount_fs(
    source: &str,
    target: &str,
    fstype: &str,
    flags: libc::c_ulong,
    data: Option<&str>,
) -> Result<(), SetupError> {
    let t = Path::new(target);
    step(&format!("create {target}"), fs::create_dir_all(t))?;
    step(&format!("mount {target}"), sys::mount(Some(Path::new(source)), t, Some(fstype), flags, data))
}

/// /proc, a minimal tmpfs /dev, /dev/pts, /dev/shm, /dev/mqueue, read-only /sys and cgroup.
fn mount_system() -> Result<(), SetupError> {
    mount_fs("proc", "/proc", "proc", NOSUID_NODEV_NOEXEC, None)?;
    mount_fs("tmpfs", "/dev", "tmpfs", libc::MS_NOSUID | libc::MS_STRICTATIME, Some("mode=755,size=65536k"))?;
    for (name, major, minor) in DEVICES {
        let p = PathBuf::from("/dev").join(name);
        step(&format!("mknod {}", p.display()), mknod_char(&p, major, minor))?;
    }
    for (link, target) in DEV_SYMLINKS {
        step(&format!("symlink {link}"), std::os::unix::fs::symlink(target, link))?;
    }
    mount_fs(
        "devpts",
        "/dev/pts",
        "devpts",
        libc::MS_NOSUID | libc::MS_NOEXEC,
        Some("newinstance,ptmxmode=0666,mode=0620,gid=5"),
    )?;
    mount_fs("shm", "/dev/shm", "tmpfs", NOSUID_NODEV_NOEXEC, Some("mode=1777,size=65536k"))?;
    mount_fs("mqueue", "/dev/mqueue", "mqueue", NOSUID_NODEV_NOEXEC, None)?;
    mount_fs("sysfs", "/sys", "sysfs", NOSUID_NODEV_NOEXEC | libc::MS_RDONLY, None)?;
    mount_fs("cgroup", "/sys/fs/cgroup", "cgroup2", NOSUID_NODEV_NOEXEC | libc::MS_RDONLY, None)
}

fn mknod_char(p: &Path, major: u32, minor: u32) -> io::Result<()> {
    let c = sys::cpath(p)?;
    // SAFETY: c is a NUL-terminated path alive for the call.
    sys::cvt(unsafe { libc::mknod(c.as_ptr(), libc::S_IFCHR | 0o666, libc::makedev(major, minor)) })?;
    // mknod applies the umask.
    fs::set_permissions(p, fs::Permissions::from_mode(0o666))
}

fn mount_binds(mounts: &[BindMount], sources: &[BindSource]) -> Result<(), SetupError> {
    for (m, src) in mounts.iter().zip(sources) {
        let name = format!("bind mount {}", m.destination);
        let target = Path::new(&m.destination);
        // Set attributes on the whole detached tree before attaching it: recursive (nested
        // mounts in the source are covered too) and additive (the source's nosuid/noexec
        // etc. are kept, unlike an MS_REMOUNT that resets them).
        let attrs = sys::MOUNT_ATTR_NODEV | if m.readonly { sys::MOUNT_ATTR_RDONLY } else { 0 };
        step(&name, sys::set_tree_attrs(src.tree.as_fd(), attrs))?;
        step(&name, ensure_target(target, src.is_dir))?;
        step(&name, sys::move_mount_to(src.tree.as_fd(), target))?;
    }
    Ok(())
}

/// Create a bind target matching its source's type. Runs after pivot_root, so symlinks in
/// the path resolve inside the container, never on the host. Missing parents and target
/// files are still created, possibly inside an earlier bind (a volume), as Docker does.
///
/// An existing destination is used as is, even a (dangling) symlink such as an image's
/// `/etc/resolv.conf -> /run/systemd/resolve/stub-resolv.conf`: `move_mount` without
/// `MOVE_MOUNT_T_SYMLINKS` does not follow the final symlink, so the bind lands on the
/// destination path itself, mounted over the symlink. The symlink is never unlinked: it may
/// live in a writable volume, i.e. on the host.
fn ensure_target(target: &Path, is_dir: bool) -> io::Result<()> {
    if is_dir {
        return fs::create_dir_all(target);
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(target).is_ok() {
        return Ok(());
    }
    OpenOptions::new().write(true).create_new(true).mode(0o644).open(target).map(drop)
}

fn mask_paths() -> Result<(), SetupError> {
    for p in MASKED_PATHS {
        let path = Path::new(p);
        let r = match fs::symlink_metadata(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
            Ok(m) if m.is_dir() => sys::mount(Some(Path::new("tmpfs")), path, Some("tmpfs"), libc::MS_RDONLY, None),
            Ok(_) => sys::mount(Some(Path::new("/dev/null")), path, None, libc::MS_BIND, None),
        };
        step(&format!("mask {p}"), r)?;
    }
    for p in READONLY_PATHS {
        let path = Path::new(p);
        if !path.exists() {
            continue;
        }
        let name = format!("make {p} read-only");
        step(&name, sys::mount(Some(path), path, None, libc::MS_BIND | libc::MS_REC, None))?;
        step(
            &name,
            sys::mount(
                None,
                path,
                None,
                libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | NOSUID_NODEV_NOEXEC,
                None,
            ),
        )?;
    }
    Ok(())
}

fn set_hostname(name: &str) -> io::Result<()> {
    // SAFETY: name points at `len` readable bytes.
    sys::cvt(unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) }).map(drop)
}

/// Resolve the user from the container's own `/etc/passwd` and `/etc/group`. Must run
/// after pivot_root (or after joining the container's mount namespace), so absolute
/// symlinks in the image resolve inside the container, never on the host.
pub(crate) fn resolve_container_user(spec: &str) -> Result<ExecUser, SetupError> {
    let passwd = read_optional("/etc/passwd")?;
    let group = read_optional("/etc/group")?;
    user::resolve_user(spec, passwd.as_deref(), group.as_deref()).map_err(|m| SetupError::msg("resolve user", m))
}

/// Largest `/etc/passwd` or `/etc/group` the runtime will read.
const MAX_ID_FILE: u64 = 1 << 20;

/// Read a container identity file: `None` if it does not exist; an error unless it is a
/// regular file of at most `MAX_ID_FILE` bytes. Symlinks are followed (images commonly
/// use them, and after pivot_root they resolve inside the container); `O_NONBLOCK` keeps a
/// FIFO planted in the image from blocking setup before the type check rejects it.
fn read_optional(path: impl AsRef<Path>) -> Result<Option<String>, SetupError> {
    let path = path.as_ref();
    let name = format!("read {}", path.display());
    let file = match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(SetupError::new(name, &e)),
    };
    let meta = step(&name, file.metadata())?;
    if !meta.is_file() {
        return Err(SetupError::msg(name, "not a regular file"));
    }
    let mut bytes = Vec::new();
    step(&name, file.take(MAX_ID_FILE + 1).read_to_end(&mut bytes))?;
    if bytes.len() as u64 > MAX_ID_FILE {
        return Err(SetupError::msg(name, format!("larger than {MAX_ID_FILE} bytes")));
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Drop privileges in the order `caps` requires: bounding set → `caps::default_mask`
/// (with `CAP_MKNOD` only when `device_filter` is set); permitted and effective → the same
/// (still including CAP_SETUID/CAP_SETGID); inheritable → none; no ambient caps; switch
/// IDs; for non-root users explicitly clear every capability; no_new_privs.
pub(crate) fn drop_privileges(user: &ExecUser, device_filter: bool) -> Result<(), SetupError> {
    let keep = caps::default_mask(device_filter);
    step("drop bounding capabilities", caps::drop_bounding(keep, caps::last_cap()))?;
    step("set capabilities", caps::set_caps(keep))?;
    step("clear ambient capabilities", caps::clear_ambient())?;
    step("setgroups", sys::setgroups(&user.additional_gids))?;
    step("setgid", sys::setresgid(user.gid))?;
    step("setuid", sys::setresuid(user.uid))?;
    // Changing credentials resets the dumpable flag to fs.suid_dumpable; keep this child
    // undumpable until execve, as `make_undumpable` explains.
    make_undumpable()?;
    if user.uid != 0 {
        // The kernel already clears them on leaving uid 0 unless SECBIT_KEEP_CAPS or
        // SECBIT_NO_SETUID_FIXUP is set; do not rely on the securebits.
        step("clear capabilities", caps::set_caps(0))?;
    }
    step("set no_new_privs", caps::set_no_new_privs())
}

/// chdir, resolve the command in the process's PATH, load the seccomp filter and execve.
/// With `init`, fork first under the filter: this process stays behind as the container's
/// init (`init::start`, which never returns there) and the child goes on to execve.
/// Returns only on failure, in the process that failed.
pub(crate) fn exec_process(
    args: &[String],
    env: &[String],
    cwd: &str,
    filter: Option<&[libc::sock_filter]>,
    init: Option<init::Options>,
) -> Result<Infallible, SetupError> {
    step(&format!("chdir {cwd}"), std::env::set_current_dir(cwd))?;
    let arg0 = args.first().ok_or_else(|| SetupError::msg("exec", "empty command"))?;
    let path = environ::find_executable(arg0, environ::path_var(env))?;
    let to_c = |s: &[u8]| CString::new(s).map_err(|_| SetupError::msg("exec", "argument contains NUL"));
    let c_path = to_c(path.as_os_str().as_bytes())?;
    let c_args = args.iter().map(|a| to_c(a.as_bytes())).collect::<Result<Vec<_>, _>>()?;
    let c_env = env.iter().map(|e| to_c(e.as_bytes())).collect::<Result<Vec<_>, _>>()?;
    let argv: Vec<*const libc::c_char> = c_args.iter().map(|a| a.as_ptr()).chain([ptr::null()]).collect();
    let envp: Vec<*const libc::c_char> = c_env.iter().map(|e| e.as_ptr()).chain([ptr::null()]).collect();
    // Everything above stderr becomes close-on-exec; that includes the sync pipe, so a
    // successful execve shows up in the parent as EOF.
    step("mark descriptors close-on-exec", sys::cloexec_from(3))?;
    // Last, so the filter does not have to allow anything setup needs. Only the init's fork,
    // the command's process-group setup and signal reset, and execve (or reporting a failure
    // and _exit) happen under it; the init itself runs filtered too.
    if let Some(filter) = filter {
        step("load seccomp filter", seccomp::install(filter))?;
    }
    if let Some(opts) = init {
        init::start(opts)?; // returns only in the command process
    }
    // SAFETY: path, argv and envp are NUL-terminated (arrays of) C strings that outlive the call.
    unsafe { libc::execve(c_path.as_ptr(), argv.as_ptr(), envp.as_ptr()) };
    Err(SetupError::exec(arg0, &io::Error::last_os_error()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_optional_reads_regular_files_and_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        fs::write(&real, "root:x:0:0::/root:/bin/sh\n").unwrap();
        std::os::unix::fs::symlink(&real, d.path().join("link")).unwrap();
        assert_eq!(read_optional(&real).unwrap().as_deref(), Some("root:x:0:0::/root:/bin/sh\n"));
        assert_eq!(read_optional(d.path().join("link")).unwrap().as_deref(), Some("root:x:0:0::/root:/bin/sh\n"));
        assert_eq!(read_optional(d.path().join("missing")).unwrap(), None);
    }

    #[test]
    fn read_optional_rejects_non_regular_files() {
        let d = tempfile::tempdir().unwrap();
        assert!(read_optional(d.path()).unwrap_err().message.contains("not a regular file"));
        let fifo = d.path().join("fifo");
        let c = sys::cpath(&fifo).unwrap();
        // SAFETY: c is a NUL-terminated path alive for the call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
        // Must not block on the FIFO (no writer), and must reject it.
        assert!(read_optional(&fifo).unwrap_err().message.contains("not a regular file"));
    }

    #[test]
    fn read_optional_caps_size() {
        let d = tempfile::tempdir().unwrap();
        let exact = d.path().join("exact");
        fs::write(&exact, vec![b'a'; MAX_ID_FILE as usize]).unwrap();
        assert_eq!(read_optional(&exact).unwrap().map(|s| s.len()), Some(MAX_ID_FILE as usize));
        let big = d.path().join("big");
        fs::write(&big, vec![b'a'; MAX_ID_FILE as usize + 1]).unwrap();
        assert!(read_optional(&big).unwrap_err().message.contains("larger than"));
    }

    #[test]
    fn make_undumpable_clears_the_dumpable_flag() {
        // SAFETY: the child only makes prctl calls and _exits.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let ok = make_undumpable().is_ok()
                // SAFETY: prctl with integer arguments only.
                && unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) } == 0;
            // SAFETY: leave the forked test process immediately.
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        let mut status = 0;
        // SAFETY: reap the child we forked.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "status {status:#x}");
        // SAFETY: as above, in this (still dumpable) test process.
        assert_eq!(unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) }, 1);
    }

    #[test]
    fn setup_children_turn_undumpable_before_anything_else() {
        // Code-level ordering check: the first statement of each child entry point.
        let src = include_str!("setup.rs");
        for entry in ["pub(crate) fn child_main(", "pub(crate) fn exec_child_main("] {
            let body = &src[src.find(entry).unwrap()..];
            let body = &body[body.find(") -> ! {").unwrap() + 8..];
            let first = body.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("//")).unwrap();
            assert!(first.starts_with("if let Err(e) = make_undumpable()"), "{entry}: {first}");
        }
    }

    #[test]
    fn drop_privileges_stays_undumpable_after_switching_ids() {
        // Code-level ordering check: a credential change resets the dumpable flag to
        // fs.suid_dumpable, so it is cleared again after setresuid.
        let src = include_str!("setup.rs");
        let body = &src[src.find("pub(crate) fn drop_privileges(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let setuid = body.find("sys::setresuid(").unwrap();
        let undump = body.rfind("make_undumpable()").expect("make_undumpable in drop_privileges");
        assert!(undump > setuid, "make_undumpable must follow setresuid");
    }
}
