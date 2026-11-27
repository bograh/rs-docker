//! The shim's event loop: one `poll()` over SIGCHLD, the control socket and its clients,
//! the container's output and attach clients.
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::time::{Duration, Instant};

use rsd_runtime::cgroup::Cgroup;
use rsd_runtime::logfmt::{self, Stream};
use rsd_runtime::process::{self, ContainerIo, Process};
use rsd_runtime::proto::{self, ExitStatus, Request, Response, ShimState, StartReply};
use rsd_runtime::spec::RuntimeSpec;
use rsd_runtime::{IoContext, Result, RuntimeError, overlay, sys};

use crate::os;

/// After the container exits, keep draining its output for at most this long.
const DRAIN_GRACE: Duration = Duration::from_millis(2000);
const BUF_SIZE: usize = 32 * 1024;
/// Longest a control-socket reply may block before the connection is dropped.
const CONN_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const POLLIN: i16 = libc::POLLIN;
const POLLOUT: i16 = libc::POLLOUT;

/// The shim's side of one process's stdio.
struct Pipes {
    /// Where client input goes: stdin pipe or (a dup of) the pty master.
    input: Option<OwnedFd>,
    /// Input queued while the process is not reading.
    pending: Vec<u8>,
    /// Close `input` once `pending` is flushed (client sent EOF).
    close_input: bool,
    /// [stdout, stderr]; in TTY mode only stdout (the pty master) is set.
    outputs: [Option<OwnedFd>; 2],
    tty: bool,
}

impl Pipes {
    fn new(io: ContainerIo, stdin_open: bool) -> io::Result<Self> {
        let tty = io.pty_master.is_some();
        let (input, outputs) = match io.pty_master {
            Some(master) => {
                sys::set_nonblocking(master.as_fd(), true)?;
                let input = if stdin_open { Some(master.try_clone()?) } else { None };
                (input, [Some(master), None])
            }
            None => {
                if let Some(stdin) = &io.stdin {
                    sys::set_nonblocking(stdin.as_fd(), true)?;
                }
                (io.stdin, [io.stdout, io.stderr])
            }
        };
        Ok(Self { input, pending: Vec::new(), close_input: false, outputs, tty })
    }

    fn outputs_open(&self) -> bool {
        self.outputs.iter().any(Option::is_some)
    }

    /// The pty master, for window-size changes.
    fn tty_fd(&self) -> Option<&OwnedFd> {
        if self.tty { self.outputs[0].as_ref() } else { None }
    }

    fn queue_input(&mut self, data: &[u8]) {
        if self.input.is_some() {
            self.pending.extend_from_slice(data);
            self.flush_input();
        }
    }

    /// Client EOF: close the process's stdin once queued input is written. A pty has no
    /// separate stdin to close, so TTY input just stops.
    fn end_input(&mut self) {
        self.close_input = true;
        self.flush_input();
    }

    fn flush_input(&mut self) {
        let Some(fd) = &self.input else {
            self.pending.clear();
            return;
        };
        while !self.pending.is_empty() {
            match sys::write(fd.as_fd(), &self.pending) {
                Ok(n) => {
                    self.pending.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(_) => {
                    self.input = None;
                    self.pending.clear();
                    return;
                }
            }
        }
        if self.close_input {
            self.input = None;
        }
    }
}

/// A connected attach/exec stream socket (non-blocking on our side).
struct Client {
    sock: UnixStream,
    /// False once the client shut down its write side.
    input_open: bool,
}

impl Client {
    fn new(sock: UnixStream) -> io::Result<Self> {
        sock.set_nonblocking(true)?;
        Ok(Self { sock, input_open: true })
    }

