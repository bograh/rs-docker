//! The shim's event loop: one `poll()` over SIGCHLD, the control socket and its clients,
//! the container's output, attach clients and exec sessions.
use std::fs;
use std::io::{self, Read, Write};
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use tug_runtime::cgroup::Cgroup;
use tug_runtime::logfmt::{self, Stream};
use tug_runtime::process::{self, ContainerIo, Process};
use tug_runtime::proto::{self, ExitStatus, Request, Response, ShimState, StartReply};
use tug_runtime::spec::{ExecSpec, RuntimeSpec, SeccompMode};
use tug_runtime::{IoContext, Result, RuntimeError, SetupError, overlay, sys};

use crate::log::{LogFile, SegmentFile};
use crate::os;

/// After the container (or an exec process) exits, keep draining its output for at most
/// this long (a background process may keep the pipes or pty open).
const DRAIN_GRACE: Duration = Duration::from_millis(2000);
const BUF_SIZE: usize = 32 * 1024;
/// Longest a control-socket reply may block before the connection is dropped.
const CONN_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Control connections (including parked `Wait`s) served at once; more are closed.
const MAX_CONNS: usize = 64;
/// After an accept error such as EMFILE, stop polling the listener for this long.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);
const POLLIN: i16 = libc::POLLIN;
const POLLOUT: i16 = libc::POLLOUT;

/// The seccomp filter for `mode`, compiled once per shim and shared by the container and its
/// execs. `None` only when the container is unconfined: a failure to compile is an error.
fn seccomp_filter(mode: SeccompMode) -> Result<Option<&'static [libc::sock_filter]>> {
    static DEFAULT: OnceLock<Vec<libc::sock_filter>> = OnceLock::new();
    if mode == SeccompMode::Unconfined {
        return Ok(None);
    }
    if let Some(filter) = DEFAULT.get() {
        return Ok(Some(filter));
    }
    let program =
        mode.program().map_err(|e| RuntimeError::Setup(SetupError::msg("compile seccomp profile", e.to_string())))?;
    Ok(program.map(|p| DEFAULT.get_or_init(|| p).as_slice()))
}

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

/// One `Exec` request: the process, its stdio and the client's stream socket.
struct ExecSession {
    id: u32,
    process: Process,
    pipes: Pipes,
    client: Option<Client>,
    /// Exit code, once the process has been reaped.
    code: Option<i32>,
    exited_at: Option<Instant>,
}

impl ExecSession {
    /// The client is gone: nobody can send more input, so close the process's stdin.
    fn drop_client(&mut self) {
        self.client = None;
        self.pipes.end_input();
    }

    fn drained(&self) -> bool {
        !self.pipes.outputs_open() || self.exited_at.is_some_and(|t| t.elapsed() >= DRAIN_GRACE)
    }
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
    Waiter(usize),
    ExecPidfd(usize),
    ExecOut(usize, usize),
    ExecIn(usize),
    ExecClient(usize),
}

pub struct Shim {
    spec: RuntimeSpec,
    listener: UnixListener,
    sigfd: OwnedFd,
    log: LogFile<SegmentFile>,
    init: Process,
    pipes: Pipes,
    started_at: u64,
    exit: Option<ExitStatus>,
    exited_at: Option<Instant>,
    conns: Vec<Option<Conn>>,
    /// Parked `Wait` connections, answered in `finish`.
    waiters: Vec<Option<UnixStream>>,
    attached: Vec<Option<Client>>,
    execs: Vec<Option<ExecSession>>,
    next_exec_id: u32,
    buf: Vec<u8>,
    /// The listener is not polled until then (after an accept error).
    accept_paused_until: Option<Instant>,
    /// An accept error was reported and no accept has succeeded since.
    accept_failing: bool,
}

