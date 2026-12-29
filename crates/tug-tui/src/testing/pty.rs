//! A program on a pseudo-terminal, seen through a terminal emulator. All waiting blocks the
//! thread, so a [`FakeDaemon`](super::FakeDaemon) needs a runtime with threads of its own.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Longest anything is waited for.
const PATIENCE: Duration = Duration::from_secs(10);

/// The parts of the terminal settings: input, output, control and local flags, and characters.
pub type Settings = (u32, u32, u32, u32, Vec<u8>);

struct Seen {
    parser: vt100::Parser,
    output: Vec<u8>,
}

/// A running program whose terminal is this object.
pub struct Pty {
    master: File,
    /// Kept open, so that the settings can still be read after the program has ended.
    slave: OwnedFd,
    child: Child,
    seen: Arc<Mutex<Seen>>,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
    initial: Settings,
}

impl Pty {
    /// Starts `command` in a new session, with a new terminal of this size as its controlling
    /// terminal, standard input, output and error.
    pub fn spawn(mut command: Command, cols: u16, rows: u16) -> io::Result<Self> {
        let (master, slave) = open(cols, rows)?;
        let initial = settings(slave.as_raw_fd())?;
        command.stdin(Stdio::from(slave.try_clone()?));
        command.stdout(Stdio::from(slave.try_clone()?));
        command.stderr(Stdio::from(slave.try_clone()?));
        // SAFETY: between fork and exec only `setsid` and `ioctl` are called, which are
        // async-signal-safe, and nothing is allocated.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        // The command holds copies of the slave.
        drop(command);

        let seen = Arc::new(Mutex::new(Seen { parser: vt100::Parser::new(rows, cols, 0), output: Vec::new() }));
        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let (master, seen, stop) = (master.try_clone()?, seen.clone(), stop.clone());
            thread::spawn(move || read(master, &seen, &stop))
        };
        Ok(Pty { master, slave, child, seen, stop, reader: Some(reader), initial })
    }

    /// Types `keys`.
    pub fn send(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).expect("writing to the pseudo-terminal");
    }

    /// Changes the window size, which signals the program.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        lock(&self.seen).parser.screen_mut().set_size(rows, cols);
        let size = winsize(cols, rows);
        // SAFETY: `size` is a valid winsize, which is what `TIOCSWINSZ` reads.
        let result = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
        assert_eq!(result, 0, "resizing: {}", io::Error::last_os_error());
    }

    /// Sends a signal to the program.
    pub fn signal(&self, signal: i32) {
        let pid = libc::pid_t::try_from(self.child.id()).expect("a PID fits in pid_t");
        // SAFETY: `kill` only takes numbers; the child has not been reaped by anyone else.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0, "signalling: {}", io::Error::last_os_error());
    }

    /// The text on the screen.
    pub fn contents(&self) -> String {
        lock(&self.seen).parser.screen().contents()
    }

    /// Everything the program has written so far.
    pub fn output(&self) -> Vec<u8> {
        lock(&self.seen).output.clone()
    }

    pub fn alternate_screen(&self) -> bool {
        lock(&self.seen).parser.screen().alternate_screen()
    }

    pub fn cursor_hidden(&self) -> bool {
        lock(&self.seen).parser.screen().hide_cursor()
    }

    /// The terminal's settings now.
    pub fn settings(&self) -> Settings {
        settings(self.slave.as_raw_fd()).expect("reading the terminal settings")
    }

    /// The terminal's settings before the program started.
    pub fn initial_settings(&self) -> Settings {
        self.initial.clone()
    }

    /// Waits for `done` to become true; panics, showing the screen, if it doesn't in time.
    pub fn wait_until(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let end = Instant::now() + PATIENCE;
        while !done(self) {
            assert!(
                Instant::now() < end,
                "timed out waiting for {what}; screen:\n{}\noutput ends: {:?}",
                self.contents(),
                String::from_utf8_lossy(&self.output().iter().rev().take(400).rev().copied().collect::<Vec<_>>()),
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits for `text` to be on the screen.
    pub fn wait_for(&self, text: &str) {
        self.wait_until(&format!("{text:?}"), |pty| pty.contents().contains(text));
    }

    /// Waits for the program to end and for what it wrote to arrive.
    pub fn wait(&mut self) -> ExitStatus {
        let end = Instant::now() + PATIENCE;
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("waiting for the program") {
                break status;
            }
            assert!(Instant::now() < end, "the program did not end; screen:\n{}", self.contents());
            thread::sleep(Duration::from_millis(5));
        };
        // The reader drains what is left before it stops.
        self.stop_reader();
        status
    }

    fn stop_reader(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Both fail only if the program has already ended and been waited for.
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stop_reader();
    }
}

fn lock(seen: &Mutex<Seen>) -> MutexGuard<'_, Seen> {
    seen.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Feeds the emulator until told to stop and nothing is left to read.
fn read(mut master: File, seen: &Mutex<Seen>, stop: &AtomicBool) {
    let mut chunk = [0; 4096];
    loop {
        let stopping = stop.load(Ordering::SeqCst);
        let mut poll = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: `poll` points to one valid pollfd, and the count is one.
        if unsafe { libc::poll(&mut poll, 1, 20) } > 0 {
            let Ok(n @ 1..) = master.read(&mut chunk) else { return };
            let mut seen = lock(seen);
            seen.parser.process(&chunk[..n]);
            seen.output.extend_from_slice(&chunk[..n]);
        } else if stopping {
            return;
        }
    }
}

fn winsize(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
}

/// A new pseudo-terminal: the master and the slave.
fn open(cols: u16, rows: u16) -> io::Result<(File, OwnedFd)> {
    let (mut master, mut slave) = (-1, -1);
    let size = winsize(cols, rows);
    // SAFETY: the two descriptors are written to valid integers, `size` is a valid winsize, and
    // the name and settings may be null.
    let result = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), &size) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openpty` succeeded, so both are open descriptors that nothing else owns.
    let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // Other programs started by the tests must not inherit these.
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: `fd` is open, and `F_SETFD` takes an integer.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((master, slave))
}

fn settings(fd: RawFd) -> io::Result<Settings> {
    // SAFETY: `termios` is a plain C struct for which all-zero bytes are valid.
    let mut t: libc::termios = unsafe { std::mem::zeroed() };
    // SAFETY: `t` is a valid, writable termios; a bad fd only yields an error.
    if unsafe { libc::tcgetattr(fd, &mut t) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag, t.c_cc.to_vec()))
}
