//! Bridge networking for tug: a small rtnetlink client, netns helpers, IPAM
//! and nftables glue. Synchronous; every call may block.

use std::fmt;
use std::io;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::str::FromStr;

pub mod bridge;
pub mod docker;
pub mod ipam;
pub mod netlink;
pub mod netns;
pub mod nft;

pub use bridge::{Attached, BridgeNet};
pub use ipam::Ipam;
pub use netlink::Netlink;
pub use nft::Nft;

/// Errors from the networking layer.
#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("bridge networking is unavailable: {0}")]
    Unavailable(String),
    #[error("no free addresses left in the subnet")]
    Exhausted,
    #[error("port already in use: {0}")]
    PortInUse(String),
    #[error("netlink {op} failed: {}", errno_message(.errno))]
    Netlink { op: &'static str, errno: i32 },
    #[error("nft: {0}")]
    Nft(String),
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: io::Error,
    },
    #[error("invalid network configuration: {0}")]
    Invalid(String),
}

fn errno_message(errno: &i32) -> String {
    io::Error::from_raw_os_error(*errno).to_string()
}

impl NetError {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        NetError::Io { context: context.into(), source }
    }
}

/// An IPv4 subnet, e.g. `172.29.0.0/16`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subnet {
    pub network: Ipv4Addr,
    pub prefix: u8,
}

impl Subnet {
    fn mask(&self) -> u32 {
        u32::MAX << (32 - u32::from(self.prefix))
    }

    /// The gateway address: network + 1.
    pub fn gateway(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.network) + 1)
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        u32::from(ip) & self.mask() == u32::from(self.network)
    }

    /// First address handed to a container: network + 2.
    pub fn first_host(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.network) + 2)
    }

    /// Last address handed to a container: broadcast - 1.
    pub fn last_host(&self) -> Ipv4Addr {
        let broadcast = u32::from(self.network) | !self.mask();
        Ipv4Addr::from(broadcast - 1)
    }
}

impl FromStr for Subnet {
    type Err = NetError;

    fn from_str(s: &str) -> Result<Self, NetError> {
        let bad = |why: &str| NetError::Invalid(format!("subnet {s:?}: {why}"));
        let (addr, prefix) = s.split_once('/').ok_or_else(|| bad("expected a.b.c.d/len"))?;
        let network: Ipv4Addr = addr.parse().map_err(|_| bad("invalid IPv4 address"))?;
        let prefix: u8 = prefix.parse().map_err(|_| bad("invalid prefix length"))?;
        if !(8..=29).contains(&prefix) {
            return Err(bad("prefix length must be between 8 and 29"));
        }
        let subnet = Subnet { network, prefix };
        if u32::from(network) & !subnet.mask() != 0 {
            return Err(bad("host bits must be zero"));
        }
        Ok(subnet)
    }
}

impl fmt::Display for Subnet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

/// Configuration of the bridge network. Everything is overridable so tests
/// can use isolated names.
#[derive(Debug, Clone)]
pub struct NetConfig {
    /// `<root>/network`.
    pub dir: PathBuf,
    pub bridge: String,
    pub subnet: Subnet,
    pub nft_table: String,
    pub nft_bin: PathBuf,
}

impl NetConfig {
    pub fn new(dir: PathBuf) -> Self {
        NetConfig {
            dir,
            bridge: "tug0".to_string(),
            subnet: Subnet { network: Ipv4Addr::new(172, 29, 0, 0), prefix: 16 },
            nft_table: "tug".to_string(),
            nft_bin: PathBuf::from("nft"),
        }
    }

    /// Bind-mount path of a container's network namespace.
    pub fn netns_path(&self, id: &str) -> PathBuf {
        self.dir.join("netns").join(id)
    }
}

/// Host-side veth name: `tug` + 7 hex chars. Takes the first 7 chars of a hex
/// ID; any other ID is hashed (FNV-1a) so the name is still stable.
pub fn veth_name(id: &str) -> String {
    let head: String = id.chars().take(7).collect();
    if head.len() == 7 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return format!("tug{}", head.to_ascii_lowercase());
    }
    let mut hash: u32 = 0x811c_9dc5;
    for b in id.bytes() {
        hash ^= u32::from(b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("tug{:07x}", hash & 0x0fff_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_parses_and_derives_gateway_and_hosts() {
        let s: Subnet = "172.29.0.0/16".parse().unwrap();
        assert_eq!(s.gateway(), Ipv4Addr::new(172, 29, 0, 1));
        assert_eq!(s.first_host(), Ipv4Addr::new(172, 29, 0, 2));
        assert_eq!(s.last_host(), Ipv4Addr::new(172, 29, 255, 254));
        assert_eq!(s.to_string(), "172.29.0.0/16");

        let s: Subnet = "172.31.250.0/24".parse().unwrap();
        assert_eq!(s.gateway(), Ipv4Addr::new(172, 31, 250, 1));
        assert_eq!(s.first_host(), Ipv4Addr::new(172, 31, 250, 2));
        assert_eq!(s.last_host(), Ipv4Addr::new(172, 31, 250, 254));

        for bad in ["172.29.0.5/16", "172.29.0.0/31", "10.0.0.0/7", "abc"] {
            assert!(bad.parse::<Subnet>().is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn subnet_contains() {
        let s: Subnet = "172.31.250.0/24".parse().unwrap();
        assert!(s.contains(Ipv4Addr::new(172, 31, 250, 77)));
        assert!(s.contains(Ipv4Addr::new(172, 31, 250, 1)));
        assert!(!s.contains(Ipv4Addr::new(172, 31, 251, 1)));
        assert!(!s.contains(Ipv4Addr::new(10, 0, 0, 1)));
    }

    #[test]
    fn veth_name_uses_first_seven_hex_chars() {
        let id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let name = veth_name(id);
        assert_eq!(name, "tug0123456");
        assert!(name.len() <= 15);
    }

    #[test]
    fn veth_name_hashes_non_hex_ids_stably() {
        let a = veth_name("web-1");
        assert_eq!(a, veth_name("web-1"));
        assert_ne!(a, veth_name("web-2"));
        for id in ["web-1", "web-2", "", "zzzzzzzzzz", "ab"] {
            let n = veth_name(id);
            let tail = n.strip_prefix("tug").unwrap();
            assert_eq!(tail.len(), 7, "{n}");
            assert!(tail.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')), "{n}");
        }
    }
}
