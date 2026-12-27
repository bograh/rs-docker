//! A minimal rtnetlink client: just the link, address and route operations
//! bridge networking needs. The wire format is stable kernel ABI, so the
//! structs are encoded by hand.

use std::io;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;

use crate::NetError;
use crate::netns;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;

const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_NEWROUTE: u16 = 24;

const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_DUMP: u16 = 0x300;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;

const IFLA_IFNAME: u16 = 3;
const IFLA_MASTER: u16 = 10;
const IFLA_LINKINFO: u16 = 18;
const IFLA_NET_NS_FD: u16 = 28;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const VETH_INFO_PEER: u16 = 1;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const RTA_GATEWAY: u16 = 5;

const RT_TABLE_MAIN: u8 = 254;
const RTPROT_BOOT: u8 = 3;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RTN_UNICAST: u8 = 1;
const IFF_UP: u32 = 0x1;

/// Strips `NLA_F_NESTED` and `NLA_F_NET_BYTEORDER` from an attribute type.
const NLA_TYPE_MASK: u16 = 0x3fff;

const HEADER_LEN: usize = 16;
const IFINFOMSG_LEN: usize = 16;
const ATTR_HEADER_LEN: usize = 4;
const RECV_BUFFER: usize = 64 * 1024;
const RECV_TIMEOUT_SECS: libc::time_t = 3;

fn align4(len: usize) -> usize {
    (len + 3) & !3
}

/// Builds one netlink request. Payloads are small and bounded (interface
/// names and fixed-size values), so lengths always fit their fields.
struct MsgBuilder {
    buf: Vec<u8>,
}

impl MsgBuilder {
    fn header(ty: u16, flags: u16, seq: u32) -> Self {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&0u32.to_ne_bytes()); // length, patched by `finish`
        buf.extend_from_slice(&ty.to_ne_bytes());
        buf.extend_from_slice(&flags.to_ne_bytes());
        buf.extend_from_slice(&seq.to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes()); // port id: the kernel fills it in
        MsgBuilder { buf }
    }

    fn pad(&mut self) {
        self.buf.resize(align4(self.buf.len()), 0);
    }

    fn push_struct(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        self.pad();
    }

    fn attr(&mut self, ty: u16, data: &[u8]) {
        let len = (ATTR_HEADER_LEN + data.len()) as u16;
        self.buf.extend_from_slice(&len.to_ne_bytes());
        self.buf.extend_from_slice(&ty.to_ne_bytes());
        self.buf.extend_from_slice(data);
        self.pad();
    }

    fn attr_str(&mut self, ty: u16, value: &str) {
        let mut data = value.as_bytes().to_vec();
        data.push(0);
        self.attr(ty, &data);
    }

    fn nest_start(&mut self, ty: u16) -> usize {
        let pos = self.buf.len();
        self.attr(ty, &[]);
        pos
    }

    fn nest_end(&mut self, pos: usize) {
        let len = (self.buf.len() - pos) as u16;
        self.buf[pos..pos + 2].copy_from_slice(&len.to_ne_bytes());
    }

    fn finish(mut self) -> Vec<u8> {
        let len = self.buf.len() as u32;
        self.buf[..4].copy_from_slice(&len.to_ne_bytes());
        self.buf
    }
}

fn read_u16(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(buf.get(at..at + 2)?.try_into().ok()?))
}

fn read_u32(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

struct Msg<'a> {
    ty: u16,
    seq: u32,
    payload: &'a [u8],
}

/// Splits a datagram into messages, stopping at the first malformed length.
fn messages(mut buf: &[u8]) -> impl Iterator<Item = Msg<'_>> {
    std::iter::from_fn(move || {
        let len = read_u32(buf, 0)? as usize;
        let msg = Msg { ty: read_u16(buf, 4)?, seq: read_u32(buf, 8)?, payload: buf.get(HEADER_LEN..len)? };
        buf = buf.get(align4(len)..).unwrap_or_default();
        Some(msg)
    })
}

