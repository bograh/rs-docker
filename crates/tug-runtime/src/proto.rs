//! The shim control protocol, shared by `tug-shim` (server) and the daemon (client).
//!
//! Each message is a frame `[len:u32 BE][JSON]` on `shim.sock`. The client sends one
//! `Request` and reads one `Response`; `Attach` and `ExecStarted` responses carry one file
//! descriptor (SCM_RIGHTS) on the frame's first byte: a unix stream socket on which the shim
//! writes `logfmt` records (ending with an `Exit` record) and reads raw stdin bytes.
//! `Wait` is answered only once the container has exited.
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{IoContext, Result, RuntimeError, SetupError};
use crate::spec::{ExecSpec, RuntimeSpec};

pub const MAX_FRAME: usize = 1 << 20;
/// Room for this many descriptors in one received control message.
const MAX_FDS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    State,
    Kill {
        signal: i32,
    },
    /// Resize the container's pty.
    Resize {
        rows: u16,
        cols: u16,
    },
    /// Get a socket streaming the container's output and accepting its stdin.
    Attach,
    Exec {
        spec: ExecSpec,
    },
    ResizeExec {
        exec_id: u32,
        rows: u16,
        cols: u16,
    },
    /// Send `signal` to a running exec process (a healthcheck that timed out).
    KillExec {
        exec_id: u32,
        signal: i32,
    },
    /// Answered with `Exited` once the container has exited and been cleaned up.
    Wait,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Response {
    Ok,
    State {
        state: ShimState,
    },
    /// Carries one fd: the attach socket.
    Attached,
    /// Carries one fd: the exec socket.
    ExecStarted {
        exec_id: u32,
        pid: i32,
    },
    Exited {
        exit: ExitStatus,
    },
    Error {
        message: String,
        setup: Option<SetupError>,
    },
}

impl Response {
    pub fn from_error(e: &RuntimeError) -> Self {
        let setup = match e {
            RuntimeError::Setup(s) => Some(s.clone()),
            _ => None,
        };
        Response::Error { message: e.to_string(), setup }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShimState {
    pub shim_pid: i32,
    /// Host PID of the container's init process.
    pub pid: i32,
    /// Nanoseconds since the Unix epoch.
    pub started_at: u64,
    /// Set once the container has exited.
    pub exit: Option<ExitStatus>,
}

/// Contents of `exit.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitStatus {
    /// Exit status, or 128 + signal number when killed by a signal.
    pub code: i32,
    pub signal: Option<i32>,
    /// The cgroup recorded at least one OOM kill.
    pub oom_killed: bool,
    /// Nanoseconds since the Unix epoch.
    pub finished_at: u64,
}

impl ExitStatus {
    pub fn new(code: i32, signal: Option<i32>, oom_killed: bool, finished_at: u64) -> Self {
        Self { code, signal, oom_killed, finished_at }
    }
}

/// The single JSON line `tug-shim` prints on stdout once the container started (or failed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum StartReply {
    Started { pid: i32, shim_pid: i32, started_at: u64 },
    Failed { error: String, setup: Option<SetupError> },
}

