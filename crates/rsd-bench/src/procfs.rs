//! Process lookup and resident memory from `/proc`.
use std::fs;

/// The kernel truncates `comm` to this many bytes.
const COMM_LEN: usize = 15;

/// Pids whose `comm` is one of `names` (each compared by its first 15 bytes).
pub fn pids_by_comm(names: &[&str]) -> Vec<u32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|pid: &u32| {
            // A process may vanish mid-scan.
            fs::read(format!("/proc/{pid}/comm")).is_ok_and(|comm| {
                let comm = comm.strip_suffix(b"\n").unwrap_or(&comm);
                names.iter().any(|name| comm == &name.as_bytes()[..name.len().min(COMM_LEN)])
            })
        })
        .collect()
}

/// `VmRSS` of a process; `None` if it is gone or is a kernel thread.
pub fn rss_kib(pid: u32) -> Option<u64> {
    parse_vmrss(&fs::read_to_string(format!("/proc/{pid}/status")).ok()?)
}

/// Summed `VmRSS` of every process matching `names`.
pub fn total_rss_kib(names: &[&str]) -> u64 {
    pids_by_comm(names).into_iter().filter_map(rss_kib).sum()
}

/// The `VmRSS:` value, in KiB, from the text of a `status` file.
fn parse_vmrss(status: &str) -> Option<u64> {
    status.lines().find_map(|line| line.strip_prefix("VmRSS:"))?.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vmrss_from_status_text() {
        let status = "Name:\trsdd\nVmPeak:\t   20000 kB\nVmRSS:\t    5124 kB\nThreads:\t4\n";
        assert_eq!(parse_vmrss(status), Some(5124));
        assert_eq!(parse_vmrss("Name:\tkthreadd\n"), None);
    }

    #[test]
    fn pids_by_comm_finds_self() {
        let comm = fs::read_to_string("/proc/self/comm").unwrap();
        let me = std::process::id();
        assert!(pids_by_comm(&[comm.trim_end()]).contains(&me));
        assert!(rss_kib(me).is_some_and(|kib| kib > 0));
    }
}