/// Iterates the `(type, value)` attributes of a payload.
fn attrs(mut buf: &[u8]) -> impl Iterator<Item = (u16, &[u8])> {
    std::iter::from_fn(move || {
        let len = usize::from(read_u16(buf, 0)?);
        let ty = read_u16(buf, 2)? & NLA_TYPE_MASK;
        let value = buf.get(ATTR_HEADER_LEN..len)?;
        buf = buf.get(align4(len)..).unwrap_or_default();
        Some((ty, value))
    })
}

#[derive(Debug, PartialEq, Eq)]
struct Link {
    index: u32,
    name: String,
    master: Option<u32>,
}

/// Parses the payload of an `RTM_NEWLINK` message.
fn parse_link(payload: &[u8]) -> Option<Link> {
    let index = read_u32(payload, 4)?;
    let mut name = None;
    let mut master = None;
    for (ty, value) in attrs(payload.get(IFINFOMSG_LEN..)?) {
        match ty {
            IFLA_IFNAME => {
                let end = value.iter().position(|&b| b == 0).unwrap_or(value.len());
                name = Some(String::from_utf8_lossy(&value[..end]).into_owned());
            }
            IFLA_MASTER => master = read_u32(value, 0),
            _ => {}
        }
    }
    Some(Link { index, name: name?, master })
}

/// Consumes one datagram of a reply. Links are appended to `links`; the
/// result is `Some` once the ACK, error or end of dump for `seq` is seen.
fn scan_reply(buf: &[u8], seq: u32, op: &'static str, links: &mut Vec<Link>) -> Option<Result<(), NetError>> {
    for msg in messages(buf).filter(|m| m.seq == seq) {
        match msg.ty {
            NLMSG_ERROR => {
                let Some(code) = read_u32(msg.payload, 0) else {
                    continue;
                };
                return Some(match code.cast_signed() {
                    0 => Ok(()),
                    e => Err(NetError::Netlink { op, errno: e.saturating_neg() }),
                });
            }
            // A failed dump reports a negative errno in the DONE payload.
            NLMSG_DONE => {
                return Some(match read_u32(msg.payload, 0).map(u32::cast_signed) {
                    Some(e) if e < 0 => Err(NetError::Netlink { op, errno: e.saturating_neg() }),
                    _ => Ok(()),
                });
            }
            RTM_NEWLINK => links.extend(parse_link(msg.payload)),
            _ => {}
        }
    }
    None
}

/// Treats `ignored` errnos as success.
fn tolerate(result: Result<Vec<Link>, NetError>, ignored: i32) -> Result<(), NetError> {
    match result {
        Err(NetError::Netlink { errno, .. }) if errno == ignored => Ok(()),
        other => other.map(drop),
    }
}

fn ifinfomsg(index: u32, flags: u32, change: u32) -> [u8; IFINFOMSG_LEN] {
    // family (AF_UNSPEC), pad and type stay zero.
    let mut b = [0; IFINFOMSG_LEN];
    b[4..8].copy_from_slice(&index.to_ne_bytes());
    b[8..12].copy_from_slice(&flags.to_ne_bytes());
    b[12..16].copy_from_slice(&change.to_ne_bytes());
    b
}

fn last_errno(context: &str) -> NetError {
    NetError::io(context, io::Error::last_os_error())
}

/// An rtnetlink socket. It operates on the network namespace it was created
/// in, whichever thread uses it.
pub struct Netlink {
    fd: OwnedFd,
    seq: u32,
}