impl Shim {
    /// Remove a stale `exit.json`, open the log, bind `shim.sock`, and start the container. If anything fails after
    /// the container was spawned, it is killed and reaped before the error is returned.
    pub fn start(spec: RuntimeSpec) -> Result<Self> {
        // An exit.json left by a previous run of this container would make it look exited.
        match fs::remove_file(spec.exit_path()) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e).ctx("remove stale exit.json"),
            _ => {}
        }
        let log = LogFile::open(&spec.log_path(), spec.log).ctx("open container log")?;
        let sock_path = spec.socket_path();
        let _ = fs::remove_file(&sock_path);
        let listener = os::bind_private(&sock_path).ctx(format!("bind {}", sock_path.display()))?;
        let started = (|| -> Result<(OwnedFd, Process, Pipes)> {
            fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).ctx("chmod shim.sock")?;
            listener.set_nonblocking(true).ctx("set listener non-blocking")?;
            let sigfd = os::sigchld_fd().ctx("signalfd")?;
            let mut init = process::spawn(&spec, seccomp_filter(spec.seccomp)?)?;
            match Pipes::new(mem::take(&mut init.io), spec.process.stdin) {
                Ok(pipes) => Ok((sigfd, init, pipes)),
                Err(e) => {
                    let _ = init.signal(libc::SIGKILL);
                    let _ = init.wait();
                    Err(e).ctx("configure container stdio")
                }
            }
        })();
        let (sigfd, init, pipes) = match started {
            Ok(v) => v,
            Err(e) => {
                let _ = fs::remove_file(&sock_path);
                return Err(e);
            }
        };
        Ok(Self::from_parts(spec, listener, sigfd, log, init, pipes))
    }

    fn from_parts(
        spec: RuntimeSpec,
        listener: UnixListener,
        sigfd: OwnedFd,
        log: LogFile<SegmentFile>,
        init: Process,
        pipes: Pipes,
    ) -> Self {
        Self {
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
            execs: Vec::new(),
            next_exec_id: 1,
            buf: vec![0; BUF_SIZE],
            accept_paused_until: None,
            accept_failing: false,
        }
    }

    pub fn start_reply(&self) -> StartReply {
        StartReply::Started { pid: self.init.pid, shim_pid: std::process::id() as i32, started_at: self.started_at }
    }

    /// Serve until the container has exited and its output is drained; then write
    /// `exit.json`, clean up and answer waiters. Returns the shim's exit code.
    pub fn run(mut self) -> i32 {
        while !self.finished() {
            if self.accept_paused_until.is_some_and(|t| t <= Instant::now()) {
                self.accept_paused_until = None;
            }
            let (mut fds, tokens) = self.poll_set();
            if let Err(e) = sys::poll(&mut fds, self.poll_timeout()) {
                // The loop cannot go on: stop the container and record its real status.
                eprintln!("tug-shim: poll: {e}; killing the container");
                self.kill_and_reap();
                break;
            }
            let ready: Vec<(Token, i16)> =
                fds.iter().zip(&tokens).filter(|(f, _)| f.revents != 0).map(|(f, t)| (*t, f.revents)).collect();
            for (token, revents) in ready {
                self.dispatch(token, revents);
            }
            // Sessions whose drain grace ran out finish on the timer, not on an event.
            for i in 0..self.execs.len() {
                self.maybe_finish_exec(i);
            }
            self.conns.retain(Option::is_some);
            self.attached.retain(Option::is_some);
            self.waiters.retain(Option::is_some);
            self.execs.retain(Option::is_some);
        }
        self.finish()
    }

    /// Milliseconds for poll(): wake periodically while draining after an exit (of the
    /// container or an exec process), and when the listener pause ends.
    fn poll_timeout(&self) -> libc::c_int {
        let draining_exec = self.execs.iter().flatten().any(|s| s.code.is_some());
        let mut timeout: libc::c_int = if self.exit.is_some() || draining_exec { 100 } else { -1 };
        if let Some(until) = self.accept_paused_until {
            let ms = until.saturating_duration_since(Instant::now()).as_millis().min(1000) as libc::c_int + 1;
            timeout = if timeout < 0 { ms } else { timeout.min(ms) };
        }
        timeout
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
        if self.accept_paused_until.is_none() {
            add(self.listener.as_raw_fd(), POLLIN, Token::Listener);
        }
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
        // Parked waiters: events = 0 reports only hang-ups, so they can be pruned.
        for (i, w) in self.waiters.iter().enumerate() {
            if let Some(w) = w {
                add(w.as_raw_fd(), 0, Token::Waiter(i));
            }
        }
        for (i, session) in self.execs.iter().enumerate() {
            let Some(s) = session else { continue };
            if s.code.is_none() {
                add(s.process.pidfd.as_raw_fd(), POLLIN, Token::ExecPidfd(i));
            }
            for (k, out) in s.pipes.outputs.iter().enumerate() {
                if let Some(fd) = out {
                    add(fd.as_raw_fd(), POLLIN, Token::ExecOut(i, k));
                }
            }
            if let (Some(fd), false) = (&s.pipes.input, s.pipes.pending.is_empty()) {
                add(fd.as_raw_fd(), POLLOUT, Token::ExecIn(i));
            }
            if let Some(c) = &s.client {
                let events = if c.input_open && s.pipes.pending.is_empty() { POLLIN } else { 0 };
                add(c.sock.as_raw_fd(), events, Token::ExecClient(i));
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
            Token::Waiter(i) => {
                if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    self.waiters[i] = None;
                }
            }
            Token::ExecPidfd(i) => self.on_exec_exit(i),
            Token::ExecOut(i, k) => self.read_exec_output(i, k),
            Token::ExecIn(i) => {
                if let Some(s) = self.execs[i].as_mut() {
                    s.pipes.flush_input();
                }
            }
            Token::ExecClient(i) => self.read_exec_client(i, revents),
        }
    }

    /// Reap whatever exited: the init and exec processes through their pidfds (to keep
    /// their status), anything else (re-parented orphans) directly.
    fn on_sigchld(&mut self) {
        os::drain_signalfd(&self.sigfd);
        for _ in 0..1024 {
            let Some(pid) = os::peek_exited_child() else { break };
            if pid == self.init.pid && self.exit.is_none() {
                self.on_init_exit();
            } else if let Some(i) =
                self.execs.iter().position(|s| s.as_ref().is_some_and(|s| s.process.pid == pid && s.code.is_none()))
            {
                self.on_exec_exit(i);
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
                eprintln!("tug-shim: wait for container: {e}");
                (255, None)
            }
        };
        self.record_exit(status);
    }

    /// SIGKILL the container (if still running) and block until it is reaped.
    fn kill_and_reap(&mut self) {
        if self.exit.is_some() {
            return;
        }
        let _ = self.init.signal(libc::SIGKILL);
        let status = match self.init.wait() {
            Ok(ws) => (ws.code, ws.signal),
            Err(e) => {
                eprintln!("tug-shim: wait for container: {e}");
                (255, None)
            }
        };
        self.record_exit(status);
    }

    /// Record the exit; the OOM counter is read now, before `finish` removes the cgroup.
    fn record_exit(&mut self, (code, signal): (i32, Option<i32>)) {
        let oom = Cgroup::open(&self.spec.cgroup).oom_killed();
        self.exit = Some(ExitStatus::new(code, signal, oom, logfmt::now_nanos()));
        self.exited_at = Some(Instant::now());
    }

    fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((sock, _)) => {
                    self.accept_failing = false;
                    let open = self.conns.iter().flatten().count() + self.waiters.iter().flatten().count();
                    if open >= MAX_CONNS {
                        continue; // dropping `sock` closes it
                    }
                    // Accepted sockets are blocking (as `send_frame` requires); bound each
                    // reply write so a client that never reads cannot stall the loop.
                    if sock.set_write_timeout(Some(CONN_WRITE_TIMEOUT)).is_err() {
                        continue;
                    }
                    self.conns.push(Some(Conn { sock, buf: Vec::new() }));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {}
                Err(e) => {
                    // E.g. EMFILE: the connection stays queued, so polling the listener
                    // again right away would spin.
                    if !self.accept_failing {
                        eprintln!("tug-shim: accept: {e}");
                        self.accept_failing = true;
                    }
                    self.accept_paused_until = Some(Instant::now() + ACCEPT_BACKOFF);
                    return;
                }
            }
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
                // A record that cannot be written in full is dropped (and rolled back).
                if let Some(e) = self.log.append(&rec) {
                    eprintln!("tug-shim: write container log: {e}");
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
                    self.waiters.push(Some(c.sock));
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
            Request::Exec { spec } => return self.exec(&spec),
            Request::ResizeExec { exec_id, rows, cols } => {
                match self.execs.iter().flatten().find(|s| s.id == exec_id && s.code.is_none()) {
                    Some(s) => resize(s.pipes.tty_fd(), rows, cols),
                    None => Err(RuntimeError::InvalidRequest(format!("no running exec session {exec_id}"))),
                }
            }
            // Through the pidfd: never a recycled PID.
            Request::KillExec { exec_id, signal } => {
                match self.execs.iter().flatten().find(|s| s.id == exec_id && s.code.is_none()) {
                    Some(s) => s.process.signal(signal).map(|()| Response::Ok),
                    None => Err(RuntimeError::InvalidRequest(format!("no running exec session {exec_id}"))),
                }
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

    /// Start an exec session. `exec_in` blocks until the child has exec'ed or failed, but
    /// for at most `process::EXEC_SETUP_TIMEOUT` (then the child is killed and reaped).
    fn exec(&mut self, spec: &ExecSpec) -> (Response, Vec<OwnedFd>) {
        if self.exit.is_some() {
            return (Response::from_error(&RuntimeError::NotRunning), Vec::new());
        }
        match self.start_exec(spec) {
            Ok((session, theirs)) => {
                let resp = Response::ExecStarted { exec_id: session.id, pid: session.process.pid };
                self.next_exec_id = self.next_exec_id.wrapping_add(1).max(1);
                self.execs.push(Some(session));
                (resp, vec![theirs])
            }
            Err(e) => (Response::from_error(&e), Vec::new()),
        }
    }

    fn start_exec(&mut self, spec: &ExecSpec) -> Result<(ExecSession, OwnedFd)> {
        let (ours, theirs) = UnixStream::pair().ctx("socketpair")?;
        let client = Client::new(ours).ctx("set exec socket non-blocking")?;
        let filter = seccomp_filter(self.spec.seccomp)?;
        let mut process = process::exec_in(self.init.pidfd.as_fd(), &self.spec, spec, filter)?;
        let pipes = match Pipes::new(mem::take(&mut process.io), spec.stdin) {
            Ok(p) => p,
            Err(e) => {
                let _ = process.signal(libc::SIGKILL);
                let _ = process.wait();
                return Err(e).ctx("configure exec stdio");
            }
        };
        let session =
            ExecSession { id: self.next_exec_id, process, pipes, client: Some(client), code: None, exited_at: None };
        Ok((session, OwnedFd::from(theirs)))
    }

    fn on_exec_exit(&mut self, i: usize) {
        if let Some(s) = self.execs[i].as_mut()
            && s.code.is_none()
        {
            match s.process.try_wait() {
                Ok(Some(ws)) => s.code = Some(ws.code),
                Ok(None) => return,
                Err(e) => {
                    eprintln!("tug-shim: wait for exec {}: {e}", s.id);
                    s.code = Some(255);
                }
            }
            s.exited_at = Some(Instant::now());
        }
        self.maybe_finish_exec(i);
    }

    /// Exec output goes only to the exec's client, never to the container log.
    fn read_exec_output(&mut self, i: usize, k: usize) {
        let Some(s) = self.execs[i].as_mut() else { return };
        let stream = if k == 0 { Stream::Stdout } else { Stream::Stderr };
        let Some(fd) = &s.pipes.outputs[k] else { return };
        match sys::read(fd.as_fd(), &mut self.buf) {
            Ok(0) => s.pipes.outputs[k] = None,
            Ok(n) => {
                let mut rec = Vec::with_capacity(n + logfmt::HEADER_LEN);
                logfmt::encode(stream, logfmt::now_nanos(), &self.buf[..n], &mut rec);
                if s.client.as_ref().is_some_and(|c| !c.send(&rec)) {
                    s.drop_client();
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            // EIO: the pty's last slave descriptor closed.
            Err(_) => s.pipes.outputs[k] = None,
        }
        self.maybe_finish_exec(i);
    }

    fn read_exec_client(&mut self, i: usize, revents: i16) {
        let Some(s) = self.execs[i].as_mut() else { return };
        let Some(client) = s.client.as_mut() else { return };
        if revents & POLLIN != 0 && client.input_open {
            match (&client.sock).read(&mut self.buf) {
                Ok(0) => {
                    client.input_open = false;
                    s.pipes.end_input();
                }
                Ok(n) => s.pipes.queue_input(&self.buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => s.drop_client(),
            }
            return;
        }
        if revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            s.drop_client();
        }
    }

    /// Once an exec process has exited and its output is drained (or the drain grace ran
    /// out), send the client the `Exit` record and drop the session.
    fn maybe_finish_exec(&mut self, i: usize) {
        let Some(s) = self.execs[i].as_ref() else { return };
        let Some(code) = s.code else { return };
        if !s.drained() {
            return;
        }
        if let Some(c) = &s.client {
            let mut rec = Vec::new();
            logfmt::encode_exit(code, &mut rec);
            c.send(&rec);
        }
        self.execs[i] = None;
    }

    /// Kill and reap exec processes that are still running (normally already gone with
    /// the container's PID namespace), telling their clients how they ended.
    fn end_execs(&mut self) {
        for s in self.execs.iter_mut().flatten() {
            if s.code.is_none() {
                let _ = s.process.signal(libc::SIGKILL);
                s.code = Some(s.process.wait().map(|ws| ws.code).unwrap_or(255));
            }
            if let (Some(c), Some(code)) = (&s.client, s.code) {
                let mut rec = Vec::new();
                logfmt::encode_exit(code, &mut rec);
                c.send(&rec);
            }
        }
        self.execs.clear();
    }

    fn finish(mut self) -> i32 {
        let exit = self.exit.clone().unwrap_or_else(|| ExitStatus::new(255, None, false, logfmt::now_nanos()));
        // Before cleanup: the cgroup cannot be removed while exec processes live in it.
        self.end_execs();
        if let Err(e) = proto::write_exit_file(&self.spec.exit_path(), &exit) {
            eprintln!("tug-shim: write exit.json: {e}");
        }
        let _ = self.log.sync();
        if self.spec.cleanup.remove_cgroup
            && let Err(e) = Cgroup::open(&self.spec.cgroup).remove()
        {
            eprintln!("tug-shim: {e}");
        }
        if self.spec.cleanup.unmount_rootfs
            && let Err(e) = overlay::unmount(&self.spec.rootfs)
        {
            eprintln!("tug-shim: {e}");
        }
        let _ = fs::remove_file(self.spec.socket_path());
        if let Ok(frame) = proto::encode_frame(&Response::Exited { exit: exit.clone() }) {
            for w in self.waiters.iter().flatten() {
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tug_runtime::spec::{Cleanup, NetworkMode, ProcessSpec};

    use super::*;

    /// A shim around this test process itself (never signalled), with no container stdio.
    fn shim(dir: &Path) -> Shim {
        let spec = RuntimeSpec {
            id: "unit".into(),
            state_dir: dir.to_path_buf(),
            rootfs: dir.join("merged"),
            cgroup: dir.join("no-cgroup"),
            hostname: "unit".into(),
            process: ProcessSpec {
                args: vec!["true".into()],
                env: Vec::new(),
                cwd: "/".into(),
                user: String::new(),
                tty: false,
                stdin: false,
            },
            mounts: Vec::new(),
            network: NetworkMode::Host,
            cleanup: Cleanup { unmount_rootfs: false, remove_cgroup: false },
            log: Default::default(),
            seccomp: Default::default(),
            init: false,
            device_filter: false,
        };
        let listener = os::bind_private(&spec.socket_path()).unwrap();
        let log = LogFile::open(&spec.log_path(), spec.log).unwrap();
        let (sigfd, _) = sys::pipe().unwrap();
        // SAFETY: getpid has no preconditions.
        let pidfd = sys::pidfd_open(unsafe { libc::getpid() }).unwrap();
        let init = Process { pid: std::process::id() as i32, pidfd, io: ContainerIo::default() };
        let pipes = Pipes::new(ContainerIo::default(), false).unwrap();
        Shim::from_parts(spec, listener, sigfd, log, init, pipes)
    }

    fn error_message(resp: Response) -> String {
        match resp {
            Response::Error { message, .. } => message,
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn seccomp_filter_is_compiled_once() {
        assert!(seccomp_filter(SeccompMode::Unconfined).unwrap().is_none());
        if !tug_runtime::seccomp::supported_arch() {
            return;
        }
        let first = seccomp_filter(SeccompMode::Default).unwrap().unwrap();
        let second = seccomp_filter(SeccompMode::Default).unwrap().unwrap();
        assert!(std::ptr::eq(first, second));
        assert!(seccomp_filter(SeccompMode::Unconfined).unwrap().is_none());
    }

    #[test]
    fn requests_after_exit_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = shim(dir.path());
        s.exit = Some(ExitStatus::new(0, None, false, 1));
        let (resp, fds) = s.handle(Request::Kill { signal: libc::SIGKILL });
        assert_eq!((error_message(resp), fds.len()), ("container is not running".to_string(), 0));
        let (resp, fds) = s.handle(Request::Attach);
        assert_eq!((error_message(resp), fds.len()), ("container is not running".to_string(), 0));
        let (resp, fds) = s.handle(Request::Exec { spec: exec_spec() });
        assert_eq!((error_message(resp), fds.len()), ("container is not running".to_string(), 0));
        let Response::State { state } = s.handle(Request::State).0 else { panic!() };
        assert_eq!(state.exit, s.exit);
    }

    fn exec_spec() -> ExecSpec {
        ExecSpec { args: vec!["true".into()], env: Vec::new(), cwd: None, user: None, tty: false, stdin: false }
    }

    #[test]
    fn resize_without_tty_or_session_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = shim(dir.path());
        assert!(error_message(s.handle(Request::Resize { rows: 24, cols: 80 }).0).contains("no tty"));
        let (resp, fds) = s.handle(Request::ResizeExec { exec_id: 7, rows: 24, cols: 80 });
        assert_eq!((error_message(resp), fds.len()), ("invalid request: no running exec session 7".to_string(), 0));
    }

    #[test]
    fn kill_exec_without_session_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = shim(dir.path());
        let (resp, fds) = s.handle(Request::KillExec { exec_id: 7, signal: libc::SIGKILL });
        assert_eq!((error_message(resp), fds.len()), ("invalid request: no running exec session 7".to_string(), 0));
    }

    #[test]
    fn failed_exec_returns_an_error_and_no_fds() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = shim(dir.path());
        // The test harness is multi-threaded (and the cgroup does not exist): exec_in refuses.
        let (resp, fds) = s.handle(Request::Exec { spec: exec_spec() });
        assert!(matches!(resp, Response::Error { setup: None, .. }), "{resp:?}");
        assert!(fds.is_empty());
        assert!(s.execs.is_empty());
        assert_eq!(s.next_exec_id, 1);
        // An invalid spec is rejected before anything is started.
        let (resp, _) = s.handle(Request::Exec { spec: ExecSpec { args: Vec::new(), ..exec_spec() } });
        assert!(error_message(resp).contains("invalid"));
    }

    #[test]
    fn control_socket_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let s = shim(dir.path());
        let mode = fs::metadata(s.spec.socket_path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o077, 0, "bound with umask 077: {mode:o}");
    }
}
