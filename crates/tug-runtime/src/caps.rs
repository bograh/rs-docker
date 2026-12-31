//! Linux capabilities: Docker's default set, bounding-set drop, capset, no_new_privs.
//!
//! Required order when launching a container process: `drop_bounding` -> `set_caps` (keeping
//! `CAP_SETUID`/`CAP_SETGID`) -> `clear_ambient` -> `setgroups`/`setgid`/`setuid` ->
//! `set_no_new_privs` -> `exec`.
use std::fs;
use std::io;

pub const CAP_CHOWN: u32 = 0;
pub const CAP_DAC_OVERRIDE: u32 = 1;
pub const CAP_FOWNER: u32 = 3;
pub const CAP_FSETID: u32 = 4;
pub const CAP_KILL: u32 = 5;
pub const CAP_SETGID: u32 = 6;
pub const CAP_SETUID: u32 = 7;
pub const CAP_SETPCAP: u32 = 8;
pub const CAP_NET_BIND_SERVICE: u32 = 10;
pub const CAP_NET_RAW: u32 = 13;
pub const CAP_SYS_CHROOT: u32 = 18;
pub const CAP_MKNOD: u32 = 27;
pub const CAP_AUDIT_WRITE: u32 = 29;
pub const CAP_SETFCAP: u32 = 31;

/// The default capability set for containers: Docker's 14 defaults.
///
/// `CAP_MKNOD` is granted only together with the device cgroup filter (`crate::devices`,
/// `RuntimeSpec::device_filter`), which stops nodes from being *opened* unless Docker's
/// default device rules allow it. Without the filter, container root with `CAP_MKNOD` could
/// create and open e.g. a host block device on the `/dev` tmpfs, so [`default_mask`] drops it.
pub const DEFAULT_CAPS: [u32; 14] = [
    CAP_CHOWN,
    CAP_DAC_OVERRIDE,
    CAP_FOWNER,
    CAP_FSETID,
    CAP_KILL,
    CAP_SETGID,
    CAP_SETUID,
    CAP_SETPCAP,
    CAP_MKNOD,
    CAP_NET_BIND_SERVICE,
    CAP_NET_RAW,
    CAP_SYS_CHROOT,
    CAP_AUDIT_WRITE,
    CAP_SETFCAP,
];

/// `_LINUX_CAPABILITY_VERSION_3`.
const CAP_V3: u32 = 0x2008_0522;

#[repr(C)]
struct CapHeader {
    version: u32,
    pid: libc::c_int,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// `DEFAULT_CAPS` as a bit mask: Docker's `0xa80425fb` when the container's cgroup has the
/// device filter, otherwise without `CAP_MKNOD` (`0xa00425fb`).
pub fn default_mask(device_filter: bool) -> u64 {
    let all = DEFAULT_CAPS.iter().fold(0, |m, c| m | (1u64 << c));
    if device_filter { all } else { all & !(1u64 << CAP_MKNOD) }
}

/// The highest capability number this kernel knows.
pub fn last_cap() -> u32 {
    fs::read_to_string("/proc/sys/kernel/cap_last_cap")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or_else(probe_last_cap)
}

/// Find the highest capability the kernel knows by probing `PR_CAPBSET_READ`.
fn probe_last_cap() -> u32 {
    (0..=63u32)
        .rev()
        .find(|&n| {
            // SAFETY: prctl with integer arguments only.
            let r = unsafe { libc::prctl(libc::PR_CAPBSET_READ, n as libc::c_ulong, 0, 0, 0) };
            r != -1 || io::Error::last_os_error().raw_os_error() != Some(libc::EINVAL)
        })
        .unwrap_or(0)
}

/// Drop every capability not in `keep` from the bounding set (needs CAP_SETPCAP).
pub fn drop_bounding(keep: u64, last: u32) -> io::Result<()> {
    for cap in 0..=last.min(63) {
        if keep & (1u64 << cap) != 0 {
            continue;
        }
        // SAFETY: prctl with integer arguments only.
        if unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap as libc::c_ulong, 0, 0, 0) } == -1 {
            let e = io::Error::last_os_error();
            // EINVAL: the kernel does not know this capability.
            if e.raw_os_error() != Some(libc::EINVAL) {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Set effective and permitted capabilities to `mask`, inheritable to none.
pub fn set_caps(mask: u64) -> io::Result<()> {
    let header = CapHeader { version: CAP_V3, pid: 0 };
    let (lo, hi) = (mask as u32, (mask >> 32) as u32);
    let data = [
        CapData { effective: lo, permitted: lo, inheritable: 0 },
        CapData { effective: hi, permitted: hi, inheritable: 0 },
    ];
    // SAFETY: capset reads one header and the two-element data array version 3 requires.
    let r = unsafe { libc::syscall(libc::SYS_capset, &header as *const CapHeader, data.as_ptr()) };
    if r == -1 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// Clear the ambient capability set.
pub fn clear_ambient() -> io::Result<()> {
    // SAFETY: prctl with integer arguments only.
    let r = unsafe { libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_CLEAR_ALL as libc::c_ulong, 0, 0, 0) };
    if r == -1 {
        let e = io::Error::last_os_error();
        // EINVAL: kernel without ambient capabilities; nothing to clear.
        if e.raw_os_error() != Some(libc::EINVAL) {
            return Err(e);
        }
    }
    Ok(())
}

/// Set `no_new_privs`, so setuid binaries and file capabilities cannot raise privileges.
pub fn set_no_new_privs() -> io::Result<()> {
    // SAFETY: prctl with integer arguments only.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, 0, 0, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mask_is_dockers_with_the_device_filter() {
        assert_eq!(default_mask(true), 0xa804_25fb);
        assert_eq!(default_mask(false), 0xa004_25fb);
        assert_eq!(DEFAULT_CAPS.len(), 14);
    }

    #[test]
    fn probed_last_cap_matches_proc() {
        let probed = probe_last_cap();
        assert!(probed >= 40, "{probed}");
        if let Some(p) =
            fs::read_to_string("/proc/sys/kernel/cap_last_cap").ok().and_then(|s| s.trim().parse::<u32>().ok())
        {
            assert_eq!(probed, p);
            assert_eq!(last_cap(), p);
        }
    }

    #[test]
    fn no_new_privs_is_set_in_child() {
        // SAFETY: the child only calls async-signal-safe-ish std/libc functions then _exit.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let ok = set_no_new_privs().is_ok()
                && fs::read_to_string("/proc/self/status")
                    .is_ok_and(|s| s.lines().any(|l| l.trim() == "NoNewPrivs:\t1"));
            // SAFETY: terminate the forked child without running the test harness.
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        let mut status = 0;
        // SAFETY: waiting on our own child.
        assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0, "status {status}");
    }

    #[test]
    fn last_cap_is_sane() {
        let last = last_cap();
        assert!((CAP_SETFCAP..64).contains(&last), "{last}");
    }
}