pub fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>> {
    let body = serde_json::to_vec(msg)?;
    if body.len() > MAX_FRAME {
        return Err(RuntimeError::Protocol(format!("frame of {} bytes exceeds limit", body.len())));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decode the first frame in `buf`. `Ok(None)` means more bytes are needed.
pub fn decode_frame<T: DeserializeOwned>(buf: &[u8]) -> Result<Option<(T, usize)>> {
    let Some(len) = buf.first_chunk::<4>() else { return Ok(None) };
    let len = u32::from_be_bytes(*len) as usize;
    if len > MAX_FRAME {
        return Err(RuntimeError::Protocol(format!("frame of {len} bytes exceeds limit")));
    }
    let Some(body) = buf.get(4..4 + len) else { return Ok(None) };
    Ok(Some((serde_json::from_slice(body)?, 4 + len)))
}

/// Write `frame` to a stream socket, attaching `fds` (SCM_RIGHTS) to its first bytes.
///
/// `sock` must be in blocking mode: a partial write on a non-blocking socket cannot be
/// resumed here. More than `MAX_FDS` descriptors, or descriptors with an empty frame (there
/// would be no byte to carry them), are rejected with `InvalidInput`.
pub fn send_frame(sock: BorrowedFd<'_>, frame: &[u8], fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    if fds.len() > MAX_FDS {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "too many descriptors"));
    }
    if !fds.is_empty() && frame.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "descriptors need a non-empty frame"));
    }
    let mut sent = 0;
    if !fds.is_empty() {
        let raw: Vec<RawFd> = fds.iter().map(|f| f.as_raw_fd()).collect();
        let payload = mem::size_of_val(raw.as_slice()) as u32;
        // SAFETY: CMSG_SPACE is a pure size computation.
        let space = unsafe { libc::CMSG_SPACE(payload) } as usize;
        let mut control = vec![0u64; space.div_ceil(8)];
        let mut iov = libc::iovec { iov_base: frame.as_ptr() as *mut libc::c_void, iov_len: frame.len() };
        // SAFETY: msghdr is plain old data; all-zero is a valid empty header.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: msg_control points at `space` zeroed, 8-aligned bytes, enough for one
        // cmsghdr carrying `raw.len()` descriptors, so CMSG_FIRSTHDR is non-null and the data
        // copy stays inside the buffer.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(payload) as _;
            ptr::copy_nonoverlapping(raw.as_ptr(), libc::CMSG_DATA(cmsg).cast::<RawFd>(), raw.len());
        }
        sent = loop {
            // SAFETY: msg and everything it points to are alive for the call.
            let n = unsafe { libc::sendmsg(sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
            if n >= 0 {
                break n as usize;
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        };
    }
    while sent < frame.len() {
        let rest = &frame[sent..];
        // SAFETY: `rest` is a valid readable buffer of the given length.
        let n = unsafe { libc::send(sock.as_raw_fd(), rest.as_ptr().cast(), rest.len(), libc::MSG_NOSIGNAL) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        sent += n as usize;
    }
    Ok(())
}

/// Read up to `buf.len()` bytes, collecting any SCM_RIGHTS descriptors into `fds`
/// (received close-on-exec). Returns 0 at EOF.
pub fn recv_with_fds(sock: BorrowedFd<'_>, buf: &mut [u8], fds: &mut Vec<OwnedFd>) -> io::Result<usize> {
    // SAFETY: CMSG_SPACE is a pure size computation.
    let space = unsafe { libc::CMSG_SPACE((MAX_FDS * mem::size_of::<RawFd>()) as u32) } as usize;
    let mut control = vec![0u64; space.div_ceil(8)];
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    // SAFETY: msghdr is plain old data; all-zero is a valid empty header.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    msg.msg_controllen = space as _;
    let n = loop {
        // SAFETY: msg points at live buffers sized as declared.
        let n = unsafe { libc::recvmsg(sock.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 {
            break n as usize;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    };
    // SAFETY: the kernel filled msg_control with well-formed cmsghdrs within msg_controllen;
    // the CMSG_* macros walk exactly those, and each SCM_RIGHTS payload holds whole fds that
    // now belong to this process.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                let count = ((*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / mem::size_of::<RawFd>();
                for i in 0..count {
                    fds.push(OwnedFd::from_raw_fd(ptr::read_unaligned(data.add(i))));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "control message truncated"));
    }
    Ok(n)
}

/// A blocking client for one shim's control socket.
pub struct ShimClient {
    sock: UnixStream,
    buf: Vec<u8>,
    /// Set after any failed request: the stream may be desynchronised, so reconnect.
    broken: bool,
}

impl ShimClient {
    pub fn connect(path: &Path) -> Result<Self> {
        let sock = UnixStream::connect(path).ctx(format!("connect {}", path.display()))?;
        Ok(Self::from_stream(sock))
    }

    pub fn from_stream(sock: UnixStream) -> Self {
        Self { sock, buf: Vec::new(), broken: false }
    }

    /// Bound each read and write (None = block forever, the default).
    pub fn set_timeout(&self, timeout: Option<Duration>) -> Result<()> {
        self.sock.set_read_timeout(timeout).ctx("set read timeout")?;
        self.sock.set_write_timeout(timeout).ctx("set write timeout")
    }

    /// Send `req` and wait for its response and any descriptors passed with it.
    ///
    /// Any error (I/O, timeout, decode) makes the client unusable; later calls fail fast and
    /// the caller must reconnect.
    pub fn request(&mut self, req: &Request) -> Result<(Response, Vec<OwnedFd>)> {
        if self.broken {
            return Err(RuntimeError::Protocol("shim connection is unusable after an earlier error; reconnect".into()));
        }
        let res = self.request_inner(req);
        if res.is_err() {
            self.broken = true;
            self.buf.clear();
        }
        res
    }

    fn request_inner(&mut self, req: &Request) -> Result<(Response, Vec<OwnedFd>)> {
        let frame = encode_frame(req)?;
        send_frame(self.sock.as_fd(), &frame, &[]).ctx("send request")?;
        let mut fds = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            if let Some((resp, used)) = decode_frame::<Response>(&self.buf)? {
                self.buf.drain(..used);
                return Ok((resp, fds));
            }
            let n = recv_with_fds(self.sock.as_fd(), &mut chunk, &mut fds).ctx("read response")?;
            if n == 0 {
                return Err(RuntimeError::Protocol("shim closed the connection".into()));
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }
}

/// Atomically write `exit.json` (temp file, fsync, rename, fsync of the directory).
pub fn write_exit_file(path: &Path, exit: &ExitStatus) -> io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let res = write_exit_tmp(&tmp, path, exit);
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res?;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    File::open(dir)?.sync_all()
}

fn write_exit_tmp(tmp: &Path, path: &Path, exit: &ExitStatus) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(exit).map_err(io::Error::other)?;
    let mut f = File::create(tmp)?;
    f.write_all(&data)?;
    f.sync_all()?;
    fs::rename(tmp, path)
}

/// Read `exit.json`; `None` if it does not exist (the container has not exited).
pub fn read_exit_file(path: &Path) -> Result<Option<ExitStatus>> {
    match fs::read(path) {
        Ok(b) => Ok(Some(serde_json::from_slice(&b)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(RuntimeError::Io { context: format!("read {}", path.display()), source: e }),
    }
}

/// Longest start reply accepted from the shim.
const MAX_REPLY: u64 = 64 * 1024;
/// How long `launch_shim` waits for the shim's reply.
const LAUNCH_DEADLINE: Duration = Duration::from_secs(30);

/// Kills and reaps the child on drop unless disarmed.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn child(&mut self) -> Option<&mut Child> {
        self.0.as_mut()
    }
    fn disarm(&mut self) -> Option<Child> {
        self.0.take()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(c) = self.0.as_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Run the shim binary with `spec` on its stdin and return its start reply. Returns once
/// the shim has detached and reported; the container keeps running under it.
///
/// The shim must close or redirect its stdout before detaching: the reply ends at EOF, and a
/// container inheriting the pipe would stall the launch until the deadline.
pub fn launch_shim(shim_bin: &Path, spec: &RuntimeSpec) -> Result<StartReply> {
    launch_shim_with(Command::new(shim_bin), spec)
}

/// `launch_shim` with a caller-built command (tests substitute a fake shim).
pub fn launch_shim_with(cmd: Command, spec: &RuntimeSpec) -> Result<StartReply> {
    launch_shim_deadline(cmd, spec, LAUNCH_DEADLINE)
}

fn launch_shim_deadline(mut cmd: Command, spec: &RuntimeSpec, deadline: Duration) -> Result<StartReply> {
    let json = serde_json::to_vec(spec)?;
    let start = Instant::now();
    let child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ctx("spawn shim")?;
    let mut guard = ChildGuard(Some(child));
    let (stdin, stdout) = match guard.child() {
        Some(c) => (c.stdin.take(), c.stdout.take()),
        None => (None, None),
    };
    let (Some(mut stdin), Some(stdout)) = (stdin, stdout) else {
        return Err(RuntimeError::Protocol("shim stdio missing".into()));
    };
    // The shim may reply and exit without reading its stdin (EPIPE here); its reply wins.
    // Writing off-thread also keeps a shim that never reads from blocking us.
    thread::spawn(move || {
        let _ = stdin.write_all(&json);
    });
    // EOF arrives once the detached shim closes its copy of stdout after replying.
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut out = Vec::new();
        let r = stdout.take(MAX_REPLY + 1).read_to_end(&mut out).map(|_| out);
        let _ = tx.send(r);
    });
    let out = match rx.recv_timeout(deadline.saturating_sub(start.elapsed())) {
        Ok(r) => r.ctx("read shim reply")?,
        Err(_) => return Err(RuntimeError::Protocol(format!("no start reply from shim within {deadline:?}"))),
    };
    if out.len() as u64 > MAX_REPLY {
        return Err(RuntimeError::Protocol("shim start reply too large".into()));
    }
    let line = String::from_utf8_lossy(&out);
    let line = line.trim();
    if line.is_empty() {
        // No reply: the launcher should be exiting; reap it, killing it at the deadline.
        let status = loop {
            if let Some(st) = guard.child().map(|c| c.try_wait().ctx("wait for shim launcher")).transpose()?.flatten() {
                break st;
            }
            if start.elapsed() >= deadline {
                return Err(RuntimeError::Protocol("shim closed stdout without a start reply and did not exit".into()));
            }
            thread::sleep(Duration::from_millis(5));
        };
        return Err(RuntimeError::Protocol(format!("shim exited ({status}) without a start reply")));
    }
    let reply = serde_json::from_str(line)?;
    // A valid reply: never kill the shim (it may be the detached process itself); just reap
    // the launcher whenever it exits.
    if let Some(mut child) = guard.disarm() {
        thread::spawn(move || {
            let _ = child.wait();
        });
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn frames_roundtrip_and_report_partial() {
        let f = encode_frame(&Request::Kill { signal: 15 }).unwrap();
        assert_eq!(&f[4..], br#"{"op":"kill","signal":15}"#);
        assert_eq!(u32::from_be_bytes([f[0], f[1], f[2], f[3]]) as usize, f.len() - 4);
        let (r, used) = decode_frame::<Request>(&f).unwrap().unwrap();
        assert_eq!((r, used), (Request::Kill { signal: 15 }, f.len()));
        assert!(decode_frame::<Request>(&f[..3]).unwrap().is_none());
        let f = encode_frame(&Request::KillExec { exec_id: 7, signal: 9 }).unwrap();
        assert_eq!(&f[4..], br#"{"op":"kill_exec","exec_id":7,"signal":9}"#);
        assert_eq!(decode_frame::<Request>(&f).unwrap().unwrap().0, Request::KillExec { exec_id: 7, signal: 9 });
        assert!(decode_frame::<Request>(&f[..f.len() - 1]).unwrap().is_none());
        let huge = ((MAX_FRAME + 1) as u32).to_be_bytes();
        assert!(matches!(decode_frame::<Request>(&huge), Err(RuntimeError::Protocol(_))));
    }

    #[test]
    fn wire_shapes() {
        let exit = ExitStatus::new(137, Some(9), true, 5);
        assert_eq!(
            serde_json::to_string(&Response::Exited { exit }).unwrap(),
            r#"{"status":"exited","exit":{"code":137,"signal":9,"oom_killed":true,"finished_at":5}}"#
        );
        assert_eq!(
            serde_json::to_string(&StartReply::Started { pid: 1, shim_pid: 2, started_at: 3 }).unwrap(),
            r#"{"result":"started","pid":1,"shim_pid":2,"started_at":3}"#
        );
        let r = Response::from_error(&RuntimeError::Setup(SetupError::not_found("x")));
        let Response::Error { setup: Some(s), .. } = r else { panic!("expected setup error") };
        assert_eq!(s.exit_code(), 127);
    }

    #[test]
    fn client_receives_response_with_fd() {
        let (client_end, server_end) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 64];
            let req = loop {
                if let Some((req, _)) = decode_frame::<Request>(&buf).unwrap() {
                    break req;
                }
                let n = (&server_end).read(&mut chunk).unwrap();
                buf.extend_from_slice(&chunk[..n]);
            };
            assert_eq!(req, Request::Attach);
            let (passed, keep) = UnixStream::pair().unwrap();
            let frame = encode_frame(&Response::Attached).unwrap();
            send_frame(server_end.as_fd(), &frame, &[passed.as_fd()]).unwrap();
            keep
        });
        let mut client = ShimClient::from_stream(client_end);
        let (resp, mut fds) = client.request(&Request::Attach).unwrap();
        assert_eq!(resp, Response::Attached);
        assert_eq!(fds.len(), 1);
        let mut passed = UnixStream::from(fds.remove(0));
        let mut keep = server.join().unwrap();
        passed.write_all(b"ping").unwrap();
        let mut got = [0u8; 4];
        keep.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"ping");
    }

    #[test]
    fn exit_file_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("exit.json");
        assert_eq!(read_exit_file(&p).unwrap(), None);
        let e = ExitStatus::new(3, None, false, 99);
        write_exit_file(&p, &e).unwrap();
        assert_eq!(read_exit_file(&p).unwrap(), Some(e));
        assert!(!dir.path().join("exit.json.tmp").exists());
    }

    fn spec() -> RuntimeSpec {
        serde_json::from_str(
            r#"{"id":"a","state_dir":"/s","rootfs":"/r","cgroup":"/c","hostname":"h",
                "process":{"args":["true"],"cwd":"/"},"network":{"mode":"none"}}"#,
        )
        .unwrap()
    }

    #[test]
    fn launch_reads_reply_from_fake_shim() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", r#"cat >/dev/null; echo '{"result":"started","pid":42,"shim_pid":43,"started_at":7}'"#]);
        let reply = launch_shim_with(cmd, &spec()).unwrap();
        assert_eq!(reply, StartReply::Started { pid: 42, shim_pid: 43, started_at: 7 });
    }

    #[test]
    fn launch_without_reply_is_protocol_error() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "cat >/dev/null; exit 3"]);
        assert!(matches!(launch_shim_with(cmd, &spec()), Err(RuntimeError::Protocol(_))));
    }

    fn alive(pid: &str) -> bool {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    fn wait_gone(pid: &str) -> bool {
        for _ in 0..200 {
            if !alive(pid) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn launch_prefers_reply_over_epipe_and_leaves_no_zombie() {
        let dir = tempfile::tempdir().unwrap();
        let pidf = dir.path().join("pid");
        let mut big = spec();
        big.hostname = "h".repeat(512 * 1024);
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(format!(r#"echo $$ > {}; echo '{{"result":"failed","error":"boom","setup":null}}'"#, pidf.display()));
        let reply = launch_shim_with(cmd, &big).unwrap();
        assert_eq!(reply, StartReply::Failed { error: "boom".into(), setup: None });
        let pid = fs::read_to_string(&pidf).unwrap();
        assert!(wait_gone(pid.trim()), "launcher left a zombie");
    }

    #[test]
    fn launch_times_out_kills_and_reaps() {
        let dir = tempfile::tempdir().unwrap();
        let pidf = dir.path().join("pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c").arg(format!("echo $$ > {}; sleep 60 & wait", pidf.display()));
        let t = Instant::now();
        let r = launch_shim_deadline(cmd, &spec(), Duration::from_millis(300));
        assert!(matches!(r, Err(RuntimeError::Protocol(_))));
        assert!(t.elapsed() < Duration::from_secs(5));
        let pid = fs::read_to_string(&pidf).unwrap();
        assert!(wait_gone(pid.trim()), "launcher left a zombie");
    }

    #[test]
    fn launch_rejects_oversized_reply() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "cat >/dev/null; head -c 200000 /dev/zero | tr '\\0' a"]);
        assert!(matches!(launch_shim_with(cmd, &spec()), Err(RuntimeError::Protocol(_))));
    }

    #[test]
    fn client_is_poisoned_after_timeout() {
        let (client_end, server_end) = UnixStream::pair().unwrap();
        let mut client = ShimClient::from_stream(client_end);
        client.set_timeout(Some(Duration::from_millis(50))).unwrap();
        assert!(client.request(&Request::State).is_err());
        let frame = encode_frame(&Response::Ok).unwrap();
        send_frame(server_end.as_fd(), &frame, &[]).unwrap();
        let err = client.request(&Request::State).unwrap_err();
        assert!(err.to_string().contains("unusable"), "{err}");
    }

    #[test]
    fn send_frame_rejects_bad_fd_usage() {
        let (a, b) = UnixStream::pair().unwrap();
        let e = send_frame(a.as_fd(), &[], &[b.as_fd()]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        let many = vec![b.as_fd(); MAX_FDS + 1];
        let e = send_frame(a.as_fd(), b"x", &many).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn failed_exit_write_leaves_no_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("exit.json");
        fs::create_dir(&p).unwrap(); // rename onto a directory fails
        assert!(write_exit_file(&p, &ExitStatus::new(1, None, false, 1)).is_err());
        assert!(!dir.path().join("exit.json.tmp").exists());
    }
}