impl Netlink {
    /// Opens a socket in the calling thread's network namespace.
    pub fn open() -> Result<Self, NetError> {
        // SAFETY: socket(2) takes no pointers.
        let raw = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE) };
        if raw < 0 {
            return Err(last_errno("netlink socket"));
        }
        // SAFETY: `raw` is a freshly opened descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };

        // SAFETY: sockaddr_nl is plain data, for which all zeroes is valid.
        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        // SAFETY: `addr` is a live sockaddr_nl and the length is its size.
        let rc = unsafe {
            libc::bind(fd.as_raw_fd(), (&raw const addr).cast(), size_of::<libc::sockaddr_nl>() as libc::socklen_t)
        };
        if rc < 0 {
            return Err(last_errno("netlink bind"));
        }

        let timeout = libc::timeval { tv_sec: RECV_TIMEOUT_SECS, tv_usec: 0 };
        // SAFETY: `timeout` is a live timeval and the length is its size.
        let rc = unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_RCVTIMEO,
                (&raw const timeout).cast(),
                size_of::<libc::timeval>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(last_errno("netlink receive timeout"));
        }
        Ok(Netlink { fd, seq: 0 })
    }

    /// Opens a socket inside the network namespace bound at `netns`.
    pub fn open_in(netns: &Path) -> Result<Self, NetError> {
        netns::run_in(netns, Netlink::open)?
    }

    /// Sends one request and reads replies until it is acknowledged, failed
    /// or the dump ends. Returns the links received on the way.
    fn call(
        &mut self,
        op: &'static str,
        ty: u16,
        flags: u16,
        body: impl FnOnce(&mut MsgBuilder),
    ) -> Result<Vec<Link>, NetError> {
        self.seq = self.seq.wrapping_add(1);
        let mut msg = MsgBuilder::header(ty, NLM_F_REQUEST | flags, self.seq);
        body(&mut msg);
        self.send(&msg.finish())?;

        let mut buf = vec![0; RECV_BUFFER];
        let mut links = Vec::new();
        loop {
            let n = self.recv(op, &mut buf)?;
            if let Some(result) = scan_reply(&buf[..n], self.seq, op, &mut links) {
                return result.map(|()| links);
            }
        }
    }

    fn send(&self, msg: &[u8]) -> Result<(), NetError> {
        loop {
            // SAFETY: the pointer and length describe the live slice `msg`.
            let n = unsafe { libc::send(self.fd.as_raw_fd(), msg.as_ptr().cast(), msg.len(), 0) };
            if n >= 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(NetError::io("netlink send", err));
            }
        }
    }

    fn recv(&self, op: &'static str, buf: &mut [u8]) -> Result<usize, NetError> {
        loop {
            // SAFETY: the pointer and length describe the live, writable `buf`.
            let n = unsafe { libc::recv(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), 0) };
            if let Ok(n) = usize::try_from(n) {
                return Ok(n);
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock => {
                    return Err(NetError::Netlink { op, errno: libc::ETIMEDOUT });
                }
                _ => return Err(NetError::io("netlink receive", err)),
            }
        }
    }

    /// The interface index of `name`, or `None` if there is no such link.
    pub fn link_index(&mut self, name: &str) -> Result<Option<u32>, NetError> {
        let reply = self.call("get link", RTM_GETLINK, NLM_F_ACK, |m| {
            m.push_struct(&ifinfomsg(0, 0, 0));
            m.attr_str(IFLA_IFNAME, name);
        });
        match reply {
            Ok(links) => Ok(links.first().map(|l| l.index)),
            Err(NetError::Netlink { errno: libc::ENODEV, .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Creates a bridge; an existing link of that name is left alone.
    pub fn add_bridge(&mut self, name: &str) -> Result<(), NetError> {
        let reply = self.call("add bridge", RTM_NEWLINK, NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL, |m| {
            m.push_struct(&ifinfomsg(0, 0, 0));
            m.attr_str(IFLA_IFNAME, name);
            let info = m.nest_start(IFLA_LINKINFO);
            m.attr(IFLA_INFO_KIND, b"bridge");
            m.nest_end(info);
        });
        tolerate(reply, libc::EEXIST)
    }

    /// Creates a veth pair with `host` here and `peer` directly inside
    /// `peer_netns`.
    pub fn add_veth(&mut self, host: &str, peer: &str, peer_netns: BorrowedFd<'_>) -> Result<(), NetError> {
        self.call("add veth", RTM_NEWLINK, NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL, |m| {
            m.push_struct(&ifinfomsg(0, 0, 0));
            m.attr_str(IFLA_IFNAME, host);
            let info = m.nest_start(IFLA_LINKINFO);
            m.attr(IFLA_INFO_KIND, b"veth");
            let data = m.nest_start(IFLA_INFO_DATA);
            let peer_info = m.nest_start(VETH_INFO_PEER);
            m.push_struct(&ifinfomsg(0, 0, 0));
            m.attr_str(IFLA_IFNAME, peer);
            m.attr(IFLA_NET_NS_FD, &peer_netns.as_raw_fd().to_ne_bytes());
            m.nest_end(peer_info);
            m.nest_end(data);
            m.nest_end(info);
        })
        .map(drop)
    }

    /// Enslaves the link `index` to the bridge `master`.
    pub fn set_master(&mut self, index: u32, master: u32) -> Result<(), NetError> {
        self.call("set master", RTM_NEWLINK, NLM_F_ACK, |m| {
            m.push_struct(&ifinfomsg(index, 0, 0));
            m.attr(IFLA_MASTER, &master.to_ne_bytes());
        })
        .map(drop)
    }

    pub fn set_up(&mut self, index: u32) -> Result<(), NetError> {
        self.call("set link up", RTM_NEWLINK, NLM_F_ACK, |m| {
            m.push_struct(&ifinfomsg(index, IFF_UP, IFF_UP));
        })
        .map(drop)
    }

    /// Assigns an address; already having it is fine.
    pub fn add_addr4(&mut self, index: u32, addr: Ipv4Addr, prefix: u8) -> Result<(), NetError> {
        let reply = self.call("add address", RTM_NEWADDR, NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL, |m| {
            // ifaddrmsg: family, prefixlen, flags, scope, index.
            let mut b = [0; 8];
            b[0] = libc::AF_INET as u8;
            b[1] = prefix;
            b[3] = RT_SCOPE_UNIVERSE;
            b[4..].copy_from_slice(&index.to_ne_bytes());
            m.push_struct(&b);
            m.attr(IFA_LOCAL, &addr.octets());
            m.attr(IFA_ADDRESS, &addr.octets());
        });
        tolerate(reply, libc::EEXIST)
    }

    /// Adds `default via gateway`; an existing default route is left alone.
    pub fn add_default_route4(&mut self, gateway: Ipv4Addr) -> Result<(), NetError> {
        let reply = self.call("add default route", RTM_NEWROUTE, NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL, |m| {
            // rtmsg: family, dst_len, src_len, tos, table, protocol,
            // scope, type, then 32 bits of flags.
            let mut b = [0; 12];
            b[0] = libc::AF_INET as u8;
            b[4] = RT_TABLE_MAIN;
            b[5] = RTPROT_BOOT;
            b[6] = RT_SCOPE_UNIVERSE;
            b[7] = RTN_UNICAST;
            m.push_struct(&b);
            m.attr(RTA_GATEWAY, &gateway.octets());
        });
        tolerate(reply, libc::EEXIST)
    }

    /// Deletes a link; a link that is already gone is fine.
    pub fn del_link(&mut self, index: u32) -> Result<(), NetError> {
        let reply = self.call("delete link", RTM_DELLINK, NLM_F_ACK, |m| {
            m.push_struct(&ifinfomsg(index, 0, 0));
        });
        tolerate(reply, libc::ENODEV)
    }

    /// `(index, name)` of every link enslaved to `master`.
    pub fn links_with_master(&mut self, master: u32) -> Result<Vec<(u32, String)>, NetError> {
        let links = self.call("dump links", RTM_GETLINK, NLM_F_DUMP, |m| {
            m.push_struct(&ifinfomsg(0, 0, 0));
        })?;
        Ok(links.into_iter().filter(|l| l.master == Some(master)).map(|l| (l.index, l.name)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_reply(seq: u32, code: i32) -> Vec<u8> {
        let mut m = MsgBuilder::header(NLMSG_ERROR, 0, seq);
        m.push_struct(&code.to_ne_bytes());
        m.push_struct(&[0; HEADER_LEN]); // echo of the request header
        m.finish()
    }

    fn parse_error_reply(buf: &[u8], seq: u32) -> Result<(), NetError> {
        scan_reply(buf, seq, "test", &mut Vec::new())
            .unwrap_or_else(|| Err(NetError::Invalid("incomplete netlink reply".into())))
    }

    #[test]
    fn msg_builder_pads_and_patches_lengths() {
        let mut m = MsgBuilder::header(RTM_NEWLINK, NLM_F_REQUEST, 7);
        let outer = m.nest_start(IFLA_LINKINFO);
        m.attr(IFLA_INFO_KIND, b"veth5"); // 4 + 5, padded to 12
        let inner = m.nest_start(IFLA_INFO_DATA);
        m.attr(1, &[1]); // 4 + 1, padded to 8
        m.nest_end(inner);
        m.nest_end(outer);
        let buf = m.finish();

        assert_eq!(buf.len(), HEADER_LEN + 4 + 12 + 12);
        assert_eq!(read_u32(&buf, 0), Some(buf.len() as u32));
        assert_eq!(read_u32(&buf, 8), Some(7));
        assert_eq!(read_u16(&buf, outer), Some(28));
        assert_eq!(read_u16(&buf, outer + 4), Some(9));
        assert_eq!(read_u16(&buf, inner), Some(12));
        assert_eq!(inner % 4, 0);

        let top: Vec<_> = attrs(&buf[HEADER_LEN..]).collect();
        assert_eq!(top.len(), 1);
        let nested: Vec<_> = attrs(top[0].1).collect();
        assert_eq!(nested[0], (IFLA_INFO_KIND, &b"veth5"[..]));
        assert_eq!(nested[1].0, IFLA_INFO_DATA);
        assert_eq!(attrs(nested[1].1).next(), Some((1, &[1u8][..])));
    }

    #[test]
    fn parse_error_reply_maps_errno() {
        assert!(matches!(parse_error_reply(&error_reply(1, -17), 1), Err(NetError::Netlink { errno: 17, .. })));
        assert!(parse_error_reply(&error_reply(1, 0), 1).is_ok());
        // Another request's ACK is not ours.
        assert!(parse_error_reply(&error_reply(2, 0), 1).is_err());

        let full = error_reply(1, -17);
        for len in 0..full.len() {
            assert!(parse_error_reply(&full[..len], 1).is_err(), "length {len}");
        }
        // A length smaller than the header must not be indexed.
        let mut bogus = full.clone();
        bogus[..4].copy_from_slice(&3u32.to_ne_bytes());
        assert!(parse_error_reply(&bogus, 1).is_err());
    }

    #[test]
    fn parse_link_dump_extracts_name_and_master() {
        let link = |index, name: &str, master: Option<u32>| {
            let mut m = MsgBuilder::header(RTM_NEWLINK, 0, 3);
            m.push_struct(&ifinfomsg(index, 0, 0));
            m.attr_str(IFLA_IFNAME, name);
            if let Some(master) = master {
                m.attr(IFLA_MASTER, &master.to_ne_bytes());
            }
            m.finish()
        };
        let mut dump = link(4, "tug0123456", Some(2));
        dump.extend(link(1, "lo", None));

        let mut links = Vec::new();
        assert!(scan_reply(&dump, 3, "test", &mut links).is_none());
        let done = MsgBuilder::header(NLMSG_DONE, 0, 3).finish();
        assert!(matches!(scan_reply(&done, 3, "test", &mut links), Some(Ok(()))));
        assert_eq!(
            links,
            [
                Link { index: 4, name: "tug0123456".into(), master: Some(2) },
                Link { index: 1, name: "lo".into(), master: None },
            ]
        );
    }
}
