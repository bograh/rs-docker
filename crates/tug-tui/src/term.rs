//! The real terminal: full-screen mode, the thread that reads keys, and putting everything back.

use std::io;
use std::os::fd::RawFd;
use std::panic;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::Duration;

use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event};
use crossterm::execute;
use crossterm::terminal::{
    Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use tokio::sync::{mpsc as async_mpsc, oneshot};

/// Longest the input thread waits for a key before looking for a request to pause.
const POLL: Duration = Duration::from_millis(100);

/// Whether the terminal is in full-screen mode.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Raw mode, the alternate screen and no cursor.
pub(crate) fn enter() -> io::Result<()> {
    enable_raw_mode()?;
    // Set first, so that a half-entered screen is left again too.
    ACTIVE.store(true, Ordering::SeqCst);
    let entered = execute!(io::stdout(), EnterAlternateScreen, Clear(ClearType::All), Hide);
    if entered.is_err() {
        leave();
    }
    entered
}

/// Undoes [`enter`]; does nothing otherwise. Errors are ignored, as there is nothing to do about
/// a terminal that went away.
pub(crate) fn leave() {
    if ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
        let _ = disable_raw_mode();
    }
}

/// False once the screen has been left, also by a panic: nothing may be drawn then.
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}

/// Calls [`leave`] when dropped.
pub(crate) struct Guard;

impl Drop for Guard {
    fn drop(&mut self) {
        leave();
    }
}

/// Makes a panic leave full-screen mode before its message is printed.
pub(crate) fn install_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            leave();
            previous(info);
        }));
    });
}

/// A terminal's settings, to put back after a child that may not have done so.
pub(crate) struct Settings {
    fd: RawFd,
    saved: libc::termios,
}

impl Settings {
    pub(crate) fn save(fd: RawFd) -> io::Result<Self> {
        // SAFETY: `termios` is a plain C struct for which all-zero bytes are valid.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: `saved` is a valid, writable termios; a bad fd only yields an error.
        if unsafe { libc::tcgetattr(fd, &mut saved) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Settings { fd, saved })
    }

    pub(crate) fn restore(&self) {
        // SAFETY: `saved` is what `tcgetattr` returned for this fd. A failure leaves nothing to do.
        unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.saved) };
    }
}

enum Command {
    /// Stop reading, and say so.
    Pause(oneshot::Sender<()>),
    Resume,
}

/// Keys and resizes, read by a thread of their own. Unlike crossterm's `EventStream` it can be
/// paused for certain, so that it never takes a key meant for a child process.
pub(crate) struct Input {
    events: async_mpsc::UnboundedReceiver<io::Result<Event>>,
    commands: mpsc::Sender<Command>,
}

impl Input {
    pub(crate) fn start() -> io::Result<Self> {
        // Unbounded: the thread must never block on a reader that is waiting for it to pause.
        let (events_tx, events) = async_mpsc::unbounded_channel();
        let (commands, commands_rx) = mpsc::channel();
        thread::Builder::new().name("tui-input".into()).spawn(move || read(&events_tx, &commands_rx))?;
        Ok(Input { events, commands })
    }

    /// The next event; `None` if the thread is gone.
    pub(crate) async fn recv(&mut self) -> Option<io::Result<Event>> {
        self.events.recv().await
    }

    /// An event that is already waiting.
    pub(crate) fn try_recv(&mut self) -> Option<io::Result<Event>> {
        self.events.try_recv().ok()
    }

    /// Returns once the thread has confirmed that it is no longer reading.
    pub(crate) async fn pause(&self) {
        let (ack, paused) = oneshot::channel();
        // Both fail only if the thread has ended, and then it is not reading either.
        if self.commands.send(Command::Pause(ack)).is_ok() {
            let _ = paused.await;
        }
    }

    /// Throws away the events read but not yet handled.
    pub(crate) fn discard(&mut self) {
        while self.try_recv().is_some() {}
    }

    pub(crate) fn resume(&self) {
        let _ = self.commands.send(Command::Resume);
    }
}

/// The input thread. It ends when the [`Input`] is dropped.
fn read(events: &async_mpsc::UnboundedSender<io::Result<Event>>, commands: &mpsc::Receiver<Command>) {
    loop {
        match commands.try_recv() {
            Ok(Command::Pause(ack)) => {
                forget_parsed();
                let _ = ack.send(());
                loop {
                    match commands.recv() {
                        Ok(Command::Resume) => break,
                        Ok(Command::Pause(ack)) => {
                            let _ = ack.send(());
                        }
                        Err(_) => return,
                    }
                }
            }
            Ok(Command::Resume) | Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return,
        }
        let event = match event::poll(POLL) {
            Ok(false) => continue,
            Ok(true) => event::read(),
            Err(error) => Err(error),
        };
        let failed = event.is_err();
        if events.send(event).is_err() || failed {
            return;
        }
    }
}

/// Drops the keys crossterm has read from the terminal but not handed out yet; they would come
/// back after a pause. Stops as soon as the terminal has unread bytes, which are left alone.
fn forget_parsed() {
    while !readable(libc::STDIN_FILENO) && matches!(event::poll(Duration::ZERO), Ok(true)) {
        if event::read().is_err() {
            return;
        }
    }
}

fn readable(fd: RawFd) -> bool {
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    // SAFETY: `poll` points to one valid pollfd, and the count is one.
    unsafe { libc::poll(&mut poll, 1, 0) > 0 }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::testing::Pty;

    const CHILD: &str = "TUG_TUI_PANIC_CHILD";

    #[test]
    fn panic_restores_terminal_before_printing() {
        // Run a second time, as the child on the pseudo-terminal, this enters and panics.
        if std::env::var_os(CHILD).is_some() {
            install_panic_hook();
            enter().unwrap();
            panic!("panicked in full screen");
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["term::tests::panic_restores_terminal_before_printing", "--exact", "--nocapture"]);
        command.env(CHILD, "1");
        let mut pty = Pty::spawn(command, 100, 30).unwrap();
        let status = pty.wait();
        assert!(!status.success());
        pty.wait_for("panicked in full screen");

        let output = String::from_utf8_lossy(&pty.output()).into_owned();
        let at = |text: &str| output.find(text).unwrap_or_else(|| panic!("{text:?} not in {output:?}"));
        assert!(at("\x1b[?1049h") < at("\x1b[?1049l"));
        assert!(at("\x1b[?1049l") < at("panicked in full screen"));
        assert!(!pty.alternate_screen());
        assert!(!pty.cursor_hidden());
        assert_eq!(pty.settings(), pty.initial_settings());
    }
}