    /// Send a record batch; a client that cannot keep up is dropped (returns false).
    fn send(&self, data: &[u8]) -> bool {
        (&self.sock).write_all(data).is_ok()
    }
}

/// A control-socket connection with its unparsed input.
struct Conn {
    sock: UnixStream,
    buf: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Token {
    Signal,
    Listener,
    InitPidfd,
    InitOut(usize),
    InitIn,
    Conn(usize),
    Attach(usize),
}

pub struct Shim {
    spec: RuntimeSpec,
    listener: UnixListener,
    sigfd: OwnedFd,
    log: File,
    init: Process,
    pipes: Pipes,
    started_at: u64,
    exit: Option<ExitStatus>,
    exited_at: Option<Instant>,
    conns: Vec<Option<Conn>>,
    waiters: Vec<UnixStream>,
    attached: Vec<Option<Client>>,
    buf: Vec<u8>,
}

impl Shim {
    /// Open the log, bind `shim.sock`, and start the container.
    pub fn start(spec: RuntimeSpec) -> Result<Self> {
        let log = os::open_log(&spec.log_path()).ctx("open container log")?;
        let sock_path = spec.socket_path();
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).ctx(format!("bind {}", sock_path.display()))?;
        let started = (|| -> Result<(OwnedFd, Process, Pipes)> {
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).ctx("chmod shim.sock")?;
            listener.set_nonblocking(true).ctx("set listener non-blocking")?;
            let sigfd = os::sigchld_fd().ctx("signalfd")?;
            let mut init = process::spawn(&spec)?;
            let pipes = Pipes::new(mem::take(&mut init.io), spec.process.stdin).ctx("configure container stdio")?;
            Ok((sigfd, init, pipes))
        })();
        let (sigfd, init, pipes) = match started {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_file(&sock_path);
                return Err(e);
            }
        };
        Ok(Self {
            spec,
            listener,
            sigfd,
            log,
            init,
            pipes,
            started_at: logfmt::now_nanos(),
            exit: None,
            exited_at: None,
            conns: Vec::new(),
            waiters: Vec::new(),
            attached: Vec::new(),
            buf: vec![0; BUF_SIZE],
        })
    }

    pub fn start_reply(&self) -> StartReply {
        StartReply::Started { pid: self.init.pid, shim_pid: std::process::id() as i32, started_at: self.started_at }
    }

    /// Serve until the container has exited and its output is drained; then write
    /// `exit.json`, clean up and answer waiters. Returns the shim's exit code.
    pub fn run(mut self) -> i32 {
        while !self.finished() {
            let (mut fds, tokens) = self.poll_set();
            let timeout = if self.exit.is_some() { 100 } else { -1 };
            if let Err(e) = sys::poll(&mut fds, timeout) {
                eprintln!("rsd-shim: poll: {e}");
                break;
            }
            let ready: Vec<(Token, i16)> =
                fds.iter().zip(&tokens).filter(|(f, _)| f.revents != 0).map(|(f, t)| (*t, f.revents)).collect();
            for (token, revents) in ready {
                self.dispatch(token, revents);
            }
            self.conns.retain(Option::is_some);
            self.attached.retain(Option::is_some);
        }
        self.finish()
    }

    fn finished(&self) -> bool {
        self.exit.is_some()
            && (!self.pipes.outputs_open() || self.exited_at.is_some_and(|t| t.elapsed() >= DRAIN_GRACE))
    }

    fn poll_set(&self) -> (Vec<libc::pollfd>, Vec<Token>) {
        let mut fds = Vec::new();
        let mut tokens = Vec::new();
        let mut add = |fd: RawFd, events: i16, token: Token| {
            fds.push(libc::pollfd { fd, events, revents: 0 });
            tokens.push(token);
        };
        add(self.sigfd.as_raw_fd(), POLLIN, Token::Signal);
        add(self.listener.as_raw_fd(), POLLIN, Token::Listener);
        if self.exit.is_none() {
            add(self.init.pidfd.as_raw_fd(), POLLIN, Token::InitPidfd);
        }
        for (k, out) in self.pipes.outputs.iter().enumerate() {
            if let Some(fd) = out {
                add(fd.as_raw_fd(), POLLIN, Token::InitOut(k));
            }
        }
        if let (Some(fd), false) = (&self.pipes.input, self.pipes.pending.is_empty()) {
            add(fd.as_raw_fd(), POLLOUT, Token::InitIn);
        }
        for (i, conn) in self.conns.iter().enumerate() {
            if let Some(c) = conn {
                add(c.sock.as_raw_fd(), POLLIN, Token::Conn(i));
            }
        }
        // Stop reading client input while earlier input is still queued (backpressure);
        // events = 0 still reports hang-ups.
        let take_input = self.pipes.pending.is_empty();
        for (i, client) in self.attached.iter().enumerate() {
            if let Some(c) = client {
                let events = if c.input_open && take_input { POLLIN } else { 0 };
                add(c.sock.as_raw_fd(), events, Token::Attach(i));
            }
        }
        (fds, tokens)
    }

    fn dispatch(&mut self, token: Token, revents: i16) {
        match token {
            Token::Signal => self.on_sigchld(),
            Token::Listener => self.accept(),
            Token::InitPidfd => self.on_init_exit(),
            Token::InitOut(k) => self.read_init_output(k),
            Token::InitIn => self.pipes.flush_input(),
            Token::Conn(i) => self.read_conn(i),
            Token::Attach(i) => self.read_attach(i, revents),
        }
    }

    /// Reap whatever exited: the init through its pidfd (to keep its status), anything
    /// else (re-parented orphans) directly.
    fn on_sigchld(&mut self) {
        os::drain_signalfd(&self.sigfd);
        for _ in 0..1024 {
            let Some(pid) = os::peek_exited_child() else { break };
            if pid == self.init.pid && self.exit.is_none() {
                self.on_init_exit();
            } else {
                os::reap(pid);
            }
        }
    }

    fn on_init_exit(&mut self) {
        if self.exit.is_some() {
            return;
        }
        let status = match self.init.try_wait() {
            Ok(Some(ws)) => (ws.code, ws.signal),
            Ok(None) => return,
            Err(e) => {
                eprintln!("rsd-shim: wait for container: {e}");
                (255, None)
            }
        };
        let oom = Cgroup::open(&self.spec.cgroup).oom_killed();
        self.exit = Some(ExitStatus::new(status.0, status.1, oom, logfmt::now_nanos()));
        self.exited_at = Some(Instant::now());
    }

    fn accept(&mut self) {
        while let Ok((sock, _)) = self.listener.accept() {
            // Accepted sockets are blocking (as `send_frame` requires); bound each reply
            // write so a client that never reads cannot stall the loop.
            if sock.set_write_timeout(Some(CONN_WRITE_TIMEOUT)).is_err() {
                continue;
            }
            self.conns.push(Some(Conn { sock, buf: Vec::new() }));
        }
    }

    fn read_init_output(&mut self, k: usize) {
        let stream = if k == 0 { Stream::Stdout } else { Stream::Stderr };
        let Some(fd) = &self.pipes.outputs[k] else { return };
        match sys::read(fd.as_fd(), &mut self.buf) {
            Ok(0) => self.pipes.outputs[k] = None,
            Ok(n) => {
                let mut rec = Vec::with_capacity(n + logfmt::HEADER_LEN);
                logfmt::encode(stream, logfmt::now_nanos(), &self.buf[..n], &mut rec);
                if let Err(e) = self.log.write_all(&rec) {
                    eprintln!("rsd-shim: write log: {e}");
                }
                for slot in self.attached.iter_mut() {
                    if slot.as_ref().is_some_and(|c| !c.send(&rec)) {
                        *slot = None;
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            // EIO: the pty's last slave descriptor closed.
            Err(_) => self.pipes.outputs[k] = None,
        }
    }

    fn read_conn(&mut self, i: usize) {
        let mut chunk = [0u8; 4096];
        let Some(conn) = self.conns[i].as_mut() else { return };
        match (&conn.sock).read(&mut chunk) {
            Ok(0) | Err(_) => {
                self.conns[i] = None;
                return;
            }
            Ok(n) => conn.buf.extend_from_slice(&chunk[..n]),
        }
        loop {
            let Some(conn) = self.conns[i].as_mut() else { return };
            let req = match proto::decode_frame::<Request>(&conn.buf) {
                Ok(Some((req, used))) => {
                    conn.buf.drain(..used);
                    req
                }
                Ok(None) => return,
                Err(_) => {
                    self.conns[i] = None;
                    return;
                }
            };
            // Every Wait is answered by `finish`, after exit.json and cleanup, so a waiter
            // can rely on both.
            if req == Request::Wait {
                if let Some(c) = self.conns[i].take() {
                    self.waiters.push(c.sock);
                }
                return;
            }
            let (resp, fds) = self.handle(req);
            let Some(conn) = self.conns[i].as_ref() else { return };
            let borrowed: Vec<BorrowedFd<'_>> = fds.iter().map(|f| f.as_fd()).collect();
            let sent = proto::encode_frame(&resp)
                .map_err(|e| io::Error::other(e.to_string()))
                .and_then(|frame| proto::send_frame(conn.sock.as_fd(), &frame, &borrowed));
            if sent.is_err() {
                self.conns[i] = None;
                return;
            }
        }
    }

    fn handle(&mut self, req: Request) -> (Response, Vec<OwnedFd>) {
        let result = match req {
            Request::State => Ok(Response::State { state: self.state() }),
            Request::Kill { signal } => self.kill(signal),
            Request::Resize { rows, cols } => resize(self.pipes.tty_fd(), rows, cols),
            // Parked in `read_conn` and answered in `finish`.
            Request::Wait => Err(RuntimeError::InvalidRequest("wait is answered on exit".into())),
            Request::Attach => return self.attach(),
            Request::Exec { .. } | Request::ResizeExec { .. } => {
                Err(RuntimeError::InvalidRequest("exec is not supported by this shim".into()))
            }
        };
        (result.unwrap_or_else(|e| Response::from_error(&e)), Vec::new())
    }

    fn state(&self) -> ShimState {
        ShimState {
            shim_pid: std::process::id() as i32,
            pid: self.init.pid,
            started_at: self.started_at,
            exit: self.exit.clone(),
        }
    }

    fn kill(&self, signal: i32) -> Result<Response> {
        if self.exit.is_some() {
            return Err(RuntimeError::NotRunning);
        }
        self.init.signal(signal)?;
        Ok(Response::Ok)
    }

    fn attach(&mut self) -> (Response, Vec<OwnedFd>) {
        if self.exit.is_some() {
            return (Response::from_error(&RuntimeError::NotRunning), Vec::new());
        }
        let pair = UnixStream::pair().and_then(|(ours, theirs)| Ok((Client::new(ours)?, theirs)));
        match pair {
            Ok((client, theirs)) => {
                self.attached.push(Some(client));
                (Response::Attached, vec![OwnedFd::from(theirs)])
            }
            Err(e) => (Response::from_error(&RuntimeError::Io { context: "socketpair".into(), source: e }), Vec::new()),
        }
    }

    fn read_attach(&mut self, i: usize, revents: i16) {
        let Some(client) = self.attached[i].as_mut() else { return };
        if revents & POLLIN != 0 && client.input_open {
            match (&client.sock).read(&mut self.buf) {
                Ok(0) => {
                    client.input_open = false;
                    self.pipes.end_input();
                }
                Ok(n) => self.pipes.queue_input(&self.buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => self.attached[i] = None,
            }
            return;
        }
        if revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            self.attached[i] = None;
        }
    }

    fn finish(self) -> i32 {
        let exit = self.exit.clone().unwrap_or_else(|| ExitStatus::new(255, None, false, logfmt::now_nanos()));
        if let Err(e) = proto::write_exit_file(&self.spec.exit_path(), &exit) {
            eprintln!("rsd-shim: write exit.json: {e}");
        }
        let _ = self.log.sync_all();
        if self.spec.cleanup.remove_cgroup
            && let Err(e) = Cgroup::open(&self.spec.cgroup).remove()
        {
            eprintln!("rsd-shim: {e}");
        }
        if self.spec.cleanup.unmount_rootfs
            && let Err(e) = overlay::unmount(&self.spec.rootfs)
        {
            eprintln!("rsd-shim: {e}");
        }
        let _ = fs::remove_file(self.spec.socket_path());
        if let Ok(frame) = proto::encode_frame(&Response::Exited { exit: exit.clone() }) {
            for w in &self.waiters {
                let _ = proto::send_frame(w.as_fd(), &frame, &[]);
            }
        }
        let mut rec = Vec::new();
        logfmt::encode_exit(exit.code, &mut rec);
        for c in self.attached.iter().flatten() {
            c.send(&rec);
        }
        0
    }
}

fn resize(fd: Option<&OwnedFd>, rows: u16, cols: u16) -> Result<Response> {
    let fd = fd.ok_or_else(|| RuntimeError::InvalidRequest("process has no tty".into()))?;
    sys::set_winsize(fd.as_fd(), rows, cols).ctx("resize tty")?;
    Ok(Response::Ok)
}
