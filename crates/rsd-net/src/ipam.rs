//! Persistent address leases: a map from container ID to IPv4 address in
//! `<dir>/ipam.json`, guarded by `flock` on `<dir>/lock`.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{NetConfig, NetError, Subnet};

#[derive(Debug, Serialize, Deserialize)]
struct LeaseFile {
    subnet: String,
    leases: BTreeMap<String, Ipv4Addr>,
}

/// Lease map over one subnet. Every call locks, reads and (if it mutates)
/// atomically rewrites the file, so instances and processes can share it.
#[derive(Debug, Clone)]
pub struct Ipam {
    path: PathBuf,
    lock_path: PathBuf,
    subnet: Subnet,
}

/// Exclusive `flock`, released when dropped (closing the descriptor unlocks).
struct Lock(#[allow(dead_code)] File);

impl Ipam {
    pub fn new(cfg: &NetConfig) -> Self {
        Ipam { path: cfg.dir.join("ipam.json"), lock_path: cfg.dir.join("lock"), subnet: cfg.subnet }
    }

    /// Whether there is a lease file. Unlike the other calls, creates nothing.
    pub fn exists(&self) -> Result<bool, NetError> {
        self.path.try_exists().map_err(|e| NetError::io(format!("checking {}", self.path.display()), e))
    }

    /// Lease the lowest free address to `id`, or return the one it holds.
    pub fn allocate(&self, id: &str) -> Result<Ipv4Addr, NetError> {
        let _lock = self.lock()?;
        let mut file = self.read()?;
        if let Some(ip) = file.leases.get(id) {
            return Ok(*ip);
        }
        let used: HashSet<Ipv4Addr> = file.leases.values().copied().collect();
        let ip = (u32::from(self.subnet.first_host())..=u32::from(self.subnet.last_host()))
            .map(Ipv4Addr::from)
            .find(|ip| !used.contains(ip))
            .ok_or(NetError::Exhausted)?;
        file.leases.insert(id.to_string(), ip);
        self.write(&file)?;
        Ok(ip)
    }

    /// Drop the lease of `id`, if any.
    pub fn release(&self, id: &str) -> Result<(), NetError> {
        let _lock = self.lock()?;
        let mut file = self.read()?;
        if file.leases.remove(id).is_some() {
            self.write(&file)?;
        }
        Ok(())
    }

    pub fn lease(&self, id: &str) -> Result<Option<Ipv4Addr>, NetError> {
        Ok(self.leases()?.remove(id))
    }

    pub fn leases(&self) -> Result<BTreeMap<String, Ipv4Addr>, NetError> {
        let _lock = self.lock()?;
        Ok(self.read()?.leases)
    }

    fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    fn lock(&self) -> Result<Lock, NetError> {
        let context = || format!("locking {}", self.lock_path.display());
        fs::create_dir_all(self.dir()).map_err(|e| NetError::io(context(), e))?;
        // std opens every file with O_CLOEXEC.
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&self.lock_path)
            .map_err(|e| NetError::io(context(), e))?;
        loop {
            // SAFETY: flock takes a descriptor owned by `file`, which is open
            // for the whole call, and no pointers.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
                return Ok(Lock(file));
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(NetError::io(context(), err));
            }
        }
    }

    fn read(&self) -> Result<LeaseFile, NetError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(LeaseFile { subnet: self.subnet.to_string(), leases: BTreeMap::new() });
            }
            Err(e) => return Err(NetError::io(format!("reading {}", self.path.display()), e)),
        };
        let file: LeaseFile = serde_json::from_slice(&bytes)
            .map_err(|e| NetError::Invalid(format!("{} is corrupt: {e}", self.path.display())))?;
        if file.subnet != self.subnet.to_string() {
            return Err(NetError::Invalid(format!(
                "ipam.json is for subnet {}, configured {}",
                file.subnet, self.subnet
            )));
        }
        Ok(file)
    }

    fn write(&self, file: &LeaseFile) -> Result<(), NetError> {
        let context = || format!("writing {}", self.path.display());
        let bytes = serde_json::to_vec(file).map_err(|e| NetError::io(context(), e.into()))?;
        // The lock is held, so one fixed temporary name is enough.
        let tmp = self.path.with_extension("json.tmp");
        let replace = || -> io::Result<()> {
            let mut out = OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&tmp)?;
            out.write_all(&bytes)?;
            out.sync_all()?;
            fs::rename(&tmp, &self.path)?;
            File::open(self.dir())?.sync_all()
        };
        replace().map_err(|e| NetError::io(context(), e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(dir: &Path, subnet: &str) -> NetConfig {
        let mut cfg = NetConfig::new(dir.join("network"));
        cfg.subnet = subnet.parse().unwrap();
        cfg
    }

    fn ipam(dir: &Path) -> Ipam {
        Ipam::new(&config(dir, "172.31.250.0/24"))
    }

    fn ip(last: u8) -> Ipv4Addr {
        Ipv4Addr::new(172, 31, 250, last)
    }

    #[test]
    fn allocates_lowest_free_from_dot_two() {
        let dir = tempfile::tempdir().unwrap();
        let ipam = ipam(dir.path());
        assert_eq!(ipam.allocate("a").unwrap(), ip(2));
        assert_eq!(ipam.allocate("b").unwrap(), ip(3));
        assert_eq!(ipam.allocate("c").unwrap(), ip(4));
        ipam.release("b").unwrap();
        assert_eq!(ipam.allocate("d").unwrap(), ip(3));
    }

    #[test]
    fn allocate_is_idempotent_per_id() {
        let dir = tempfile::tempdir().unwrap();
        let ipam = ipam(dir.path());
        assert_eq!(ipam.allocate("a").unwrap(), ipam.allocate("a").unwrap());
        assert_eq!(ipam.leases().unwrap().len(), 1);
    }

    #[test]
    fn release_frees_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let ipam = ipam(dir.path());
        ipam.release("never").unwrap();
        ipam.allocate("a").unwrap();
        assert_eq!(ipam.lease("a").unwrap(), Some(ip(2)));
        ipam.release("a").unwrap();
        ipam.release("a").unwrap();
        assert_eq!(ipam.lease("a").unwrap(), None);
        assert_eq!(ipam.allocate("b").unwrap(), ip(2));
    }

    #[test]
    fn exhaustion_on_a_slash_29() {
        let dir = tempfile::tempdir().unwrap();
        let ipam = Ipam::new(&config(dir.path(), "10.1.0.0/29"));
        // .2 to .6: .1 is the gateway, .7 the broadcast address.
        for i in 0..5 {
            ipam.allocate(&format!("c{i}")).unwrap();
        }
        assert!(matches!(ipam.allocate("c5"), Err(NetError::Exhausted)));
        assert_eq!(ipam.allocate("c0").unwrap(), Ipv4Addr::new(10, 1, 0, 2));
    }

    #[test]
    fn persists_across_instances_and_rejects_subnet_change() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(ipam(dir.path()).allocate("a").unwrap(), ip(2));
        assert_eq!(ipam(dir.path()).lease("a").unwrap(), Some(ip(2)));
        let other = Ipam::new(&config(dir.path(), "10.1.0.0/24"));
        match other.allocate("b") {
            Err(NetError::Invalid(why)) => {
                assert_eq!(why, "ipam.json is for subnet 172.31.250.0/24, configured 10.1.0.0/24")
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn corrupt_file_is_an_error_not_a_reset() {
        let dir = tempfile::tempdir().unwrap();
        let ipam = ipam(dir.path());
        ipam.allocate("a").unwrap();
        fs::write(&ipam.path, b"{ not json").unwrap();
        assert!(matches!(ipam.allocate("b"), Err(NetError::Invalid(_))));
        assert!(matches!(ipam.release("a"), Err(NetError::Invalid(_))));
        assert_eq!(fs::read(&ipam.path).unwrap(), b"{ not json");
    }

    #[test]
    fn concurrent_allocations_never_collide() {
        let dir = tempfile::tempdir().unwrap();
        let addresses: Vec<Ipv4Addr> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|t| {
                    let dir = dir.path();
                    scope.spawn(move || {
                        let ipam = ipam(dir);
                        (0..8).map(|i| ipam.allocate(&format!("c{t}-{i}")).unwrap()).collect::<Vec<_>>()
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap()).collect()
        });
        assert_eq!(addresses.len(), 64);
        assert_eq!(addresses.iter().collect::<HashSet<_>>().len(), 64);
        assert_eq!(ipam(dir.path()).leases().unwrap().len(), 64);
    }
}
